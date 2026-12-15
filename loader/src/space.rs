//! Where the file's pages go: MDBX's own per-table statistics, its free list
//! and its allocated pages.
//!
//! golemdb's storage must not be opened twice in one process, so the loader
//! re-runs itself (`--table-stats <dir>`) as a separate read-only MDBX reader,
//! as golemdb's load benchmark does (`crates/bench/load/src/tables.rs`). It
//! runs between blocks, outside every timer.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use libmdbx::{DatabaseOptions, Mode, NoWriteMap};

pub const TABLES_HEADER: &str = "commit,table,entries,depth,pages,mib";

/// One table, or (with no entries or depth) a kind of space outside tables.
pub struct Row {
    pub name: String,
    pub entries: Option<u64>,
    pub depth: Option<u64>,
    pub pages: u64,
}

pub struct Space {
    pub page_size: u64,
    pub rows: Vec<Row>,
}

impl Space {
    fn pages(&self, name: &str) -> u64 {
        (self.rows.iter())
            .find(|r| r.entries.is_none() && r.name == name)
            .map_or(0, |r| r.pages)
    }

    /// Pages up to MDBX's last used page number.
    pub fn allocated_pages(&self) -> u64 {
        self.pages("allocated")
    }

    /// Pages in MDBX's free list (GC): released by earlier commits, reusable.
    pub fn free_pages(&self) -> u64 {
        self.pages("free")
    }

    /// `tables.csv` lines for this reading.
    pub fn csv(&self, commit: u64) -> impl Iterator<Item = String> + '_ {
        let mib = |pages: u64| (pages * self.page_size) as f64 / (1 << 20) as f64;
        self.rows.iter().map(move |r| {
            let opt = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_default();
            format!(
                "{commit},{},{},{},{},{:.3}",
                r.name,
                opt(r.entries),
                opt(r.depth),
                r.pages,
                mib(r.pages)
            )
        })
    }
}

/// Child process: the page size, one line per table, then the space outside them.
pub fn print(dir: &Path) -> Result<()> {
    let db = libmdbx::Database::<NoWriteMap>::open_with_options(
        dir,
        DatabaseOptions {
            mode: Mode::ReadOnly,
            max_tables: Some(128),
            ..Default::default()
        },
    )?;
    let page = db.stat()?.page_size() as u64;
    println!("page_size,{page}");
    let txn = db.begin_ro_txn()?;
    // The unnamed main table lists the named ones.
    let mut names = Vec::new();
    let main = txn.open_table(None)?;
    for item in txn.cursor(&main)?.iter::<Vec<u8>, ()>() {
        names.push(String::from_utf8(item?.0)?);
    }
    let mut in_tables = 0;
    for name in &names {
        let stat = txn.table_stat(&txn.open_table(Some(name))?)?;
        let pages = (stat.leaf_pages() + stat.branch_pages() + stat.overflow_pages()) as u64;
        in_tables += pages;
        println!("table,{name},{},{},{pages}", stat.entries(), stat.depth());
    }
    let allocated = db.info()?.last_pgno() as u64 + 1;
    let free = db.freelist()? as u64;
    let file = std::fs::metadata(dir.join("mdbx.dat"))?.len() / page;
    // free: pages released by earlier commits, waiting to be reused.
    // other: MDBX's meta pages, table catalog and free list.
    // unused: file space grown ahead of need, never written yet.
    for (name, pages) in [
        ("allocated", allocated),
        ("free", free),
        ("other", allocated.saturating_sub(in_tables + free)),
        ("unused", file.saturating_sub(allocated)),
        ("file", file),
    ] {
        println!("space,{name},{pages}");
    }
    Ok(())
}

/// Runs `print` in a child process and parses its lines.
pub fn read(dir: &Path) -> Result<Space> {
    let out = Command::new(std::env::current_exe()?)
        .arg("--table-stats")
        .arg(dir)
        .output()
        .context("starting the table-stats child")?;
    if !out.status.success() {
        bail!(
            "table stats: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse(&String::from_utf8(out.stdout)?)
}

fn parse(text: &str) -> Result<Space> {
    let mut page_size = None;
    let mut rows = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(',').collect();
        let number = |i: usize| -> Result<u64> {
            let part = parts
                .get(i)
                .with_context(|| format!("short line `{line}`"))?;
            part.parse().with_context(|| format!("line `{line}`"))
        };
        match parts[0] {
            "page_size" => page_size = Some(number(1)?),
            "table" => rows.push(Row {
                name: parts[1].to_owned(),
                entries: Some(number(2)?),
                depth: Some(number(3)?),
                pages: number(4)?,
            }),
            "space" => rows.push(Row {
                name: parts[1].to_owned(),
                entries: None,
                depth: None,
                pages: number(2)?,
            }),
            _ => bail!("table stats: unexpected line `{line}`"),
        }
    }
    let page_size = page_size.context("table stats: no page size")?;
    Ok(Space { page_size, rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_output_parses() {
        let space = parse(
            "page_size,4096\ntable,Cells,10,2,7\nspace,allocated,100\nspace,free,30\n\
             space,other,63\nspace,unused,28\nspace,file,128\n",
        )
        .unwrap();
        assert_eq!(space.allocated_pages(), 100);
        assert_eq!(space.free_pages(), 30);
        let lines: Vec<String> = space.csv(5).collect();
        assert_eq!(lines[0], "5,Cells,10,2,7,0.027");
        assert_eq!(lines[2], "5,free,,,30,0.117");
        assert!(parse("table,x,1\n").is_err());
    }
}
