//! The files a run reads and writes besides the database's contents: the
//! database directory itself and the CSV outputs.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::run::Start;
use crate::{metrics, queries, space};

const DB_FILES: [&str; 2] = ["mdbx.dat", "mdbx.lck"];

/// `New` refuses an existing database, `Fresh` deletes it (and only its MDBX
/// files), `Resume` requires it.
pub fn prepare_db_dir(dir: &Path, start: Start) -> Result<()> {
    let exists = dir.join(DB_FILES[0]).exists();
    match start {
        Start::Resume if !exists => bail!("--resume: no database in {}", dir.display()),
        Start::Resume => return Ok(()),
        Start::New if exists => bail!(
            "{} holds a database: pass --resume to continue it or --fresh to delete it",
            dir.display()
        ),
        Start::New | Start::Fresh => {}
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>(),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return std::fs::create_dir_all(dir)
                .with_context(|| format!("creating {}", dir.display()));
        }
        Err(e) => Err(e),
    }
    .with_context(|| format!("reading {}", dir.display()))?;
    for entry in &entries {
        let name = entry.file_name();
        if !DB_FILES.iter().any(|f| name == *f) || !entry.file_type()?.is_file() {
            bail!(
                "--db-dir {} holds {name:?}, which is not an MDBX file; refusing to delete it",
                dir.display()
            );
        }
    }
    for entry in &entries {
        let path = entry.path();
        std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
    }
    Ok(())
}

/// The CSV files: appended to on resume, started over otherwise.
pub struct Outputs {
    pub windows: BufWriter<File>,
    pub tables: BufWriter<File>,
    pub queries: BufWriter<File>,
    pub checks: BufWriter<File>,
}

impl Outputs {
    pub fn open(out: &Path, append: bool) -> Result<Self> {
        let open = |name: &str, header: &str| -> Result<BufWriter<File>> {
            let path = out.join(name);
            let file = OpenOptions::new()
                .create(true)
                .append(append)
                .write(true)
                .truncate(!append)
                .open(&path)
                .with_context(|| path.display().to_string())?;
            let empty = file.metadata()?.len() == 0;
            let mut file = BufWriter::new(file);
            if empty {
                writeln!(file, "{header}")?;
                file.flush()?;
            }
            Ok(file)
        };
        Ok(Self {
            windows: open("windows.csv", metrics::HEADER)?,
            tables: open("tables.csv", space::TABLES_HEADER)?,
            queries: open("queries.csv", queries::HEADER)?,
            checks: open("checks.csv", "commit,check,ok,detail,ms")?,
        })
    }
}
