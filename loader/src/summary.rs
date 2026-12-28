//! `summary.json`: the run's configuration, totals, latest window and growth
//! verdict, rewritten atomically (write, then rename) at every window and at
//! exit, so a killed run leaves a complete file.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::growth::Growth;
use crate::metrics::Row;
use crate::state::State;

pub const FILE: &str = "summary.json";

/// Bumped when the file changes shape.
const SCHEMA: u32 = 1;

#[derive(Serialize)]
pub struct Summary<'a> {
    /// `running`, `stopped` or `failed`.
    pub status: &'a str,
    pub stop_reason: Option<&'a str>,
    pub error: Option<String>,
    pub golemdb_rev: &'static str,
    pub loader_version: &'static str,
    /// When the database was first started, as far as earlier summaries tell.
    pub first_started_unix_ms: u64,
    /// When this process started.
    pub started_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub db_dir: &'a Path,
    pub config: &'a Config,
    pub head: u64,
    pub state_root: String,
    pub state: &'a State,
    pub backlog_entities: u64,
    pub checks_run: u64,
    /// The latest closed window: rates, timings and storage.
    pub latest_window: Option<&'a Row>,
    pub growth: &'a Growth,
    pub trend_bytes_per_mcommit: Option<f64>,
}

impl Summary<'_> {
    pub fn write(&self, out: &Path) -> Result<()> {
        let mut json = serde_json::to_string_pretty(&SummaryFile {
            schema: SCHEMA,
            body: self,
        })?;
        json.push('\n');
        let tmp = out.join(format!("{FILE}.tmp"));
        std::fs::write(&tmp, json).with_context(|| tmp.display().to_string())?;
        std::fs::rename(&tmp, out.join(FILE)).context("replacing summary.json")
    }
}

#[derive(Serialize)]
struct SummaryFile<'a, 'b> {
    schema: u32,
    #[serde(flatten)]
    body: &'b Summary<'a>,
}

/// What a resumed run takes from the previous summary.
#[derive(Deserialize)]
pub struct Previous {
    pub first_started_unix_ms: u64,
    pub head: u64,
    pub config: serde_json::Value,
    pub growth: Growth,
}

impl Previous {
    /// The pruning window the previous run used; 0 for none.
    pub fn pruning_window(&self) -> u64 {
        let window = &self.config["database"]["pruning_window"];
        window.as_u64().unwrap_or(0)
    }

    /// `None` when there is no readable summary.
    pub fn read(out: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(out.join(FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
