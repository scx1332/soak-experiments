//! Runs the binary on a tiny configuration: once straight to commit 300, and
//! once stopped by SIGTERM, resumed, killed with SIGKILL, and resumed again to
//! 300. Both must pass every self-check and end with the same state root,
//! which shows that resuming rebuilds exactly what the loader knew.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_golemdb-soak");
const TARGET: u64 = 300;

fn config(max_commits: u64, blocks_per_second: u64) -> String {
    purge_config(max_commits, blocks_per_second, "purge_limit = 50")
}

/// `purge` holds the purge keys of `[operations]`.
fn purge_config(max_commits: u64, blocks_per_second: u64, purge: &str) -> String {
    format!(
        r#"
seed = 11
[database]
hash = "keccak-256"
limits = {{ max_cell_name_len = 32, max_str_len = 64, max_bytes_len = 1024 }}
max_map_size_gib = 1
pruning_window = 16
[population]
target_entities = {TARGET}
lifetime_blocks = 40
lifetime_spread = 0.5
fill_rate = 100
[operations]
updates_per_block = 3
extends_per_block = 1.5
deletes_per_block = 1
{purge}
[pacing]
blocks_per_second = {blocks_per_second}
[stop]
max_commits = {max_commits}
min_free_disk_gib = 0.01
[metrics]
window_commits = 20
tables_every = 100
checks_every = 50
check_samples = 8
queries_every = 100
query_runs = 2
progress_secs = 1
[growth]
warmup_commits = 60
baseline_windows = 2
[shape]
attributes = [
    {{ name = "project", type = "str", cardinality = 5, distribution = "zipf", len = 16 }},
    {{ name = "id", type = "str", distribution = "unique", len = 36 }},
    {{ name = "status", type = "str", cardinality = 4, len = 8 }},
]
fields = [{{ name = "payload", type = "bytes", len = [{{ min = 64, max = 512, weight = 1 }}] }}]
[[queries]]
name = "status"
filter = {{ eq = {{ status = "random" }} }}
limit = 10
[[queries]]
name = "expiring soon"
filter = {{ expires_within = 10 }}
count = true
"#
    )
}

struct Run {
    dir: PathBuf,
}

impl Run {
    fn new(root: &Path, name: &str) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn command(&self, config: &str, flags: &[&str]) -> Command {
        let path = self.dir.join("config.toml");
        std::fs::write(&path, config).unwrap();
        let mut command = Command::new(BIN);
        command
            .arg(&path)
            .arg("--db-dir")
            .arg(self.dir.join("db"))
            .arg("--out")
            .arg(self.dir.join("out"))
            .args(flags)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, config: &str, flags: &[&str]) -> Output {
        self.command(config, flags).output().unwrap()
    }

    fn spawn(&self, config: &str, flags: &[&str]) -> Child {
        self.command(config, flags).spawn().unwrap()
    }

    fn summary(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("out/summary.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn lines(&self, file: &str) -> Vec<String> {
        let text = std::fs::read_to_string(self.dir.join("out").join(file)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// Waits until `done` holds.
    fn wait(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn ok(output: &Output) {
    assert!(
        output.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Every self-check row passed, and there are some.
fn checks_passed(run: &Run) -> usize {
    let lines = run.lines("checks.csv");
    let rows = &lines[1..];
    assert!(!rows.is_empty());
    for row in rows {
        assert_eq!(row.split(',').nth(2), Some("true"), "{row}");
    }
    rows.len()
}

#[test]
fn stop_kill_and_resume_reach_the_same_state_as_a_straight_run() {
    let base = std::env::temp_dir();
    let root = tempfile::Builder::new()
        .prefix("golemdb-soak-e2e")
        .tempdir_in(base)
        .unwrap();

    let straight = Run::new(root.path(), "straight");
    ok(&straight.run(&config(TARGET, 0), &[]));
    let expected = straight.summary();
    assert_eq!(expected["status"], "stopped");
    assert_eq!(expected["stop_reason"], "max_commits");
    assert_eq!(expected["head"], TARGET);
    assert_eq!(expected["state"]["live"], TARGET);
    checks_passed(&straight);
    // After the fill (3 blocks) the population holds at the target.
    let windows = straight.lines("windows.csv");
    let header: Vec<&str> = windows[0].split(',').collect();
    let column = |name| header.iter().position(|h| *h == name).unwrap();
    for row in &windows[1..] {
        let cells: Vec<&str> = row.split(',').collect();
        assert_eq!(cells[column("live")], TARGET.to_string(), "{row}");
        assert_eq!(cells[column("backlog_entities")], "0", "{row}");
    }
    assert!(
        windows[1..].iter().any(|r| r.ends_with(",ok")),
        "a verdict after the warm-up"
    );
    assert!(straight.lines("queries.csv").len() > 1);
    assert!(
        straight
            .lines("tables.csv")
            .iter()
            .any(|l| l.contains(",free,"))
    );

    let stopped = Run::new(root.path(), "stopped");
    // An existing database is refused without --resume or --fresh.
    ok(&stopped.run(&config(10, 0), &[]));
    let refused = stopped.run(&config(20, 0), &[]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--resume"));

    // SIGTERM: the current block finishes, the summary is written, exit 0.
    let child = stopped.spawn(&config(TARGET, 100), &["--fresh"]);
    stopped.wait("two windows", |run| run.lines("windows.csv").len() > 2);
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let output = child.wait_with_output().unwrap();
    ok(&output);
    let summary = stopped.summary();
    assert_eq!(summary["status"], "stopped");
    assert_eq!(summary["stop_reason"], "signal");
    let at_signal = summary["head"].as_u64().unwrap();
    assert!(at_signal < TARGET, "stopped at {at_signal}");

    // SIGKILL: no clean stop; the files written so far stay usable.
    let mut child = stopped.spawn(&config(TARGET, 100), &["--resume"]);
    stopped.wait("a summary of the resumed run", |run| {
        let summary = run.summary();
        summary["status"] == "running" && summary["head"].as_u64() > Some(at_signal)
    });
    child.kill().unwrap();
    child.wait().unwrap();

    let output = stopped.run(&config(TARGET, 0), &["--resume"]);
    ok(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("rebuilt"), "{stdout}");
    let resumed = stopped.summary();
    assert_eq!(resumed["head"], TARGET);
    assert_eq!(resumed["state_root"], expected["state_root"]);
    assert_eq!(resumed["state"], expected["state"]);
    assert!(checks_passed(&stopped) > checks_passed(&straight));
}

/// About 7.5 entities expire per block. A purge limited below that, or one
/// reading only 3 per expiry block, falls behind; reading further pages with
/// `offset` keeps up. Either way the database holds what the loader tracks.
#[test]
fn a_purge_that_falls_behind_or_pages_passes_the_checks() {
    let root = tempfile::Builder::new()
        .prefix("golemdb-soak-e2e")
        .tempdir_in(std::env::temp_dir())
        .unwrap();
    for (name, purge, behind) in [
        ("limited", "purge_limit = 4", true),
        ("one-page", "purge_limit = 50\npurge_page_size = 3", true),
        (
            "paging",
            "purge_limit = 50\npurge_page_size = 3\npurge_offset_paging = true",
            false,
        ),
    ] {
        let run = Run::new(root.path(), name);
        ok(&run.run(&purge_config(200, 0, purge), &[]));
        checks_passed(&run);
        let summary = run.summary();
        assert_eq!(summary["state"]["live"], TARGET, "{name}");
        let backlog = summary["backlog_entities"].as_u64().unwrap();
        assert_eq!(backlog > 0, behind, "{name}: backlog {backlog}");
        // Resuming rebuilds the backlog too.
        ok(&run.run(&purge_config(220, 0, purge), &["--resume"]));
        checks_passed(&run);
    }
}

/// The pruning window may change on resume: widened, the history check waits
/// until the new window has filled; narrowed, it applies at once.
#[test]
fn the_pruning_window_may_change_on_resume() {
    let root = tempfile::Builder::new()
        .prefix("golemdb-soak-e2e")
        .tempdir_in(std::env::temp_dir())
        .unwrap();
    let run = Run::new(root.path(), "window");
    let with_window = |max_commits, window: u64| {
        let window = format!("pruning_window = {window}");
        config(max_commits, 0).replace("pruning_window = 16", &window)
    };
    ok(&run.run(&with_window(100, 16), &[]));
    for (max_commits, window) in [(200, 40), (260, 8), (300, 16)] {
        ok(&run.run(&with_window(max_commits, window), &["--resume"]));
        assert_eq!(
            run.summary()["config"]["database"]["pruning_window"],
            window
        );
    }
    let lines = run.lines("checks.csv");
    let history_at = |commit: &str| {
        let prefix = format!("{commit},history_inside");
        lines.iter().filter(|l| l.starts_with(&prefix)).count()
    };
    // At commit 100 only the first run checked history: widened from 16 to
    // 40, the check waits until commit 100 + 24. Narrowed, it applies at once.
    assert_eq!(history_at("100"), 1);
    assert_eq!(history_at("150"), 1);
    assert_eq!(history_at("200"), 2);
    checks_passed(&run);
}

/// Everything of a trace but its comments, which name the node's settings.
fn blocks(run: &Run) -> Vec<String> {
    let lines = run.lines("trace.csv").into_iter();
    lines.filter(|line| !line.starts_with('#')).collect()
}

fn compare(a: &Run, b: &Run) -> Output {
    let trace = |run: &Run| run.dir.join("out/trace.csv");
    let mut command = Command::new(BIN);
    command.arg("compare").arg(trace(a)).arg(trace(b));
    command.output().unwrap()
}

/// Page size, pruning, pacing, queries, a kill and a resume are the node's
/// business: the trace of the same workload is the same to the byte.
#[test]
fn other_settings_and_a_kill_give_the_same_trace() {
    let root = tempfile::Builder::new()
        .prefix("golemdb-soak-e2e")
        .tempdir_in(std::env::temp_dir())
        .unwrap();
    let trace = "\n[trace]\ncontent_every = 50\n[stop]";
    let reference = Run::new(root.path(), "reference");
    let base = config(TARGET, 0).replace("\n[stop]", trace);
    ok(&reference.run(&base, &[]));
    let expected = blocks(&reference);
    assert_eq!(expected.len() as u64, TARGET + 2, "header, genesis, blocks");
    let with_content = expected.iter().filter(|l| !l.ends_with(','));
    assert_eq!(with_content.count(), 1 + 6, "header, every 50 blocks");

    let other = Run::new(root.path(), "other");
    let changed = |bps| {
        config(TARGET, bps)
            .replace("\n[stop]", trace)
            .replace("pruning_window = 16", "page_size = 16384")
            .replace("queries_every = 100", "queries_every = 7")
    };
    let mut child = other.spawn(&changed(100), &[]);
    other.wait("60 blocks", |run| run.lines("trace.csv").len() > 70);
    child.kill().unwrap();
    child.wait().unwrap();
    // A line the crash cut short.
    let path = other.dir.join("out/trace.csv");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("299,abc");
    std::fs::write(&path, text).unwrap();
    let reference_trace = reference.dir.join("out/trace.csv");
    let expect = ["--resume", "--expect", reference_trace.to_str().unwrap()];
    ok(&other.run(&changed(0), &expect));

    // A kill between the commit and its line may lose that one line.
    let found = blocks(&other);
    assert!(found.len() + 1 >= expected.len(), "{}", found.len());
    assert!(found.iter().all(|line| expected.contains(line)));
    let output = compare(&reference, &other);
    ok(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("SAME up to block 300"));
}

#[test]
fn a_run_stops_at_the_first_block_that_differs_from_the_expected_trace() {
    let root = tempfile::Builder::new()
        .prefix("golemdb-soak-e2e")
        .tempdir_in(std::env::temp_dir())
        .unwrap();
    let reference = Run::new(root.path(), "reference");
    ok(&reference.run(&config(120, 0), &[]));
    let path = reference.dir.join("out/trace.csv");
    let text = std::fs::read_to_string(&path).unwrap();
    let tampered: String = (text.lines())
        .map(|line| {
            let mut cells: Vec<String> = line.split(',').map(str::to_owned).collect();
            if cells[0] == "77" {
                cells[2] = "00".repeat(32);
            }
            cells.join(",") + "\n"
        })
        .collect();
    std::fs::write(&path, tampered).unwrap();

    let run = Run::new(root.path(), "run");
    let expect = ["--expect", path.to_str().unwrap()];
    let output = run.run(&config(TARGET, 0), &expect);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("block 77 differs from --expect in state_root"),
        "{stdout}"
    );
    let summary = run.summary();
    assert_eq!(summary["stop_reason"], "mismatch");
    assert_eq!(summary["head"], 77);
    assert_eq!(compare(&reference, &run).status.code(), Some(3));

    // Another workload is refused before `--fresh` deletes the database.
    let other = config(TARGET, 0).replace("seed = 11", "seed = 12");
    let output = run.run(&other, &["--fresh", expect[0], expect[1]]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("workloads differ"));
    assert!(run.dir.join("db/mdbx.dat").exists());
}
