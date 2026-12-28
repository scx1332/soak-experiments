//! The run: open or create the database, then blocks until a stop condition,
//! with windows, checks, queries, progress lines and the summary in between.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use golemdb_api::{
    Database, Genesis, OpenConfig, OpenMode, PricingConfig, PruningConfig, RecordLimits,
};
use golemdb_storage::Store;
use golemdb_storage_mdbx::MdbxStore;

use crate::block::{BlockReport, Loader, Workload};
use crate::checks::{self, History};
use crate::config::Config;
use crate::files::{Outputs, prepare_db_dir};
use crate::growth::{Growth, Verdict};
use crate::keys::Keys;
use crate::live::Live;
use crate::metrics::{self, Counters, Readings, Row, Window};
use crate::population;
use crate::queries::{self, At};
use crate::resume;
use crate::shape::Shape;
use crate::space;
use crate::state::State;
use crate::summary::{self, Previous, Summary};
use crate::sys;
use crate::trace::{self, Line, Trace, Writer};

const GIB: f64 = (1u64 << 30) as f64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// The database must not exist yet.
    New,
    /// Delete an existing database first.
    Fresh,
    /// Continue an existing database.
    Resume,
}

pub struct Options {
    pub config: PathBuf,
    pub db_dir: PathBuf,
    pub out: PathBuf,
    pub start: Start,
    /// A trace every block must match.
    pub expect: Option<PathBuf>,
    pub fail_on_growth: bool,
}

pub fn run(options: &Options) -> Result<ExitCode> {
    let config = Config::load(&options.config)?;
    for warning in config.warnings() {
        eprintln!("warning: {warning}");
    }
    let shape = Shape::new(&config.shape)?;
    queries::validate(&config.queries, &shape)?;
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        // A second signal exits at once.
        signal_hook::flag::register_conditional_shutdown(signal, 130, Arc::clone(&stop))?;
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    // Read first: a bad path must not cost the database `--fresh` deletes.
    let expected = options.expect.as_deref().map(Trace::read).transpose()?;
    if let Some(expected) = &expected {
        let workload = trace::workload_id(&config)?;
        expected.same_workload(&workload).context("--expect")?;
    }
    let resume = options.start == Start::Resume;
    prepare_db_dir(&options.db_dir, options.start)?;
    std::fs::create_dir_all(&options.out)
        .with_context(|| format!("creating {}", options.out.display()))?;

    // Opened here rather than by `Database`, to read MDBX's write counters.
    let store = MdbxStore::open_with_options(&options.db_dir, config.mdbx_options())
        .with_context(|| format!("opening MDBX in {}", options.db_dir.display()))?;
    let db = Database::from_store(store.clone(), &open_config(&config, resume))
        .context("opening golemdb")?;
    let keys = Keys::new(config.seed);
    let Some((state, live)) = starting_state(&db, &keys, &config, resume, &stop)? else {
        println!("stopped during the rebuild; nothing was written");
        return Ok(ExitCode::SUCCESS);
    };
    let head = state.block;
    let previous = resume.then(|| Previous::read(&options.out)).flatten();
    let old_window = previous.as_ref().map_or(0, Previous::pruning_window);
    let window = config.database.pruning_window;
    let history = window.map(|window| History {
        window,
        // Widened on restart: the old window's floor holds until the new one
        // catches up. Without a summary the old window is unknown.
        strict_from: head + window.saturating_sub(old_window),
    });
    let trace = Writer::open(&options.out, &config, db.info(), head, resume, expected)?;
    let growth = growth_tracker(&config, &state, previous.as_ref());
    let previous = previous.filter(|p| p.head == head);
    let mut soak = Soak {
        config: &config,
        options,
        db_dir: std::fs::canonicalize(&options.db_dir)?,
        store: &store,
        loader: Loader {
            db: &db,
            keys,
            shape,
            workload: Workload::new(&config),
            state,
            live,
        },
        outputs: Outputs::open(&options.out, resume)?,
        trace,
        mismatch: None,
        growth,
        window: Window::new(head + 1, counters(&store)?),
        latest: None,
        history,
        stop,
        started: Instant::now(),
        started_unix_ms: metrics::unix_ms(),
        first_started_unix_ms: (previous.as_ref())
            .map_or_else(metrics::unix_ms, |p| p.first_started_unix_ms),
        state_root: summary::hex(&db.info().state_root),
        checks_run: 0,
        checked_at: None,
        progress: (Instant::now(), head),
    };
    // Before any block: a resume after a kill learns this run's pruning window.
    soak.write_summary("running", None, None)?;
    let outcome = if resume { soak.checks() } else { Ok(()) };
    let outcome = outcome.and_then(|()| soak.blocks());
    soak.finish(outcome)
}

/// A new run's state, or a resumed one's read from the database with what
/// the loader knows of its entities rebuilt; `None` if a signal stopped the
/// rebuild.
fn starting_state(
    db: &Database,
    keys: &Keys,
    config: &Config,
    resume: bool,
    stop: &AtomicBool,
) -> Result<Option<(State, Live)>> {
    if !resume {
        let p = &config.population;
        let state = State {
            seed: config.seed,
            purge_cursor: 1,
            fill_end: population::fill_end(p.target_entities, p.fill_rate),
            ..State::default()
        };
        return Ok(Some((state, Live::new(0, 1))));
    }
    let state = resume::read_state(db)?;
    if state.seed != config.seed {
        bail!(
            "the database was written with seed {}, the config says {}: keys would not decode",
            state.seed,
            config.seed
        );
    }
    println!(
        "resuming at block {}: {} entities, purge cursor {}, rebuilding from the index",
        state.block, state.live, state.purge_cursor
    );
    let started = Instant::now();
    let page = config.operations.purge_page_size;
    let Some(live) = resume::rebuild(db, keys, &state, page, stop)? else {
        return Ok(None);
    };
    println!(
        "  rebuilt {} entities in {:.1} s",
        live.count(),
        started.elapsed().as_secs_f64()
    );
    Ok(Some((state, live)))
}

/// Why the run stopped without an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopped {
    Signal,
    MaxCommits,
    MaxDuration,
    LowDisk,
    Growing,
    ExpectedEnd,
    Mismatch,
}

impl Stopped {
    fn as_str(self) -> &'static str {
        match self {
            Stopped::Signal => "signal",
            Stopped::MaxCommits => "max_commits",
            Stopped::MaxDuration => "max_duration",
            Stopped::LowDisk => "min_free_disk",
            Stopped::Growing => "growing",
            Stopped::ExpectedEnd => "expected_end",
            Stopped::Mismatch => "mismatch",
        }
    }
}

struct Soak<'a> {
    config: &'a Config,
    options: &'a Options,
    /// `options.db_dir`, absolute, for the summary.
    db_dir: PathBuf,
    store: &'a MdbxStore,
    loader: Loader<'a>,
    outputs: Outputs,
    trace: Writer,
    /// How the last block differs from the expected trace.
    mismatch: Option<String>,
    growth: Growth,
    window: Window,
    latest: Option<Row>,
    history: Option<History>,
    stop: Arc<AtomicBool>,
    started: Instant,
    started_unix_ms: u64,
    first_started_unix_ms: u64,
    state_root: String,
    checks_run: u64,
    /// The commit the self-checks last ran at.
    checked_at: Option<u64>,
    /// When the last progress line was printed, and at which commit.
    progress: (Instant, u64),
}

impl Soak<'_> {
    fn blocks(&mut self) -> Result<Stopped> {
        let deadline = self.config.max_duration().map(|d| self.started + d);
        let bps = self.config.pacing.blocks_per_second;
        let period = (bps > 0.0).then(|| Duration::from_secs_f64(1.0 / bps));
        let mut last_start: Option<Instant> = None;
        let m = &self.config.metrics;
        loop {
            if let Some(stopped) = self.stop_condition(deadline)? {
                return Ok(stopped);
            }
            if let (Some(period), Some(last)) = (period, last_start)
                && !self.wait_until(last + period)
            {
                return Ok(Stopped::Signal);
            }
            last_start = Some(Instant::now());
            let report = self.loader.block()?;
            self.state_root = summary::hex(&report.state_root);
            self.window.add(&report);
            let head = report.block;
            let aux = Instant::now();
            self.mismatch = self.record(&report)?;
            if self.mismatch.is_some() {
                return Ok(Stopped::Mismatch);
            }
            if head.is_multiple_of(m.checks_every) {
                self.checks()?;
            }
            if head.is_multiple_of(m.queries_every) && !self.config.queries.is_empty() {
                self.queries()?;
            }
            self.window.aux += aux.elapsed();
            if head.is_multiple_of(m.window_commits) {
                self.close_window(false)?;
                if self.options.fail_on_growth && self.growth.verdict == Verdict::Growing {
                    return Ok(Stopped::Growing);
                }
            }
            if self.progress.0.elapsed() >= Duration::from_secs(m.progress_secs) {
                self.print_progress();
            }
        }
    }

    /// The block's trace line; returns how it differs from the expected one.
    fn record(&mut self, report: &BlockReport) -> Result<Option<String>> {
        let block = report.block;
        let config = &self.config.trace;
        let last =
            self.config.stop.max_commits == Some(block) || self.trace.expected_end() == Some(block);
        let content = self.trace.expects_content(block)
            || (config.content_every > 0 && (last || block.is_multiple_of(config.content_every)));
        // With `--expect` every block is compared, so every block is recorded.
        let due = last || block.is_multiple_of(config.every) || self.options.expect.is_some();
        if !content && !due {
            return Ok(None);
        }
        let loader = &self.loader;
        let line = Line {
            input: report.input.clone(),
            state_root: summary::hex(&report.state_root),
            index_root: summary::hex(&report.index_root),
            content: if content {
                trace::content(loader.db, &loader.keys, &loader.live)?
            } else {
                String::new()
            },
        };
        self.trace.push(block, &line)
    }

    fn stop_condition(&self, deadline: Option<Instant>) -> Result<Option<Stopped>> {
        let stop = &self.config.stop;
        Ok(if self.stop.load(Ordering::Relaxed) {
            Some(Stopped::Signal)
        } else if stop
            .max_commits
            .is_some_and(|max| self.loader.state.block >= max)
        {
            Some(Stopped::MaxCommits)
        } else if (self.trace.expected_end()).is_some_and(|end| self.loader.state.block >= end) {
            Some(Stopped::ExpectedEnd)
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            Some(Stopped::MaxDuration)
        } else if (sys::free_disk_bytes(&self.options.db_dir)? as f64)
            < stop.min_free_disk_gib * GIB
        {
            Some(Stopped::LowDisk)
        } else {
            None
        })
    }

    /// Sleeps until `until`; false if a signal came first.
    fn wait_until(&self, until: Instant) -> bool {
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
        true
    }

    fn checks(&mut self) -> Result<()> {
        let results = checks::run(
            &self.loader,
            self.history.as_ref(),
            self.config.metrics.check_samples,
        )?;
        self.checks_run += 1;
        let head = self.loader.state.block;
        self.checked_at = Some(head);
        for check in &results {
            writeln!(
                self.outputs.checks,
                "{head},{},{},\"{}\",{:.3}",
                check.name,
                check.ok,
                check.detail.replace('"', "\"\""),
                check.ms
            )?;
        }
        self.outputs.checks.flush()?;
        if let Some(failed) = results.iter().find(|c| !c.ok) {
            bail!(
                "self-check `{}` failed at commit {head}: {}",
                failed.name,
                failed.detail
            );
        }
        Ok(())
    }

    fn queries(&mut self) -> Result<()> {
        let at = At {
            head: self.loader.state.block,
            live: Some(&self.loader.live),
        };
        let rows = queries::run(
            self.loader.db,
            &self.config.queries,
            &self.loader.shape,
            &at,
            self.config.seed,
            self.config.metrics.query_runs,
        )?;
        for row in rows {
            writeln!(
                self.outputs.queries,
                "{}",
                row.csv(at.head, self.loader.live.count())
            )?;
        }
        self.outputs.queries.flush()?;
        Ok(())
    }

    /// Writes the window's row, `tables.csv` when due or `last`, and the summary.
    fn close_window(&mut self, last: bool) -> Result<()> {
        let head = self.loader.state.block;
        let space = space::read(&self.options.db_dir)?;
        let now = counters(self.store)?;
        let live = &self.loader.live;
        let (rss_bytes, anon_bytes) = sys::rss_bytes()?;
        let readings = Readings {
            live: live.count(),
            purge_cursor: self.loader.state.purge_cursor,
            backlog_entities: live.expiries().up_to(head),
            window_slots: live.window(),
            file_bytes: sys::file_bytes(&self.options.db_dir)?,
            page_size: space.page_size,
            pages_allocated: space.allocated_pages(),
            pages_free: space.free_pages(),
            mdbx_written: now.mdbx_written,
            proc_written: now.proc_written,
            rss_bytes,
            anon_bytes,
        };
        let window = std::mem::replace(&mut self.window, Window::new(head + 1, now));
        let mut row = window.close(head, &readings);
        let verdict = self
            .growth
            .observe(row.commit_from, head, row.in_use_bytes, row.file_bytes);
        if let Some(point) = self.growth.latest.filter(|p| p.commit == head) {
            row.in_use_growth_pct = Some(point.in_use_growth_pct);
            row.file_growth_pct = Some(point.file_growth_pct);
        }
        row.verdict = verdict.as_str();
        writeln!(self.outputs.windows, "{}", row.csv())?;
        self.outputs.windows.flush()?;
        if last || head.is_multiple_of(self.config.metrics.tables_every) {
            for line in space.csv(head) {
                writeln!(self.outputs.tables, "{line}")?;
            }
            self.outputs.tables.flush()?;
        }
        self.latest = Some(row);
        self.write_summary("running", None, None)
    }

    fn print_progress(&mut self) {
        let (since, commit) = self.progress;
        let head = self.loader.state.block;
        let rate = (head - commit) as f64 / since.elapsed().as_secs_f64();
        let live = &self.loader.live;
        let cursor = self.loader.state.purge_cursor;
        let mut line = format!(
            "commit {head}  {rate:.1} blk/s  live {}/{}  backlog {} blk {} ent",
            live.count(),
            self.config.population.target_entities,
            (head + 1).saturating_sub(cursor),
            live.expiries().up_to(head),
        );
        if let Some(row) = &self.latest {
            line += &format!(
                "  file {:.2} GiB  in-use {:.2} GiB ({:.0} B/entity, at {})",
                row.file_bytes as f64 / GIB,
                row.in_use_bytes as f64 / GIB,
                row.in_use_per_entity,
                row.commit_to
            );
        }
        line += &format!("  verdict {}", self.growth.verdict.as_str());
        if let Some(point) = self.growth.latest {
            line += &format!(
                " (in-use {:+.1}%, file {:+.1}%)",
                point.in_use_growth_pct, point.file_growth_pct
            );
        }
        if let Some(trend) = self.growth.trend_bytes_per_mcommit() {
            line += &format!("  trend {:+.1} MiB/Mcommit", trend / (1 << 20) as f64);
        }
        if self.growth.file_max_commit > 0 {
            line += &format!("  file last grew at {}", self.growth.file_max_commit);
        }
        println!("{line}");
        self.progress = (Instant::now(), head);
    }

    fn write_summary(
        &self,
        status: &str,
        stop_reason: Option<&str>,
        error: Option<String>,
    ) -> Result<()> {
        let state = &self.loader.state;
        Summary {
            status,
            stop_reason,
            error,
            golemdb_rev: env!("GOLEMDB_REV"),
            loader_version: env!("CARGO_PKG_VERSION"),
            first_started_unix_ms: self.first_started_unix_ms,
            started_unix_ms: self.started_unix_ms,
            updated_unix_ms: metrics::unix_ms(),
            db_dir: &self.db_dir,
            config: self.config,
            head: state.block,
            state_root: self.state_root.clone(),
            state,
            backlog_entities: self.loader.live.expiries().up_to(state.block),
            checks_run: self.checks_run,
            latest_window: self.latest.as_ref(),
            growth: &self.growth,
            trend_bytes_per_mcommit: self.growth.trend_bytes_per_mcommit(),
        }
        .write(&self.options.out)
    }

    /// Closes the last window and writes the final summary. A clean stop
    /// runs the self-checks once more.
    fn finish(mut self, outcome: Result<Stopped>) -> Result<ExitCode> {
        let outcome = outcome.and_then(|stopped| {
            let head = self.loader.state.block;
            // After a mismatch the checks may fail too and would hide it.
            if head > 0 && self.checked_at != Some(head) && stopped != Stopped::Mismatch {
                self.checks()?;
            }
            if self.window.commits() > 0 {
                self.close_window(true)?;
            }
            Ok(stopped)
        });
        match outcome {
            Ok(stopped) => {
                self.write_summary("stopped", Some(stopped.as_str()), self.mismatch.clone())?;
                if self.progress.1 != self.loader.state.block {
                    self.print_progress();
                }
                println!(
                    "stopped ({}) at commit {}: verdict {}",
                    stopped.as_str(),
                    self.loader.state.block,
                    self.growth.verdict.as_str()
                );
                if let Some(mismatch) = &self.mismatch {
                    println!("MISMATCH: {mismatch}; the database is kept");
                } else if self.options.expect.is_some() {
                    println!("every block recorded in both traces matches --expect");
                }
                Ok(match stopped {
                    Stopped::Growing => ExitCode::from(2),
                    Stopped::Mismatch => ExitCode::from(trace::DIFFERENT),
                    _ => ExitCode::SUCCESS,
                })
            }
            Err(error) => {
                let message = format!("{error:#}");
                if let Err(e) = self.write_summary("failed", None, Some(message)) {
                    eprintln!("error: writing the summary: {e:#}");
                }
                Err(error)
            }
        }
    }
}

/// The growth tracker: the previous run's when it measured the same workload.
fn growth_tracker(config: &Config, state: &State, previous: Option<&Previous>) -> Growth {
    let g = &config.growth;
    let warmup = config.warmup_commits();
    let fresh = |steady_from| Growth::new(steady_from, g.baseline_windows, g.max_growth_percent);
    let Some(previous) = previous else {
        if state.block > 0 {
            eprintln!(
                "warning: no readable summary.json to resume the growth verdict from; starting a new baseline"
            );
        }
        return fresh((state.fill_end + warmup).max(state.block + 1));
    };
    let same = serde_json::to_value(config).is_ok_and(|now| {
        ["seed", "database", "population", "operations", "shape"]
            .iter()
            .all(|key| now.get(key) == previous.config.get(key))
    });
    if !same {
        eprintln!(
            "warning: the workload changed since the last summary; the growth verdict starts over after a warm-up"
        );
        return fresh(state.block + 1 + warmup);
    }
    if previous.head > state.block {
        eprintln!("warning: summary.json is ahead of the database; starting a new baseline");
        return fresh((state.fill_end + warmup).max(state.block + 1));
    }
    previous.growth.clone()
}

fn open_config(config: &Config, resume: bool) -> OpenConfig {
    let db = &config.database;
    let genesis = Genesis::new(
        db.hash,
        db.limits,
        // The soak measures engine work, not the per-record caps.
        RecordLimits {
            max_cells: u64::MAX,
            max_indexed_cells: u64::MAX,
        },
        0,
        None,
        // Nothing is charged: every operation runs with an unlimited budget.
        PricingConfig::zero(),
    );
    let mode = if resume {
        OpenMode::ExistingOnly
    } else {
        OpenMode::CreateNew
    };
    let open = OpenConfig::new(genesis).with_mode(mode);
    match db.pruning_window {
        Some(window) => open.with_pruning(PruningConfig::new(window)),
        None => open,
    }
}

fn counters(store: &MdbxStore) -> Result<Counters> {
    let stats = store.stats()?.context("MDBX reports no storage stats")?;
    Ok(Counters {
        mdbx_written: stats.session_bytes_written,
        proc_written: sys::write_bytes()?,
    })
}
