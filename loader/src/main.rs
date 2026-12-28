//! golemdb-soak: an open-ended, Arkiv-like workload against golemdb's `Api`
//! that keeps the number of entities constant and measures whether the
//! database stops growing. See README.md.

mod block;
mod checks;
mod config;
mod files;
mod filters;
mod growth;
mod keys;
mod live;
mod metrics;
mod population;
mod probe;
mod purge;
mod queries;
mod resume;
mod run;
mod shape;
mod space;
mod state;
mod summary;
mod sys;
mod trace;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use run::{Options, Start};

const USAGE: &str = "usage: golemdb-soak <config.toml> --db-dir <dir> --out <dir> \
                     [--fresh | --resume] [--expect <trace.csv>] [--fail-on-growth]\n       \
                     golemdb-soak compare <reference trace.csv> <trace.csv>...\n       golemdb-soak probe list | <name> ...";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [flag, dir] if flag == "--table-stats" => {
            space::print(Path::new(dir)).map(|()| ExitCode::SUCCESS)
        }
        [command, rest @ ..] if command == "compare" => trace::main(rest),
        [command, rest @ ..] if command == "probe" => probe::main(rest),
        _ => parse(args).and_then(|options| run::run(&options)),
    };
    result.unwrap_or_else(|error| {
        eprintln!("error: {error:#}");
        ExitCode::FAILURE
    })
}

fn parse(args: Vec<String>) -> Result<Options> {
    let (mut config, mut db_dir, mut out) = (None, None, None);
    let (mut fresh, mut resume, mut fail_on_growth) = (false, false, false);
    let mut expect = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db-dir" => db_dir = Some(PathBuf::from(args.next().context(USAGE)?)),
            "--out" => out = Some(PathBuf::from(args.next().context(USAGE)?)),
            "--expect" => expect = Some(PathBuf::from(args.next().context(USAGE)?)),
            "--fresh" => fresh = true,
            "--resume" => resume = true,
            "--fail-on-growth" => fail_on_growth = true,
            "-h" | "--help" => bail!(USAGE),
            _ if config.is_none() && !arg.starts_with('-') => config = Some(PathBuf::from(arg)),
            _ => bail!("unexpected argument `{arg}`\n{USAGE}"),
        }
    }
    let (Some(config), Some(db_dir), Some(out)) = (config, db_dir, out) else {
        bail!(USAGE)
    };
    let start = match (fresh, resume) {
        (true, true) => bail!("--fresh and --resume exclude each other"),
        (true, false) => Start::Fresh,
        (false, true) => Start::Resume,
        (false, false) => Start::New,
    };
    Ok(Options {
        config,
        db_dir,
        out,
        start,
        expect,
        fail_on_growth,
    })
}
