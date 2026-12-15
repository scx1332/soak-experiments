//! The growth verdict: does the database stop growing once the number of
//! entities is constant? After a warm-up, the median of the first steady
//! windows is the baseline; every later window is compared with it, and a
//! least-squares line through all steady windows gives the trend. Kept as
//! running sums, so memory does not grow with the run.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Before `steady_from`.
    Warmup,
    /// Collecting the baseline's windows.
    Baseline,
    Ok,
    Growing,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Warmup => "warmup",
            Verdict::Baseline => "baseline",
            Verdict::Ok => "ok",
            Verdict::Growing => "growing",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub in_use_bytes: f64,
    pub file_bytes: f64,
    /// The commit of the last window in the baseline.
    pub commit: u64,
}

/// The latest steady window against the baseline.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub commit: u64,
    pub in_use_growth_pct: f64,
    pub file_growth_pct: f64,
}

/// Least-squares sums over (million commits since `steady_from`, in-use bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Fit {
    n: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
}

impl Fit {
    fn add(&mut self, x: f64, y: f64) {
        self.n += 1.0;
        self.sx += x;
        self.sy += y;
        self.sxx += x * x;
        self.sxy += x * y;
    }

    fn slope(&self) -> Option<f64> {
        let denominator = self.n * self.sxx - self.sx * self.sx;
        (self.n >= 2.0 && denominator > 0.0)
            .then(|| (self.n * self.sxy - self.sx * self.sy) / denominator)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Growth {
    /// Windows starting at or after this commit are steady.
    pub steady_from: u64,
    pub baseline_windows: usize,
    pub max_growth_percent: f64,
    pub verdict: Verdict,
    pub baseline: Option<Baseline>,
    pub latest: Option<Point>,
    pub max_in_use_growth_pct: f64,
    pub max_file_growth_pct: f64,
    /// Steady windows so far.
    pub steady_windows: u64,
    /// The largest file size seen in any window, warm-up included, and the
    /// commit of the window that first reached it: the file has not grown
    /// since that commit.
    #[serde(default)]
    pub file_max_bytes: u64,
    #[serde(default)]
    pub file_max_commit: u64,
    /// Readings of the steady windows before the baseline is set.
    pending: Vec<(f64, f64)>,
    fit: Fit,
}

impl Growth {
    pub fn new(steady_from: u64, baseline_windows: usize, max_growth_percent: f64) -> Self {
        Self {
            steady_from,
            baseline_windows,
            max_growth_percent,
            verdict: Verdict::Warmup,
            baseline: None,
            latest: None,
            max_in_use_growth_pct: 0.0,
            max_file_growth_pct: 0.0,
            steady_windows: 0,
            file_max_bytes: 0,
            file_max_commit: 0,
            pending: Vec::new(),
            fit: Fit::default(),
        }
    }

    /// Takes the reading at the end of the window `first..=commit`.
    pub fn observe(&mut self, first: u64, commit: u64, in_use: u64, file: u64) -> Verdict {
        if file > self.file_max_bytes {
            (self.file_max_bytes, self.file_max_commit) = (file, commit);
        }
        if first < self.steady_from {
            return self.verdict;
        }
        let (in_use, file) = (in_use as f64, file as f64);
        self.steady_windows += 1;
        self.fit
            .add((commit - self.steady_from) as f64 / 1e6, in_use);
        let baseline = match self.baseline {
            Some(baseline) => baseline,
            None => {
                self.pending.push((in_use, file));
                if self.pending.len() < self.baseline_windows {
                    self.verdict = Verdict::Baseline;
                    return self.verdict;
                }
                let baseline = Baseline {
                    in_use_bytes: median(self.pending.iter().map(|p| p.0).collect()),
                    file_bytes: median(self.pending.iter().map(|p| p.1).collect()),
                    commit,
                };
                self.pending.clear();
                self.baseline = Some(baseline);
                baseline
            }
        };
        let point = Point {
            commit,
            in_use_growth_pct: percent(in_use, baseline.in_use_bytes),
            file_growth_pct: percent(file, baseline.file_bytes),
        };
        self.max_in_use_growth_pct = self.max_in_use_growth_pct.max(point.in_use_growth_pct);
        self.max_file_growth_pct = self.max_file_growth_pct.max(point.file_growth_pct);
        self.latest = Some(point);
        let over = point.in_use_growth_pct.max(point.file_growth_pct) > self.max_growth_percent;
        self.verdict = if over { Verdict::Growing } else { Verdict::Ok };
        self.verdict
    }

    /// In-use bytes gained per million commits over the steady windows.
    pub fn trend_bytes_per_mcommit(&self) -> Option<f64> {
        self.fit.slope()
    }
}

fn percent(value: f64, baseline: f64) -> f64 {
    if baseline > 0.0 {
        (value - baseline) / baseline * 100.0
    } else {
        0.0
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmup_then_baseline_then_verdicts() {
        let mut growth = Growth::new(1000, 3, 5.0);
        assert_eq!(growth.observe(1, 500, 50, 60), Verdict::Warmup);
        assert_eq!(growth.observe(501, 1000, 90, 100), Verdict::Warmup);
        assert_eq!(growth.observe(1001, 1500, 100, 120), Verdict::Baseline);
        assert_eq!(growth.observe(1501, 2000, 104, 120), Verdict::Baseline);
        // Median of 100, 104, 98.
        assert_eq!(growth.observe(2001, 2500, 98, 120), Verdict::Ok);
        let baseline = growth.baseline.unwrap();
        assert_eq!(
            (baseline.in_use_bytes, baseline.file_bytes, baseline.commit),
            (100.0, 120.0, 2500)
        );
        assert_eq!(growth.observe(2501, 3000, 105, 120), Verdict::Ok);
        assert_eq!(growth.observe(3001, 3500, 106, 120), Verdict::Growing);
        assert_eq!(growth.latest.unwrap().in_use_growth_pct, 6.0);
        // The file alone can grow too.
        assert_eq!(growth.observe(3501, 4000, 100, 130), Verdict::Growing);
        assert_eq!(growth.observe(4001, 4500, 100, 120), Verdict::Ok);
        assert_eq!(growth.max_in_use_growth_pct, 6.0);
        assert!((growth.max_file_growth_pct - 8.333).abs() < 0.01);
        assert_eq!(growth.steady_windows, 7);
        // The file last grew in the window ending at 4000; warm-up windows count.
        assert_eq!((growth.file_max_bytes, growth.file_max_commit), (130, 4000));
        let mut early = Growth::new(1000, 3, 5.0);
        early.observe(1, 500, 50, 60);
        early.observe(501, 1000, 50, 60);
        assert_eq!((early.file_max_bytes, early.file_max_commit), (60, 500));
    }

    #[test]
    fn the_trend_is_a_least_squares_slope() {
        let mut growth = Growth::new(0, 1, 5.0);
        assert_eq!(growth.trend_bytes_per_mcommit(), None);
        // 2 bytes per commit = 2,000,000 per million commits, with noise that cancels.
        for (i, noise) in [0.0, 3.0, -3.0, 0.0].iter().enumerate() {
            let commit = (i as u64 + 1) * 1000;
            let in_use = (1_000_000.0 + 2.0 * commit as f64 + noise) as u64;
            growth.observe(commit - 999, commit, in_use, 1);
        }
        let slope = growth.trend_bytes_per_mcommit().unwrap();
        assert!((slope - 2_000_000.0).abs() < 10_000.0, "{slope}");
    }

    #[test]
    fn the_state_survives_json() {
        let mut growth = Growth::new(10, 2, 5.0);
        growth.observe(10, 20, 100, 100);
        let json = serde_json::to_string(&growth).unwrap();
        let back: Growth = serde_json::from_str(&json).unwrap();
        assert_eq!(back, growth);
    }
}
