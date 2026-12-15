//! Exposes the golemdb commit this binary is built against as `GOLEMDB_REV`,
//! read from Cargo.lock, and fails the build if the golemdb packages resolve
//! to different commits (their `rev`s in Cargo.toml must be changed together).

use std::collections::BTreeSet;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.lock");
    let lock = std::fs::read_to_string("Cargo.lock").unwrap_or_default();
    let mut commits = BTreeSet::new();
    for package in lock.split("[[package]]") {
        let golemdb = package
            .lines()
            .any(|line| line.starts_with("name = \"golemdb-"));
        let source = package
            .lines()
            .find_map(|line| line.strip_prefix("source = \"git+"));
        if let (true, Some(source)) = (golemdb, source)
            && let Some((_, commit)) = source.trim_end_matches('"').rsplit_once('#')
        {
            commits.insert(commit.to_owned());
        }
    }
    let rev = match commits.len() {
        0 => "unknown".to_owned(),
        1 => commits.pop_first().unwrap_or_default(),
        _ => panic!("golemdb packages resolve to different commits {commits:?}: give them one rev"),
    };
    println!("cargo:rustc-env=GOLEMDB_REV={rev}");
}
