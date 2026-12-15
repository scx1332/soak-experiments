//! `golemdb-soak probe`: short, targeted experiments that drive one workload
//! pattern through golemdb's public `Api` with pruning on and record, at
//! regular checkpoints, every table's entries and pages, the free list, the
//! bytes MDBX wrote and the time of the operations, seal and commit. At the
//! end it fits a least-squares line through the second half of the
//! checkpoints, per table, so a table that keeps growing while the live data
//! is constant shows as a slope. See README.md, "Probes".

mod costs;
mod patterns;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use golemdb_api::{
    Api, BranchId, CellLimits, Database, Genesis, HashAlgorithm, MdbxOptions, OpenConfig, OpenMode,
    PricingConfig, PruningConfig, RecordLimits,
};
use golemdb_storage::Store;
use golemdb_storage_mdbx::MdbxStore;

use crate::files::prepare_db_dir;
use crate::metrics::quantile;
use crate::run::Start;
use crate::space::{self, Space};
use crate::sys;

/// Cell limits of every probe database: names long enough for generated
/// names, strings at Arkiv's 64 bytes, byte fields up to 4 KiB.
pub const LIMITS: CellLimits = CellLimits {
    max_cell_name_len: 64,
    max_str_len: 64,
    max_bytes_len: 4096,
};

/// One workload pattern. `block` stages one commit's operations on `branch`
/// and returns how many record operations (create, patch, delete) it ran;
/// the runner seals and commits. `measure` runs at every checkpoint, outside
/// every timer, for probes that time queries or read something back.
pub trait Pattern {
    fn block(&mut self, db: &Database, branch: BranchId, commit: u64) -> Result<u64>;

    fn measure(&mut self, _db: &Database, _commit: u64) -> Result<Vec<(String, f64)>> {
        Ok(Vec::new())
    }
}

/// A probe in the list: its name, what it does, and how to build it from
/// its parameters.
pub struct Probe {
    pub name: &'static str,
    pub about: &'static str,
    /// `key=default` pairs, for `probe list`.
    pub params: &'static str,
    pub commits: u64,
    pub make: fn(&mut Params) -> Result<Box<dyn Pattern>>,
}

const PROBES: &[&[Probe]] = &[patterns::PROBES, costs::PROBES];

fn probes() -> impl Iterator<Item = &'static Probe> {
    PROBES.iter().flat_map(|list| list.iter())
}

/// `key=value` parameters of one probe run. Every key must be read by the
/// probe (a typo is an error), and the values it used, defaults included,
/// go into the summary.
pub struct Params {
    given: BTreeMap<String, String>,
    used: BTreeMap<String, String>,
}

impl Params {
    fn new(given: BTreeMap<String, String>) -> Self {
        Self {
            given,
            used: BTreeMap::new(),
        }
    }

    pub fn str(&mut self, key: &str, default: &str) -> String {
        let value = self.given.get(key).cloned().unwrap_or(default.to_owned());
        self.used.insert(key.to_owned(), value.clone());
        value
    }

    pub fn u64(&mut self, key: &str, default: u64) -> Result<u64> {
        let value = self.str(key, &default.to_string());
        value.parse().with_context(|| format!("{key}={value}"))
    }

    pub fn f64(&mut self, key: &str, default: f64) -> Result<f64> {
        let value = self.str(key, &default.to_string());
        value.parse().with_context(|| format!("{key}={value}"))
    }

    /// One of `choices`; the first is the default.
    pub fn choice(&mut self, key: &str, choices: &[&str]) -> Result<String> {
        let value = self.str(key, choices[0]);
        ensure!(
            choices.contains(&value.as_str()),
            "{key}={value}: one of {choices:?}"
        );
        Ok(value)
    }

    fn unused(&self) -> Vec<&str> {
        (self.given.keys())
            .filter(|k| !self.used.contains_key(*k))
            .map(String::as_str)
            .collect()
    }

    fn describe(&self) -> String {
        let pairs: Vec<String> = (self.used.iter())
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        pairs.join(" ")
    }
}

struct Options {
    commits: u64,
    every: u64,
    window: u64,
    seed: u64,
    db_dir: PathBuf,
    out: PathBuf,
    keep: bool,
    max_file_gib: f64,
    max_fs_used_gib: f64,
}

const USAGE: &str = "usage: golemdb-soak probe list\n       golemdb-soak probe <name> \
                     [key=value ...] [--commits N] [--every N] [--window N] [--seed N] \
                     [--db-dir DIR] [--out PREFIX] [--keep] [--max-file-gib G] \
                     [--max-fs-used-gib G]";

pub fn main(args: &[String]) -> Result<ExitCode> {
    let Some((name, rest)) = args.split_first() else {
        bail!(USAGE)
    };
    if name == "list" {
        for probe in probes() {
            println!(
                "{:<12} {} commits; {}",
                probe.name, probe.commits, probe.about
            );
            if !probe.params.is_empty() {
                println!("{:<12} params: {}", "", probe.params);
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let Some(probe) = probes().find(|p| p.name == name) else {
        bail!("no probe `{name}`; `golemdb-soak probe list` lists them")
    };
    let mut given = BTreeMap::new();
    let mut flags: BTreeMap<&str, String> = BTreeMap::new();
    let mut keep = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if arg == "--keep" {
            keep = true;
        } else if let Some(flag) = arg.strip_prefix("--") {
            let value = it
                .next()
                .with_context(|| format!("--{flag} needs a value"))?;
            flags.insert(flag, value.clone());
        } else if let Some((key, value)) = arg.split_once('=') {
            given.insert(key.to_owned(), value.to_owned());
        } else {
            bail!("unexpected argument `{arg}`\n{USAGE}");
        }
    }
    let number = |flags: &mut BTreeMap<&str, String>, flag: &str, default: f64| -> Result<f64> {
        match flags.remove(flag) {
            Some(v) => v.parse().with_context(|| format!("--{flag} {v}")),
            None => Ok(default),
        }
    };
    let commits = number(&mut flags, "commits", probe.commits as f64)? as u64;
    let every = number(&mut flags, "every", (commits / 40).max(1) as f64)? as u64;
    let options = Options {
        commits,
        every: every.max(1),
        window: number(&mut flags, "window", 64.0)? as u64,
        seed: number(&mut flags, "seed", 1.0)? as u64,
        db_dir: PathBuf::from(
            flags
                .remove("db-dir")
                .unwrap_or(format!("/dev/shm/soak-probes/{name}")),
        ),
        out: PathBuf::from(
            flags
                .remove("out")
                .unwrap_or(format!("probe-out/{name}-c{commits}")),
        ),
        keep,
        max_file_gib: number(&mut flags, "max-file-gib", 4.0)?,
        max_fs_used_gib: number(&mut flags, "max-fs-used-gib", 12.0)?,
    };
    if let Some(flag) = flags.keys().next() {
        bail!("unknown flag --{flag}\n{USAGE}");
    }
    let mut params = Params::new(given);
    let pattern = (probe.make)(&mut params)?;
    let unused = params.unused();
    ensure!(
        unused.is_empty(),
        "probe `{name}` has no parameter {unused:?} (params: {})",
        probe.params
    );
    run(probe, pattern, &params, &options)?;
    Ok(ExitCode::SUCCESS)
}

/// What one checkpoint read.
struct Checkpoint {
    commit: u64,
    space: Space,
    file_bytes: u64,
}

/// Per-commit timings since the last checkpoint.
#[derive(Default)]
struct Timings {
    ops: u64,
    ops_ms: Vec<f64>,
    seal_ms: Vec<f64>,
    commit_ms: Vec<f64>,
}

/// One `windows.csv` row: the commits since the previous checkpoint.
struct WindowRow {
    commit: u64,
    commits: u64,
    ops: u64,
    ops_ms_mean: f64,
    us_per_op: f64,
    seal_ms: [f64; 3],
    commit_ms: [f64; 3],
    written_per_commit: f64,
    file_bytes: u64,
    allocated: u64,
    free: u64,
    in_use: u64,
    anon_bytes: u64,
    wall_s: f64,
}

const WINDOWS_HEADER: &str = "commit,commits,ops,ops_ms_mean,us_per_op,seal_ms_p50,\
seal_ms_p99,seal_ms_mean,commit_ms_p50,commit_ms_p99,commit_ms_mean,written_bytes_per_commit,\
file_bytes,pages_allocated,pages_free,in_use_bytes,anon_bytes,wall_s";

impl WindowRow {
    fn csv(&self) -> String {
        let [s50, s99, smean] = self.seal_ms;
        let [c50, c99, cmean] = self.commit_ms;
        format!(
            "{},{},{},{:.4},{:.3},{s50:.4},{s99:.4},{smean:.4},{c50:.4},{c99:.4},{cmean:.4},{:.0},\
             {},{},{},{},{},{:.2}",
            self.commit,
            self.commits,
            self.ops,
            self.ops_ms_mean,
            self.us_per_op,
            self.written_per_commit,
            self.file_bytes,
            self.allocated,
            self.free,
            self.in_use,
            self.anon_bytes,
            self.wall_s
        )
    }
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// p50, p99 and mean.
fn stats(values: &[f64]) -> [f64; 3] {
    [quantile(values, 0.5), quantile(values, 0.99), mean(values)]
}

/// Least-squares slope of y over x; `None` for fewer than two distinct x.
pub fn slope(points: &[(f64, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    (sxx > 0.0).then(|| sxy / sxx)
}

fn open(options: &Options) -> Result<(MdbxStore, Database)> {
    prepare_db_dir(&options.db_dir, Start::Fresh)?;
    let mdbx = MdbxOptions {
        max_map_size: 16 << 30,
        page_size: 4096,
        ..MdbxOptions::default()
    };
    let store = MdbxStore::open_with_options(&options.db_dir, mdbx)
        .with_context(|| format!("opening MDBX in {}", options.db_dir.display()))?;
    let genesis = Genesis::new(
        HashAlgorithm::Keccak256,
        LIMITS,
        RecordLimits {
            max_cells: u64::MAX,
            max_indexed_cells: u64::MAX,
        },
        0,
        None,
        PricingConfig::zero(),
    );
    let config = OpenConfig::new(genesis)
        .with_mode(OpenMode::CreateNew)
        .with_pruning(PruningConfig::new(options.window));
    let db = Database::from_store(store.clone(), &config).context("opening golemdb")?;
    Ok((store, db))
}

fn written(store: &MdbxStore) -> Result<u64> {
    Ok((store.stats()?)
        .context("MDBX reports no storage stats")?
        .session_bytes_written)
}

/// Bytes in use on the filesystem holding `dir`.
fn fs_used_bytes(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir).with_context(|| format!("statvfs {}", dir.display()))?;
    Ok((stat.f_blocks - stat.f_bfree) * stat.f_frsize)
}

struct Outputs {
    windows: BufWriter<File>,
    tables: BufWriter<File>,
    measure: BufWriter<File>,
}

impl Outputs {
    fn create(prefix: &Path) -> Result<Self> {
        if let Some(dir) = prefix.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let open = |suffix: &str, header: &str| -> Result<BufWriter<File>> {
            let path = with_suffix(prefix, suffix);
            let mut file =
                BufWriter::new(File::create(&path).with_context(|| path.display().to_string())?);
            writeln!(file, "{header}")?;
            Ok(file)
        };
        Ok(Self {
            windows: open("windows.csv", WINDOWS_HEADER)?,
            tables: open("tables.csv", space::TABLES_HEADER)?,
            measure: open("measure.csv", "commit,name,value")?,
        })
    }

    fn flush(&mut self) -> Result<()> {
        self.windows.flush()?;
        self.tables.flush()?;
        self.measure.flush()?;
        Ok(())
    }
}

fn with_suffix(prefix: &Path, suffix: &str) -> PathBuf {
    let mut name = prefix.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

fn run(
    probe: &Probe,
    mut pattern: Box<dyn Pattern>,
    params: &Params,
    options: &Options,
) -> Result<()> {
    std::fs::create_dir_all(&options.db_dir)?;
    let used = fs_used_bytes(&options.db_dir)? as f64 / (1u64 << 30) as f64;
    ensure!(
        used < options.max_fs_used_gib,
        "the filesystem of {} already has {used:.1} GiB in use (limit {} GiB)",
        options.db_dir.display(),
        options.max_fs_used_gib
    );
    let (store, db) = open(options)?;
    let mut out = Outputs::create(&options.out)?;
    println!(
        "probe {} {} --commits {} --every {} --window {} --seed {}",
        probe.name,
        params.describe(),
        options.commits,
        options.every,
        options.window,
        options.seed
    );
    let started = Instant::now();
    let mut checkpoints = Vec::new();
    let mut windows: Vec<WindowRow> = Vec::new();
    let mut timings = Timings::default();
    let mut last = (Instant::now(), written(&store)?, 0u64);
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mut checkpoint = |commit: u64,
                          timings: &mut Timings,
                          pattern: &mut Box<dyn Pattern>,
                          out: &mut Outputs,
                          checkpoints: &mut Vec<Checkpoint>,
                          windows: &mut Vec<WindowRow>|
     -> Result<()> {
        let space = space::read(&options.db_dir)?;
        let file_bytes = sys::file_bytes(&options.db_dir)?;
        let now_written = written(&store)?;
        let (_, anon) = sys::rss_bytes()?;
        let page = space.page_size;
        let commits = commit - last.2;
        let ops_total: f64 = timings.ops_ms.iter().sum();
        let row = WindowRow {
            commit,
            commits,
            ops: timings.ops,
            ops_ms_mean: mean(&timings.ops_ms),
            us_per_op: if timings.ops > 0 {
                ops_total * 1000.0 / timings.ops as f64
            } else {
                0.0
            },
            seal_ms: stats(&timings.seal_ms),
            commit_ms: stats(&timings.commit_ms),
            written_per_commit: (now_written - last.1) as f64 / commits.max(1) as f64,
            file_bytes,
            allocated: space.allocated_pages(),
            free: space.free_pages(),
            in_use: space.allocated_pages().saturating_sub(space.free_pages()) * page,
            anon_bytes: anon,
            wall_s: last.0.elapsed().as_secs_f64(),
        };
        writeln!(out.windows, "{}", row.csv())?;
        for line in space.csv(commit) {
            writeln!(out.tables, "{line}")?;
        }
        for (name, value) in pattern.measure(&db, commit)? {
            writeln!(out.measure, "{commit},{name},{value}")?;
        }
        out.flush()?;
        println!(
            "commit {commit:>7}  {:>7.0} c/s  in-use {:>8.2} MiB  free {:>8.2} MiB  file {:>8.2} MiB  \
             ops {:>8.3} ms  seal {:>7.3} ms  commit {:>7.3} ms  {:>9.0} B written/commit",
            commits as f64 / row.wall_s.max(1e-9),
            row.in_use as f64 / (1 << 20) as f64,
            (row.free * page) as f64 / (1 << 20) as f64,
            file_bytes as f64 / (1 << 20) as f64,
            row.ops_ms_mean,
            row.seal_ms[2],
            row.commit_ms[2],
            row.written_per_commit
        );
        ensure!(
            (file_bytes as f64) < options.max_file_gib * (1u64 << 30) as f64,
            "the database file reached {:.2} GiB (limit {} GiB)",
            file_bytes as f64 / (1u64 << 30) as f64,
            options.max_file_gib
        );
        let used = fs_used_bytes(&options.db_dir)? as f64 / (1u64 << 30) as f64;
        ensure!(
            used < options.max_fs_used_gib,
            "the filesystem of the database has {used:.1} GiB in use (limit {} GiB)",
            options.max_fs_used_gib
        );
        checkpoints.push(Checkpoint {
            commit,
            space,
            file_bytes,
        });
        windows.push(row);
        *timings = Timings::default();
        last = (Instant::now(), written(&store)?, commit);
        Ok(())
    };
    checkpoint(
        0,
        &mut timings,
        &mut pattern,
        &mut out,
        &mut checkpoints,
        &mut windows,
    )?;
    for commit in 1..=options.commits {
        let branch = db.begin()?;
        let start = Instant::now();
        let ops = pattern
            .block(&db, branch, commit)
            .with_context(|| format!("operations of commit {commit}"))?;
        let ops_time = start.elapsed();
        let start = Instant::now();
        db.seal(branch)
            .with_context(|| format!("sealing commit {commit}"))?;
        let seal = start.elapsed();
        let start = Instant::now();
        let id = db
            .commit(branch)
            .with_context(|| format!("committing {commit}"))?;
        let commit_time = start.elapsed();
        ensure!(id.get() == commit, "commit {commit} was published as {id}");
        timings.ops += ops;
        timings.ops_ms.push(ms(ops_time));
        timings.seal_ms.push(ms(seal));
        timings.commit_ms.push(ms(commit_time));
        if commit.is_multiple_of(options.every) || commit == options.commits {
            checkpoint(
                commit,
                &mut timings,
                &mut pattern,
                &mut out,
                &mut checkpoints,
                &mut windows,
            )?;
        }
    }
    let (summary, slopes) = summarize(probe, params, options, &checkpoints, &windows, started);
    print!("{summary}");
    for (suffix, text) in [("summary.txt", &summary), ("slopes.csv", &slopes)] {
        let path = with_suffix(&options.out, suffix);
        std::fs::write(&path, text).with_context(|| path.display().to_string())?;
    }
    drop(db);
    drop(store);
    if !options.keep {
        prepare_db_dir(&options.db_dir, Start::Fresh)?;
        let _ = std::fs::remove_dir(&options.db_dir);
    }
    Ok(())
}

/// The summary: per table, its entries and bytes at the middle and the end
/// of the run and their least-squares slopes per commit over the second
/// half; the same for the space outside tables; the second half's timings.
fn summarize(
    probe: &Probe,
    params: &Params,
    options: &Options,
    checkpoints: &[Checkpoint],
    windows: &[WindowRow],
    started: Instant,
) -> (String, String) {
    let half = options.commits / 2;
    let second: Vec<&Checkpoint> = checkpoints.iter().filter(|c| c.commit >= half).collect();
    let mut s = format!(
        "probe {}\nparams {}\ncommits {} every {} window {} seed {}\nwall {:.1} s\n\
         golemdb {}\n\nslopes over commits {}..={} ({} checkpoints); bytes are MDBX pages x page size\n\n",
        probe.name,
        params.describe(),
        options.commits,
        options.every,
        options.window,
        options.seed,
        started.elapsed().as_secs_f64(),
        env!("GOLEMDB_REV"),
        second.first().map_or(0, |c| c.commit),
        options.commits,
        second.len()
    );
    s += &format!(
        "{:<26} {:>12} {:>12} {:>13} {:>12} {:>12} {:>13}\n",
        "table", "entries@mid", "entries@end", "entries/cmt", "MiB@mid", "MiB@end", "bytes/cmt"
    );
    let (Some(first), Some(end)) = (second.first(), second.last()) else {
        return (s + "no checkpoints\n", String::new());
    };
    let page = end.space.page_size;
    let mut csv = SLOPES_HEADER.to_owned() + "\n";
    let mib = |pages: u64| (pages * page) as f64 / (1 << 20) as f64;
    for row in &end.space.rows {
        let find = |c: &Checkpoint| {
            (c.space.rows.iter())
                .find(|r| r.name == row.name && r.entries.is_some() == row.entries.is_some())
                .map(|r| (r.entries.unwrap_or(0), r.pages))
                .unwrap_or((0, 0))
        };
        let entries: Vec<(f64, f64)> = (second.iter())
            .map(|c| (c.commit as f64, find(c).0 as f64))
            .collect();
        let bytes: Vec<(f64, f64)> = (second.iter())
            .map(|c| (c.commit as f64, (find(c).1 * page) as f64))
            .collect();
        let (e0, p0) = find(first);
        let (e1, p1) = find(end);
        let fmt = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.3}"));
        let name = if row.entries.is_some() {
            row.name.clone()
        } else {
            format!("[{}]", row.name)
        };
        let (entries_mid, entries_end, entries_slope) = if row.entries.is_some() {
            (e0.to_string(), e1.to_string(), fmt(slope(&entries)))
        } else {
            ("".to_owned(), "".to_owned(), "".to_owned())
        };
        s += &format!(
            "{name:<26} {entries_mid:>12} {entries_end:>12} {entries_slope:>13} {:>12.3} {:>12.3} {:>13}\n",
            mib(p0),
            mib(p1),
            fmt(slope(&bytes))
        );
        csv += &format!(
            "{name},{entries_mid},{entries_end},{entries_slope},{},{},{}\n",
            p0 * page,
            p1 * page,
            fmt(slope(&bytes))
        );
    }
    let in_use: Vec<(f64, f64)> = (second.iter())
        .map(|c| {
            let pages = c
                .space
                .allocated_pages()
                .saturating_sub(c.space.free_pages());
            (c.commit as f64, (pages * page) as f64)
        })
        .collect();
    let files: Vec<(f64, f64)> = (second.iter())
        .map(|c| (c.commit as f64, c.file_bytes as f64))
        .collect();
    let fmt = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.1}"));
    s += &format!(
        "\nin-use (allocated - free) bytes/commit {}   file bytes/commit {}\n",
        fmt(slope(&in_use)),
        fmt(slope(&files))
    );
    csv += &format!(
        "[in-use],,,,{},{},{}\n",
        in_use.first().map_or(0.0, |p| p.1),
        in_use.last().map_or(0.0, |p| p.1),
        fmt(slope(&in_use))
    );
    let late: Vec<&WindowRow> = (windows.iter())
        .filter(|w| w.commit > half && w.commits > 0)
        .collect();
    let commits: u64 = late.iter().map(|w| w.commits).sum();
    let weighted = |f: fn(&WindowRow) -> f64| {
        late.iter().map(|w| f(w) * w.commits as f64).sum::<f64>() / commits.max(1) as f64
    };
    let ops: u64 = late.iter().map(|w| w.ops).sum();
    let op_ms: f64 = late
        .iter()
        .map(|w| w.ops_ms_mean * w.commits as f64)
        .sum::<f64>();
    s += &format!(
        "second half: {commits} commits, {ops} ops; per commit: ops {:.4} ms, seal {:.4} ms, commit {:.4} ms \
         (means; worst window p99 seal {:.3} ms, commit {:.3} ms); {:.2} us per operation (the pattern's block call: operations and value generation); \
         {:.0} bytes written per commit\n",
        weighted(|w| w.ops_ms_mean),
        weighted(|w| w.seal_ms[2]),
        weighted(|w| w.commit_ms[2]),
        late.iter().map(|w| w.seal_ms[1]).fold(0.0, f64::max),
        late.iter().map(|w| w.commit_ms[1]).fold(0.0, f64::max),
        if ops > 0 {
            op_ms * 1000.0 / ops as f64
        } else {
            0.0
        },
        weighted(|w| w.written_per_commit),
    );
    s += &format!(
        "loader memory (RssAnon) at mid {:.1} MiB, at end {:.1} MiB\n",
        (windows.iter())
            .find(|w| w.commit >= half)
            .map_or(0.0, |w| w.anon_bytes as f64 / (1 << 20) as f64),
        windows
            .last()
            .map_or(0.0, |w| w.anon_bytes as f64 / (1 << 20) as f64)
    );
    (s, csv)
}

const SLOPES_HEADER: &str =
    "table,entries_mid,entries_end,entries_per_commit,bytes_mid,bytes_end,bytes_per_commit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slope_of_a_line() {
        let points: Vec<(f64, f64)> = (0..10).map(|x| (x as f64, 3.0 * x as f64 + 7.0)).collect();
        assert!((slope(&points).unwrap() - 3.0).abs() < 1e-9);
        assert_eq!(slope(&[(1.0, 2.0)]), None);
        assert_eq!(slope(&[(1.0, 2.0), (1.0, 3.0)]), None);
    }

    #[test]
    fn params_report_defaults_and_unknown_keys() {
        let mut given = BTreeMap::new();
        given.insert("n".to_owned(), "5".to_owned());
        given.insert("typo".to_owned(), "1".to_owned());
        let mut params = Params::new(given);
        assert_eq!(params.u64("n", 1).unwrap(), 5);
        assert_eq!(params.u64("m", 2).unwrap(), 2);
        assert!(params.choice("mode", &["a", "b"]).is_ok());
        assert_eq!(params.unused(), ["typo"]);
        assert_eq!(params.describe(), "m=2 mode=a n=5");
    }

    #[test]
    fn every_probe_builds_with_its_defaults() {
        for probe in probes() {
            let mut params = Params::new(BTreeMap::new());
            assert!((probe.make)(&mut params).is_ok(), "{}", probe.name);
        }
    }
}
