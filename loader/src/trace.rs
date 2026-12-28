//! `trace.csv`: what went into every block and the state that came out, so
//! runs of one workload on other machines, configurations or golemdb versions
//! can be compared block by block. See README.md, "Reproducing a run".

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use golemdb_api::{
    Api, Budget, CellKind, CellName, CellValue, Database, OpenInfo, PatchChange, ReadTarget,
    RecordKey, RecordOp, op,
};
use serde_json::json;

use crate::config::Config;
use crate::keys::{Keys, STATE_KEY};
use crate::live::Live;
use crate::summary::hex;

pub const FILE: &str = "trace.csv";
const MAGIC: &str = "# golemdb-soak-trace 1";
const COLUMNS: &str = "block,input,state_root,index_root,content";

/// Bumped when the same configuration starts to generate other operations:
/// traces of different generators must not be compared.
const GENERATOR: u32 = 2;

/// Exit code of a comparison that found a difference.
pub const DIFFERENT: u8 = 3;

/// Identifies the input: the hash of every setting that decides which
/// operations a block holds. Storage, pruning, pacing, metrics and queries
/// are left out, as they must not change the state.
pub fn workload_id(config: &Config) -> Result<String> {
    let input = json!({
        "generator": GENERATOR,
        "seed": config.seed,
        "hash": config.database.hash,
        "limits": config.database.limits,
        "population": config.population,
        "operations": config.operations,
        "shape": config.shape,
    });
    Ok(blake3::hash(input.to_string().as_bytes())
        .to_hex()
        .to_string())
}

/// Hashes operations or records. Every part is prefixed with its length, so
/// different sequences cannot give the same bytes.
#[derive(Default)]
pub struct Digest(blake3::Hasher);

impl Digest {
    fn part(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn cell(&mut self, name: &CellName, value: &CellValue, kind: CellKind) {
        self.part(name.as_bytes());
        self.part(match kind {
            CellKind::Field => b"f",
            CellKind::Attribute => b"a",
        });
        // Not golemdb's encoding, which may differ between versions.
        if let Some(v) = value.as_u64() {
            self.part(b"u64");
            self.part(&v.to_le_bytes());
        } else if let Some(v) = value.as_str() {
            self.part(b"str");
            self.part(v.as_bytes());
        } else if let Some(v) = value.as_bytes() {
            self.part(b"bytes");
            self.part(v);
        } else {
            self.part(format!("{value:?}").as_bytes());
        }
    }

    pub fn create(&mut self, op: &RecordOp<op::Create>) {
        self.part(b"create");
        self.part(&op.record_key().0);
        self.part(&(op.entries().len() as u64).to_le_bytes());
        for entry in op.entries() {
            self.cell(&entry.name, &entry.value, entry.kind);
        }
    }

    pub fn patch(&mut self, op: &RecordOp<op::Patch>) {
        self.part(b"patch");
        self.part(&op.record_key().0);
        self.part(&(op.entries().len() as u64).to_le_bytes());
        for entry in op.entries() {
            match &entry.change {
                PatchChange::Write { value, kind } => self.cell(&entry.name, value, *kind),
                other => self.part(format!("{:?} {other:?}", entry.name).as_bytes()),
            }
        }
    }

    pub fn delete(&mut self, key: RecordKey) {
        self.part(b"delete");
        self.part(&key.0);
    }

    pub fn finish(&self) -> String {
        self.0.finalize().to_hex()[..32].to_owned()
    }
}

/// The digest of everything the database returns at the head: the state
/// record and every live entity, in entity order, read with `get`. It does not
/// depend on how golemdb computes its roots.
pub fn content(db: &Database, keys: &Keys, live: &Live) -> Result<String> {
    let mut digest = Digest::default();
    let mut read = |key: RecordKey| -> Result<()> {
        let get = RecordOp::get(key, Budget::Unlimited);
        let record = (db.get(ReadTarget::Head, get).into_result())
            .with_context(|| format!("reading {key:?} for the content digest"))?;
        digest.part(&key.0);
        digest.part(&(record.cells.len() as u64).to_le_bytes());
        for (name, value) in &record.cells {
            digest.cell(name, value, value.kind());
        }
        Ok(())
    };
    read(STATE_KEY)?;
    for n in live.entities() {
        read(keys.key(n))?;
    }
    Ok(digest.finish())
}

/// One block's line. An empty value was not recorded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub input: String,
    pub state_root: String,
    pub index_root: String,
    pub content: String,
}

impl Line {
    fn values(&self) -> [(&'static str, &str); 4] {
        [
            ("input", &self.input),
            ("state_root", &self.state_root),
            ("index_root", &self.index_root),
            ("content", &self.content),
        ]
    }

    /// The columns recorded in both lines that differ.
    pub fn differences(&self, other: &Line) -> Vec<&'static str> {
        (self.values().into_iter().zip(other.values()))
            .filter(|((_, a), (_, b))| !a.is_empty() && !b.is_empty() && a != b)
            .map(|((name, _), _)| name)
            .collect()
    }
}

/// A trace read back.
#[derive(Debug, Default)]
pub struct Trace {
    pub header: BTreeMap<String, String>,
    pub lines: BTreeMap<u64, Line>,
}

impl Trace {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    fn parse(text: &str) -> Result<Self> {
        ensure!(text.starts_with(MAGIC), "not a golemdb-soak trace");
        // A killed run may leave a partial last line.
        let complete = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
        let mut trace = Self::default();
        for line in complete.lines().skip(1) {
            if let Some(comment) = line.strip_prefix("# ") {
                if let Some((key, value)) = comment.split_once('=')
                    && !key.contains(' ')
                {
                    let value = value.to_owned();
                    trace.header.entry(key.to_owned()).or_insert(value);
                }
                continue;
            }
            if line == COLUMNS {
                continue;
            }
            let cells: Vec<&str> = line.split(',').collect();
            let [block, input, state_root, index_root, content] = cells[..] else {
                bail!("a line with {} columns: {line}", cells.len());
            };
            let block = block.parse().with_context(|| format!("line `{line}`"))?;
            let line = Line {
                input: input.to_owned(),
                state_root: state_root.to_owned(),
                index_root: index_root.to_owned(),
                content: content.to_owned(),
            };
            ensure!(
                trace.lines.insert(block, line).is_none(),
                "block {block} appears twice"
            );
        }
        Ok(trace)
    }

    fn get(&self, key: &str) -> &str {
        self.header.get(key).map_or("?", String::as_str)
    }

    /// The last block recorded.
    pub fn last(&self) -> u64 {
        self.lines.keys().next_back().copied().unwrap_or(0)
    }

    /// Fails unless both traces come from the same workload.
    pub fn same_workload(&self, workload: &str) -> Result<()> {
        ensure!(
            self.get("workload") == workload,
            "the workloads differ ({} and {workload}): the seed, hash, limits, population, \
             operations and shape must be the same, and so must the loader's generator",
            self.get("workload")
        );
        Ok(())
    }
}

/// Appends lines to `trace.csv`.
pub struct Writer {
    file: File,
    /// The runs to match, line by line.
    expected: Option<Trace>,
}

impl Writer {
    /// A new trace, or the existing one cut back to `head` when resuming.
    pub fn open(
        out: &Path,
        config: &Config,
        genesis: &OpenInfo,
        head: u64,
        resume: bool,
        expected: Option<Trace>,
    ) -> Result<Self> {
        let path = out.join(FILE);
        let workload = workload_id(config)?;
        if let Some(expected) = &expected {
            expected.same_workload(&workload).context("--expect")?;
        }
        let rev = env!("GOLEMDB_REV");
        let mut writer = if resume && path.exists() {
            let mine = cut(&path, head)?;
            if mine.get("workload") != workload {
                eprintln!(
                    "warning: the workload changed since this trace began; \
                     it cannot be compared with other runs any more"
                );
            }
            let file = OpenOptions::new().append(true).open(&path)?;
            let mut writer = Self { file, expected };
            writeln!(writer.file, "# resumed after block {head} with {rev}")?;
            writer
        } else {
            let mut writer = Self {
                file: File::create(&path).with_context(|| path.display().to_string())?,
                expected,
            };
            write!(
                writer.file,
                "{MAGIC}\n# workload={workload}\n# seed={}\n# golemdb={rev}\n# loader={}\n\
                 # platform={}-{}\n# genesis={}\n# page_size={}\n# pruning_window={}\n{COLUMNS}\n",
                config.seed,
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH,
                std::env::consts::OS,
                hex(&genesis.genesis_id),
                config.mdbx_options().page_size,
                (config.database.pruning_window).map_or("none".to_owned(), |w| w.to_string()),
            )?;
            writer
        };
        if head == 0 && !resume {
            let line = Line {
                state_root: hex(&genesis.state_root),
                index_root: hex(&genesis.index_root),
                ..Line::default()
            };
            if let Some(difference) = writer.push(0, &line)? {
                bail!("{difference}");
            }
        } else if let Some(expected) = &writer.expected {
            // What was recorded before this process started counts too.
            let report = compare(&Trace::read(&path)?, expected);
            if let Some((column, block)) = report.first_difference() {
                bail!("before the resume, `{column}` already differs at block {block}");
            }
        }
        Ok(writer)
    }

    /// Writes one block, and says how it differs from the expected trace.
    pub fn push(&mut self, block: u64, line: &Line) -> Result<Option<String>> {
        // One write per line: a killed run loses at most the line being written.
        let text = format!(
            "{block},{},{},{},{}\n",
            line.input, line.state_root, line.index_root, line.content
        );
        self.file
            .write_all(text.as_bytes())
            .context("writing the trace")?;
        let Some(expected) = self.expected.as_ref().and_then(|e| e.lines.get(&block)) else {
            return Ok(None);
        };
        let different = line.differences(expected);
        Ok((!different.is_empty()).then(|| {
            format!(
                "block {block} differs from --expect in {}",
                different.join(", ")
            )
        }))
    }

    /// The last block of the expected trace, where a run against it ends.
    pub fn expected_end(&self) -> Option<u64> {
        self.expected.as_ref().map(Trace::last)
    }

    /// Whether the expected trace holds a content digest for `block`.
    pub fn expects_content(&self, block: u64) -> bool {
        (self.expected.as_ref())
            .and_then(|e| e.lines.get(&block))
            .is_some_and(|l| !l.content.is_empty())
    }
}

/// Drops a partial last line and any block after `head` (a crash can lose
/// the database's last commits' trace lines, or the reverse).
fn cut(path: &Path, head: u64) -> Result<Trace> {
    let text = std::fs::read_to_string(path)?;
    let complete = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
    let kept: String = (complete.split_inclusive('\n'))
        .filter(|line| {
            let block = line.split(',').next().and_then(|b| b.parse::<u64>().ok());
            block.is_none_or(|b| b <= head)
        })
        .collect();
    let trace = Trace::parse(&kept).with_context(|| path.display().to_string())?;
    if kept.len() != text.len() {
        let tmp = path.with_extension("csv.tmp");
        std::fs::write(&tmp, &kept)?;
        std::fs::rename(&tmp, path)?;
    }
    Ok(trace)
}

/// Per column: how many blocks both traces hold, and the first that differs.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// Blocks in both traces, genesis included.
    pub common: u64,
    pub last_common: u64,
    pub columns: Vec<(&'static str, u64, Option<u64>)>,
}

impl Report {
    /// The earliest difference of any column.
    pub fn first_difference(&self) -> Option<(&'static str, u64)> {
        (self.columns.iter())
            .filter_map(|&(name, _, first)| Some((name, first?)))
            .min_by_key(|&(_, block)| block)
    }

    fn first(&self, column: &str) -> Option<u64> {
        self.columns.iter().find(|c| c.0 == column)?.2
    }
}

pub fn compare(a: &Trace, b: &Trace) -> Report {
    let mut report = Report {
        common: 0,
        last_common: 0,
        columns: (Line::default().values().iter())
            .map(|&(name, _)| (name, 0, None))
            .collect(),
    };
    for (&block, line) in &a.lines {
        let Some(other) = b.lines.get(&block) else {
            continue;
        };
        report.common += 1;
        report.last_common = block;
        let pairs = line.values().into_iter().zip(other.values());
        for (column, ((_, x), (_, y))) in report.columns.iter_mut().zip(pairs) {
            if x.is_empty() || y.is_empty() {
                continue;
            }
            column.1 += 1;
            if x != y && column.2.is_none() {
                column.2 = Some(block);
            }
        }
    }
    report
}

/// `golemdb-soak compare <reference> <trace>...`
pub fn main(args: &[String]) -> Result<ExitCode> {
    let [reference, others @ ..] = args else {
        bail!("usage: golemdb-soak compare <reference trace.csv> <trace.csv>...");
    };
    ensure!(!others.is_empty(), "nothing to compare {reference} with");
    let a = Trace::read(Path::new(reference))?;
    describe("reference", reference, &a);
    let mut same = true;
    for path in others {
        let b = Trace::read(Path::new(path))?;
        describe("against", path, &b);
        a.same_workload(b.get("workload"))
            .with_context(|| format!("{reference} and {path}"))?;
        let report = compare(&a, &b);
        ensure!(
            report.last_common > 0,
            "{reference} and {path} have no block in common"
        );
        for (name, compared, first) in &report.columns {
            match first {
                Some(block) => println!("  {name:<11} DIFFERENT from block {block}"),
                None if *compared == 0 => println!("  {name:<11} not recorded in both"),
                None => println!("  {name:<11} same in all {compared} blocks compared"),
            }
        }
        match report.first_difference() {
            None => println!("  SAME up to block {}", report.last_common),
            Some((_, block)) => {
                same = false;
                println!("  DIFFERENT from block {block}: {}", explain(&report));
            }
        }
    }
    Ok(if same {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(DIFFERENT)
    })
}

fn describe(role: &str, path: &str, trace: &Trace) {
    println!(
        "{role} {path}: golemdb {}, {}, page size {}, pruning window {}, up to block {}",
        trace.get("golemdb"),
        trace.get("platform"),
        trace.get("page_size"),
        trace.get("pruning_window"),
        trace.last()
    );
}

/// Where to look first.
fn explain(report: &Report) -> &'static str {
    let roots = [report.first("state_root"), report.first("index_root")];
    let first_root = roots.into_iter().flatten().min();
    match (report.first("input"), first_root) {
        (Some(input), root) if root.is_none_or(|root| input <= root) => {
            "the operations differ first, so the database answered a purge query differently \
             or the generator is not deterministic"
        }
        (_, Some(0)) => "the genesis states differ, so every later root differs too",
        (_, Some(_)) if report.first("content").is_none() => {
            "the same operations gave other roots; the contents read back are the same \
             wherever both recorded them"
        }
        (_, Some(_)) => "the same operations gave another state",
        _ => "the roots agree but the contents read back do not",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(rows: &[&str]) -> Trace {
        let text = format!("{MAGIC}\n# workload=w\n{COLUMNS}\n{}\n", rows.join("\n"));
        Trace::parse(&text).unwrap()
    }

    #[test]
    fn equal_traces_compare_equal_up_to_the_shorter_one() {
        let a = trace(&["0,,g,h,", "1,a,b,c,", "2,d,e,f,x"]);
        let b = trace(&["0,,g,h,", "1,a,b,c,"]);
        let report = compare(&a, &b);
        assert_eq!(report.first_difference(), None);
        assert_eq!((report.common, report.last_common), (2, 1));
    }

    #[test]
    fn the_first_difference_of_every_column_is_found() {
        let a = trace(&["1,a,b,c,", "2,d,e,f,x", "3,g,h,i,"]);
        let b = trace(&["1,a,b,c,", "2,d,E,f,", "3,G,H,i,y"]);
        let report = compare(&a, &b);
        assert_eq!(report.first("state_root"), Some(2));
        assert_eq!(report.first("input"), Some(3));
        assert_eq!(report.first("index_root"), None);
        assert_eq!(report.columns[3], ("content", 0, None));
        assert_eq!(report.first_difference(), Some(("state_root", 2)));
    }

    #[test]
    fn a_partial_last_line_is_dropped_and_duplicates_are_refused() {
        let text = format!("{MAGIC}\n{COLUMNS}\n1,a,b,c,\n2,d,e");
        assert_eq!(Trace::parse(&text).unwrap().last(), 1);
        let text = format!("{MAGIC}\n{COLUMNS}\n1,a,b,c,\n1,a,b,c,\n");
        assert!(Trace::parse(&text).is_err());
        assert!(Trace::parse("block,input\n").is_err());
    }

    #[test]
    fn a_digest_separates_its_parts() {
        let digest = |parts: &[&[u8]]| {
            let mut digest = Digest::default();
            parts.iter().for_each(|p| digest.part(p));
            digest.finish()
        };
        assert_ne!(digest(&[b"ab", b"c"]), digest(&[b"a", b"bc"]));
        assert_eq!(digest(&[b"ab"]), digest(&[b"ab"]));
    }

    #[test]
    fn the_workload_id_covers_the_input_and_nothing_else() {
        let base = include_str!("../soak-small.toml");
        let id = |text: &str| workload_id(&Config::parse(text).unwrap()).unwrap();
        let changed = |from: &str, to: &str| {
            assert!(base.contains(from), "{from}");
            id(&base.replacen(from, to, 1))
        };
        assert_eq!(
            changed("pruning_window = 256", "page_size = 16384"),
            id(base)
        );
        assert_eq!(
            changed("checks_every = 500", "checks_every = 700"),
            id(base)
        );
        assert_ne!(changed("seed = 1", "seed = 2"), id(base));
        assert_ne!(changed("keccak-256", "blake3"), id(base));
        assert_ne!(changed("cardinality = 50,", "cardinality = 51,"), id(base));
        assert_ne!(changed("purge_limit = 100", "purge_limit = 99"), id(base));
    }
}
