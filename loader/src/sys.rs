//! Readings of this process and its filesystem.

use std::path::Path;

use anyhow::{Context, Result};

/// Bytes this process caused to be written to storage (`/proc/self/io`).
pub fn write_bytes() -> Result<u64> {
    let io = std::fs::read_to_string("/proc/self/io").context("/proc/self/io")?;
    (io.lines())
        .find_map(|line| line.strip_prefix("write_bytes:"))
        .context("/proc/self/io has no write_bytes")?
        .trim()
        .parse()
        .context("/proc/self/io write_bytes")
}

/// Resident memory in bytes: all of it (`VmRSS`, which includes the pages of
/// the MDBX file mapped into the process) and the anonymous part (`RssAnon`:
/// heap and stacks, the loader's own memory).
pub fn rss_bytes() -> Result<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").context("/proc/self/status")?;
    let kib = |name: &str| -> Result<u64> {
        let line = (status.lines().find_map(|l| l.strip_prefix(name)))
            .with_context(|| format!("/proc/self/status has no {name}"))?;
        let kib: u64 = line.trim().trim_end_matches("kB").trim().parse()?;
        Ok(kib * 1024)
    };
    Ok((kib("VmRSS:")?, kib("RssAnon:")?))
}

/// Bytes available to this user on the filesystem holding `dir`.
pub fn free_disk_bytes(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir).with_context(|| format!("statvfs {}", dir.display()))?;
    Ok(stat.f_bavail * stat.f_frsize)
}

/// Size of the MDBX data file.
pub fn file_bytes(dir: &Path) -> Result<u64> {
    let path = dir.join("mdbx.dat");
    Ok(std::fs::metadata(&path)
        .with_context(|| path.display().to_string())?
        .len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_work_on_linux() {
        let (rss, anon) = rss_bytes().unwrap();
        assert!(rss >= anon && anon > 0);
        write_bytes().unwrap();
        assert!(free_disk_bytes(Path::new(".")).unwrap() > 0);
    }
}
