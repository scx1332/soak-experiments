//! One `windows.csv` row per metrics window. A window keeps its blocks'
//! timings until it closes, so memory follows the window's length.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::block::BlockReport;
use crate::state::Totals;

/// Readings taken when a window closes.
pub struct Readings {
    pub live: u64,
    pub purge_cursor: u64,
    pub backlog_entities: u64,
    pub window_slots: u64,
    pub file_bytes: u64,
    pub page_size: u64,
    pub pages_allocated: u64,
    pub pages_free: u64,
    pub mdbx_written: u64,
    pub proc_written: u64,
    pub rss_bytes: u64,
    pub anon_bytes: u64,
}

/// The counters a window starts from.
#[derive(Clone, Copy)]
pub struct Counters {
    pub mdbx_written: u64,
    pub proc_written: u64,
}

pub struct Window {
    first: u64,
    started: Instant,
    start: Counters,
    counts: Totals,
    purge_queries: u64,
    block_ms: Vec<f64>,
    purge_ms: Vec<f64>,
    seal_ms: Vec<f64>,
    commit_ms: Vec<f64>,
    /// Time in checks and queries.
    pub aux: Duration,
}

impl Window {
    pub fn new(first: u64, start: Counters) -> Self {
        Self {
            first,
            started: Instant::now(),
            start,
            counts: Totals::default(),
            purge_queries: 0,
            block_ms: Vec::new(),
            purge_ms: Vec::new(),
            seal_ms: Vec::new(),
            commit_ms: Vec::new(),
            aux: Duration::ZERO,
        }
    }

    pub fn commits(&self) -> u64 {
        self.block_ms.len() as u64
    }

    pub fn add(&mut self, report: &BlockReport) {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        self.counts.add(&report.counts);
        self.purge_queries += report.purge_queries;
        self.block_ms.push(ms(report.total()));
        self.purge_ms.push(ms(report.purge));
        self.seal_ms.push(ms(report.seal));
        self.commit_ms.push(ms(report.commit));
    }

    /// The row for the window's blocks, ending at `last`.
    pub fn close(self, last: u64, r: &Readings) -> Row {
        let wall_s = self.started.elapsed().as_secs_f64();
        let aux_s = self.aux.as_secs_f64();
        let commits = self.commits();
        let busy_s = self.block_ms.iter().sum::<f64>() / 1000.0;
        let in_use_bytes = r.pages_allocated.saturating_sub(r.pages_free) * r.page_size;
        let c = self.counts;
        Row {
            commit_from: self.first,
            commit_to: last,
            commits,
            unix_ms: unix_ms(),
            wall_s,
            aux_s,
            blocks_per_s: commits as f64 / (wall_s - aux_s).max(1e-9),
            busy_s,
            creates: c.created,
            updates: c.updated,
            extends: c.extended,
            deletes: c.deleted,
            purged: c.purged,
            purge_queries: self.purge_queries,
            live: r.live,
            purge_cursor: r.purge_cursor,
            backlog_blocks: (last + 1).saturating_sub(r.purge_cursor),
            backlog_entities: r.backlog_entities,
            window_slots: r.window_slots,
            block_p50_ms: quantile(&self.block_ms, 0.5),
            block_p99_ms: quantile(&self.block_ms, 0.99),
            block_max_ms: quantile(&self.block_ms, 1.0),
            purge_p50_ms: quantile(&self.purge_ms, 0.5),
            purge_p99_ms: quantile(&self.purge_ms, 0.99),
            purge_share: self.purge_ms.iter().sum::<f64>() / 1000.0 / busy_s.max(1e-9),
            seal_p50_ms: quantile(&self.seal_ms, 0.5),
            seal_p99_ms: quantile(&self.seal_ms, 0.99),
            commit_p50_ms: quantile(&self.commit_ms, 0.5),
            commit_p99_ms: quantile(&self.commit_ms, 0.99),
            payload_bytes: c.payload_bytes,
            file_bytes: r.file_bytes,
            pages_allocated: r.pages_allocated,
            pages_free: r.pages_free,
            in_use_bytes,
            in_use_per_entity: in_use_bytes as f64 / r.live.max(1) as f64,
            mdbx_written_bytes: r.mdbx_written.saturating_sub(self.start.mdbx_written),
            proc_write_bytes: r.proc_written.saturating_sub(self.start.proc_written),
            rss_bytes: r.rss_bytes,
            anon_bytes: r.anon_bytes,
            in_use_growth_pct: None,
            file_growth_pct: None,
            verdict: "",
        }
    }
}

/// A closed window. Growth columns are filled in once the verdict is known.
#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub commit_from: u64,
    pub commit_to: u64,
    pub commits: u64,
    pub unix_ms: u64,
    pub wall_s: f64,
    pub aux_s: f64,
    pub blocks_per_s: f64,
    pub busy_s: f64,
    pub creates: u64,
    pub updates: u64,
    pub extends: u64,
    pub deletes: u64,
    pub purged: u64,
    pub purge_queries: u64,
    pub live: u64,
    pub purge_cursor: u64,
    pub backlog_blocks: u64,
    pub backlog_entities: u64,
    pub window_slots: u64,
    pub block_p50_ms: f64,
    pub block_p99_ms: f64,
    pub block_max_ms: f64,
    pub purge_p50_ms: f64,
    pub purge_p99_ms: f64,
    /// Share of the blocks' engine time spent in the purge.
    pub purge_share: f64,
    pub seal_p50_ms: f64,
    pub seal_p99_ms: f64,
    pub commit_p50_ms: f64,
    pub commit_p99_ms: f64,
    pub payload_bytes: u64,
    pub file_bytes: u64,
    pub pages_allocated: u64,
    pub pages_free: u64,
    pub in_use_bytes: u64,
    pub in_use_per_entity: f64,
    pub mdbx_written_bytes: u64,
    pub proc_write_bytes: u64,
    /// Includes the mapped pages of the MDBX file.
    pub rss_bytes: u64,
    /// The loader's own memory (`RssAnon`).
    pub anon_bytes: u64,
    pub in_use_growth_pct: Option<f64>,
    pub file_growth_pct: Option<f64>,
    pub verdict: &'static str,
}

pub const HEADER: &str = "commit_from,commit_to,commits,unix_ms,wall_s,aux_s,blocks_per_s,busy_s,\
creates,updates,extends,deletes,purged,purge_queries,live,purge_cursor,backlog_blocks,\
backlog_entities,window_slots,block_p50_ms,block_p99_ms,block_max_ms,purge_p50_ms,purge_p99_ms,\
purge_share,seal_p50_ms,seal_p99_ms,commit_p50_ms,commit_p99_ms,payload_bytes,file_bytes,\
pages_allocated,pages_free,in_use_bytes,in_use_per_entity,mdbx_written_bytes,proc_write_bytes,\
rss_bytes,anon_bytes,in_use_growth_pct,file_growth_pct,verdict";

impl Row {
    pub fn csv(&self) -> String {
        let pct = |v: Option<f64>| v.map(|v| format!("{v:.3}")).unwrap_or_default();
        format!(
            "{},{},{},{},{:.3},{:.3},{:.2},{:.3},{},{},{},{},{},{},{},{},{},{},{},{:.3},{:.3},{:.3},\
             {:.3},{:.3},{:.4},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},{:.1},{},{},{},{},{},{},{}",
            self.commit_from,
            self.commit_to,
            self.commits,
            self.unix_ms,
            self.wall_s,
            self.aux_s,
            self.blocks_per_s,
            self.busy_s,
            self.creates,
            self.updates,
            self.extends,
            self.deletes,
            self.purged,
            self.purge_queries,
            self.live,
            self.purge_cursor,
            self.backlog_blocks,
            self.backlog_entities,
            self.window_slots,
            self.block_p50_ms,
            self.block_p99_ms,
            self.block_max_ms,
            self.purge_p50_ms,
            self.purge_p99_ms,
            self.purge_share,
            self.seal_p50_ms,
            self.seal_p99_ms,
            self.commit_p50_ms,
            self.commit_p99_ms,
            self.payload_bytes,
            self.file_bytes,
            self.pages_allocated,
            self.pages_free,
            self.in_use_bytes,
            self.in_use_per_entity,
            self.mdbx_written_bytes,
            self.proc_write_bytes,
            self.rss_bytes,
            self.anon_bytes,
            pct(self.in_use_growth_pct),
            pct(self.file_growth_pct),
            self.verdict
        )
    }
}

pub fn unix_ms() -> u64 {
    (SystemTime::now().duration_since(UNIX_EPOCH)).map_or(0, |d| d.as_millis() as u64)
}

/// The smallest value at or above the `q` quantile; 0 for no values.
pub fn quantile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_pick_a_value_at_or_above() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(quantile(&values, 0.5), 50.0);
        assert_eq!(quantile(&values, 0.99), 99.0);
        assert_eq!(quantile(&values, 1.0), 100.0);
        assert_eq!(quantile(&[3.0], 0.99), 3.0);
        assert_eq!(quantile(&[], 0.5), 0.0);
    }

    #[test]
    fn the_header_matches_the_row() {
        let window = Window::new(
            1,
            Counters {
                mdbx_written: 0,
                proc_written: 0,
            },
        );
        let readings = Readings {
            live: 10,
            purge_cursor: 1,
            backlog_entities: 0,
            window_slots: 10,
            file_bytes: 1 << 20,
            page_size: 4096,
            pages_allocated: 100,
            pages_free: 20,
            mdbx_written: 4096,
            proc_written: 0,
            rss_bytes: 1,
            anon_bytes: 1,
        };
        let row = window.close(0, &readings);
        assert_eq!(row.in_use_bytes, 80 * 4096);
        assert_eq!(row.csv().split(',').count(), HEADER.split(',').count());
    }
}
