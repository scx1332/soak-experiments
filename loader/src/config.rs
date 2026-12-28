//! The TOML configuration: one file, unknown keys rejected, defaults filled in
//! and cross-checked by `Config::load`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use golemdb_api::{CellLimits, HashAlgorithm, MdbxOptions};
use serde::{Deserialize, Serialize};

/// The attribute that holds an entity's expiry block. The loader sets it; the
/// shape must not name it.
pub const EXPIRES_AT: &str = "$expiresAt";

/// The loader keeps 8 bytes per value of a `zipf` cell.
const MAX_ZIPF: u64 = 10_000_000;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub seed: u64,
    pub database: DatabaseConfig,
    pub population: Population,
    #[serde(default)]
    pub operations: Operations,
    #[serde(default)]
    pub pacing: Pacing,
    #[serde(default)]
    pub stop: Stop,
    #[serde(default)]
    pub metrics: Metrics,
    #[serde(default)]
    pub trace: TraceConfig,
    #[serde(default)]
    pub growth: GrowthConfig,
    #[serde(default = "default_shape")]
    pub shape: ShapeConfig,
    #[serde(default)]
    pub queries: Vec<QueryConfig>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    pub hash: HashAlgorithm,
    pub limits: CellLimits,
    /// Address space MDBX reserves; not disk.
    #[serde(default = "default_map_size_gib")]
    pub max_map_size_gib: u64,
    /// How much the file grows at a time; MDBX's default when absent.
    #[serde(default)]
    pub growth_step_mib: Option<u64>,
    /// Page size in bytes; used only when the database is created.
    #[serde(default)]
    pub page_size: Option<usize>,
    /// Commits kept readable behind the head; no pruning when absent.
    #[serde(default)]
    pub pruning_window: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Population {
    /// Entities kept in the database: the main knob.
    pub target_entities: u64,
    /// Mean entity lifetime in blocks.
    pub lifetime_blocks: u64,
    /// Lifetimes are uniform in `lifetime_blocks × (1 ± lifetime_spread)`.
    #[serde(default = "default_spread")]
    pub lifetime_spread: f64,
    /// Creates per block during the initial fill.
    pub fill_rate: u64,
    /// Creates per block after the fill; `fill_rate` when absent.
    #[serde(default)]
    pub max_creates_per_block: Option<u64>,
}

/// Per-block steady-state operations. Fractional means are rounded per block
/// at random, so 0.5 is one operation every second block on average.
#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Operations {
    pub updates_per_block: f64,
    pub extends_per_block: f64,
    /// Blocks an extend adds to `$expiresAt`; half the mean lifetime when absent.
    pub extend_by_blocks: Option<u64>,
    pub deletes_per_block: f64,
    /// Most entities the purge deletes in one block (the purge budget).
    pub purge_limit: u64,
    /// Limit of one purge query; golemdb caps it (100 at ff5bf17).
    pub purge_page_size: u64,
    /// Read further pages of an expiry block with `offset` in the same block,
    /// instead of reading each expiry block once per block as the host does.
    pub purge_offset_paging: bool,
}

impl Default for Operations {
    fn default() -> Self {
        Self {
            updates_per_block: 0.0,
            extends_per_block: 0.0,
            extend_by_blocks: None,
            deletes_per_block: 0.0,
            purge_limit: 1000,
            purge_page_size: 100,
            purge_offset_paging: false,
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pacing {
    /// 0 runs as fast as possible.
    pub blocks_per_second: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Stop {
    /// Stop once the head reaches this commit (an absolute block number).
    pub max_commits: Option<u64>,
    /// Stop after this long in this process, e.g. "90s", "30m", "12h", "2d", "1h30m".
    pub max_duration: Option<String>,
    /// Stop when the database's filesystem has less free space than this.
    pub min_free_disk_gib: f64,
}

impl Default for Stop {
    fn default() -> Self {
        Self {
            max_commits: None,
            max_duration: None,
            min_free_disk_gib: 10.0,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Metrics {
    /// A `windows.csv` row whenever the head is a multiple of this.
    pub window_commits: u64,
    /// `tables.csv` rows every N commits; a multiple of `window_commits`.
    pub tables_every: u64,
    /// Self-checks every N commits.
    pub checks_every: u64,
    /// Live entities read back and compared by each self-check.
    pub check_samples: u64,
    /// The queries every N commits.
    pub queries_every: u64,
    /// Runs of each query (fewer if one query takes over 10 s).
    pub query_runs: u64,
    /// A console line this often.
    pub progress_secs: u64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            window_commits: 500,
            tables_every: 5000,
            checks_every: 1000,
            check_samples: 16,
            queries_every: 5000,
            query_runs: 20,
            progress_secs: 30,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TraceConfig {
    /// A `trace.csv` line every N blocks.
    pub every: u64,
    /// Read the whole database back and record its digest every N blocks;
    /// 0 for never.
    pub content_every: u64,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            every: 1,
            content_every: 5000,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GrowthConfig {
    /// Commits after the fill before windows count as steady;
    /// 2 × max(mean lifetime, pruning window) when absent.
    pub warmup_commits: Option<u64>,
    /// Steady windows whose median is the baseline.
    pub baseline_windows: usize,
    /// Growth over the baseline that turns the verdict to `growing`.
    pub max_growth_percent: f64,
}

impl Default for GrowthConfig {
    fn default() -> Self {
        Self {
            warmup_commits: None,
            baseline_windows: 5,
            max_growth_percent: 5.0,
        }
    }
}

/// The cells of every entity besides `$expiresAt`. An update rewrites every
/// cell except `unique` ones.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShapeConfig {
    #[serde(default)]
    pub attributes: Vec<CellConfig>,
    #[serde(default)]
    pub fields: Vec<CellConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CellConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ValueType,
    /// Distinct values; ignored by `unique`.
    #[serde(default = "default_cardinality")]
    pub cardinality: u64,
    #[serde(default)]
    pub distribution: Distribution,
    /// Bytes of a `str` or `bytes` value.
    #[serde(default = "default_len")]
    pub len: Len,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    U64,
    Str,
    /// Fields only.
    Bytes,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Distribution {
    #[default]
    Uniform,
    /// Zipf with exponent 1: a few hot values hold most entities.
    Zipf,
    /// Derived from the entity number: never repeats.
    Unique,
}

/// A fixed length, or weighted ranges drawn uniformly.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Len {
    Fixed(usize),
    Ranges(Vec<LenRange>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LenRange {
    pub min: usize,
    pub max: usize,
    pub weight: u32,
}

impl Len {
    fn max(&self) -> usize {
        match self {
            Len::Fixed(len) => *len,
            Len::Ranges(ranges) => ranges.iter().map(|r| r.max).max().unwrap_or(0),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryConfig {
    pub name: String,
    pub filter: FilterConfig,
    /// Count the matches instead of reading a page.
    #[serde(default)]
    pub count: bool,
    #[serde(default)]
    pub limit: Option<u64>,
}

/// Values are ranks (see `Shape::value_at`) or `"random"`, so a filter means
/// the same at any database size.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FilterConfig {
    Eq(BTreeMap<String, Rank>),
    /// `$expiresAt` in `head + 1 ..= head + N`.
    ExpiresWithin(u64),
    And(Vec<FilterConfig>),
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Rank {
    Fixed(u64),
    Random(Random),
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Random {
    Random,
}

/// The Arkiv-like shape of golemdb's `crates/bench/load/scenarios/arkiv.toml`,
/// less `$expiresAt`, which the loader sets.
pub const DEFAULT_SHAPE: &str = r#"
attributes = [
    { name = "project", type = "str", cardinality = 50, distribution = "zipf", len = 16 },
    { name = "entityType", type = "str", cardinality = 10, len = 12 },
    { name = "id", type = "str", distribution = "unique", len = 36 },
    { name = "created", type = "u64", distribution = "unique" },
    { name = "status", type = "str", cardinality = 4, len = 8 },
    { name = "ref", type = "str", cardinality = 10000, distribution = "zipf", len = 64 },
    { name = "$owner", type = "str", cardinality = 10000, distribution = "zipf", len = 40 },
]
fields = [{ name = "payload", type = "bytes", len = [
    { min = 1024, max = 4096, weight = 90 },
    { min = 4096, max = 102400, weight = 10 },
] }]
"#;

fn default_shape() -> ShapeConfig {
    toml::from_str(DEFAULT_SHAPE).expect("the built-in shape parses")
}
fn default_map_size_gib() -> u64 {
    1024
}
fn default_spread() -> f64 {
    0.5
}
fn default_cardinality() -> u64 {
    1000
}
fn default_len() -> Len {
    Len::Fixed(32)
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let p = &self.population;
        ensure!(
            p.target_entities >= 1,
            "`target_entities` must be at least 1"
        );
        ensure!(
            p.lifetime_blocks >= 1,
            "`lifetime_blocks` must be at least 1"
        );
        ensure!(
            (0.0..1.0).contains(&p.lifetime_spread),
            "`lifetime_spread` must be in [0, 1)"
        );
        ensure!(p.fill_rate >= 1, "`fill_rate` must be at least 1");
        ensure!(
            self.max_creates_per_block() >= 1,
            "`max_creates_per_block` must be at least 1"
        );
        let o = &self.operations;
        for (name, value) in [
            ("updates_per_block", o.updates_per_block),
            ("extends_per_block", o.extends_per_block),
            ("deletes_per_block", o.deletes_per_block),
        ] {
            ensure!(
                value.is_finite() && value >= 0.0,
                "`{name}` must be a non-negative number"
            );
        }
        ensure!(
            self.extend_by() >= 1,
            "`extend_by_blocks` must be at least 1"
        );
        ensure!(o.purge_limit >= 1, "`purge_limit` must be at least 1");
        ensure!(
            o.purge_page_size >= 1,
            "`purge_page_size` must be at least 1"
        );
        ensure!(
            self.pacing.blocks_per_second.is_finite() && self.pacing.blocks_per_second >= 0.0,
            "`blocks_per_second` must be a non-negative number"
        );
        if let Some(text) = &self.stop.max_duration {
            parse_duration(text).context("`max_duration`")?;
        }
        ensure!(
            self.stop.min_free_disk_gib.is_finite() && self.stop.min_free_disk_gib >= 0.0,
            "`min_free_disk_gib` must be a non-negative number"
        );
        let m = &self.metrics;
        for (name, value) in [
            ("window_commits", m.window_commits),
            ("tables_every", m.tables_every),
            ("checks_every", m.checks_every),
            ("queries_every", m.queries_every),
            ("query_runs", m.query_runs),
            ("progress_secs", m.progress_secs),
            ("every", self.trace.every),
        ] {
            ensure!(value >= 1, "`{name}` must be at least 1");
        }
        ensure!(
            m.tables_every.is_multiple_of(m.window_commits),
            "`tables_every` must be a multiple of `window_commits`"
        );
        let g = &self.growth;
        ensure!(
            g.baseline_windows >= 1,
            "`baseline_windows` must be at least 1"
        );
        ensure!(
            g.max_growth_percent.is_finite() && g.max_growth_percent >= 0.0,
            "`max_growth_percent` must be a non-negative number"
        );
        self.validate_shape()?;
        self.validate_queries()
    }

    fn validate_shape(&self) -> Result<()> {
        let limits = self.database.limits;
        let mut names: Vec<&str> = Vec::new();
        let cells = self.shape.attributes.iter().map(|c| (c, true));
        for (cell, attribute) in cells.chain(self.shape.fields.iter().map(|c| (c, false))) {
            let name = cell.name.as_str();
            ensure!(
                name != EXPIRES_AT,
                "the shape must not name `{EXPIRES_AT}`: the loader sets it"
            );
            ensure!(
                !names.contains(&name),
                "`{name}` appears twice in the shape"
            );
            names.push(name);
            ensure!(
                cell.cardinality >= 1,
                "`{name}`: `cardinality` must be at least 1"
            );
            ensure!(
                !(attribute && cell.ty == ValueType::Bytes),
                "`{name}`: `bytes` is for fields only"
            );
            ensure!(
                cell.distribution != Distribution::Zipf || cell.cardinality <= MAX_ZIPF,
                "`{name}`: a `zipf` cell has at most {MAX_ZIPF} values"
            );
            ensure!(
                !(cell.ty == ValueType::Bytes && cell.distribution == Distribution::Unique),
                "`{name}`: a `bytes` cell cannot be `unique`"
            );
            if let Len::Ranges(ranges) = &cell.len {
                ensure!(
                    ranges.iter().map(|r| r.weight).sum::<u32>() > 0
                        && ranges.iter().all(|r| r.min <= r.max),
                    "`{name}`: `len` ranges need min <= max and some weight"
                );
            }
            let max = match cell.ty {
                ValueType::U64 => continue,
                ValueType::Str => limits.max_str_len,
                ValueType::Bytes => limits.max_bytes_len,
            };
            ensure!(
                cell.len.max() <= max as usize,
                "`{name}`: values up to {} bytes exceed the database limit of {max}",
                cell.len.max()
            );
        }
        Ok(())
    }

    fn validate_queries(&self) -> Result<()> {
        let mut names: Vec<&str> = self.queries.iter().map(|q| q.name.as_str()).collect();
        names.sort_unstable();
        if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
            bail!("two queries are named `{}`", pair[0]);
        }
        Ok(())
    }

    /// Lifetimes are drawn uniformly from this inclusive range.
    pub fn lifetime_range(&self) -> (u64, u64) {
        let p = &self.population;
        let mean = p.lifetime_blocks as f64;
        let min = (mean * (1.0 - p.lifetime_spread)).round().max(1.0) as u64;
        let max = (mean * (1.0 + p.lifetime_spread)).round() as u64;
        (min, max.max(min))
    }

    pub fn max_creates_per_block(&self) -> u64 {
        let p = &self.population;
        p.max_creates_per_block.unwrap_or(p.fill_rate)
    }

    pub fn extend_by(&self) -> u64 {
        let default = (self.population.lifetime_blocks / 2).max(1);
        self.operations.extend_by_blocks.unwrap_or(default)
    }

    pub fn warmup_commits(&self) -> u64 {
        let window = self.database.pruning_window.unwrap_or(0);
        let default = 2 * self.population.lifetime_blocks.max(window);
        self.growth.warmup_commits.unwrap_or(default)
    }

    pub fn max_duration(&self) -> Option<Duration> {
        let text = self.stop.max_duration.as_deref()?;
        Some(parse_duration(text).expect("validated by Config::load"))
    }

    pub fn mdbx_options(&self) -> MdbxOptions {
        let defaults = MdbxOptions::default();
        let db = &self.database;
        MdbxOptions {
            max_map_size: (db.max_map_size_gib << 30) as usize,
            growth_step: db
                .growth_step_mib
                .map_or(defaults.growth_step, |mib| (mib << 20) as usize),
            page_size: db.page_size.unwrap_or(defaults.page_size),
            ..defaults
        }
    }

    /// Warnings about settings that cannot reach a steady state.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let p = &self.population;
        let o = &self.operations;
        let expiring = p.target_entities as f64 / p.lifetime_blocks as f64;
        if expiring > o.purge_limit as f64 {
            warnings.push(format!(
                "about {expiring:.0} entities expire per block, above `purge_limit` {}: \
                 the purge backlog will grow",
                o.purge_limit
            ));
        }
        // In the steady state an expiry block holds about as many entities as
        // expire per block.
        if !o.purge_offset_paging && expiring > o.purge_page_size as f64 {
            warnings.push(format!(
                "about {expiring:.0} entities share an expiry block, above `purge_page_size` \
                 {}: reading each expiry block once per block, the purge cannot keep up \
                 (see `purge_offset_paging`)",
                o.purge_page_size
            ));
        }
        let replaced = expiring + o.deletes_per_block;
        if replaced > self.max_creates_per_block() as f64 {
            warnings.push(format!(
                "about {replaced:.0} creates per block are needed to hold the target, above \
                 `max_creates_per_block` {}",
                self.max_creates_per_block()
            ));
        }
        warnings
    }
}

/// "90s", "30m", "12h", "2d", or a sequence of them such as "1h30m".
pub fn parse_duration(text: &str) -> Result<Duration> {
    let mut total = 0u64;
    let mut digits = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("`{text}`: unknown unit `{c}`; use s, m, h or d"),
        };
        ensure!(
            !digits.is_empty(),
            "`{text}`: a unit needs a number before it"
        );
        let n: u64 = digits.parse()?;
        total = n
            .checked_mul(unit)
            .and_then(|s| total.checked_add(s))
            .context("duration overflows")?;
        digits.clear();
    }
    ensure!(
        digits.is_empty() && !text.trim().is_empty(),
        "`{text}`: every number needs a unit (s, m, h or d)"
    );
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        seed = 1
        [database]
        hash = "keccak-256"
        limits = { max_cell_name_len = 32, max_str_len = 64, max_bytes_len = 102400 }
        [population]
        target_entities = 1000
        lifetime_blocks = 100
        fill_rate = 50
    "#;

    #[test]
    fn a_minimal_config_gets_the_documented_defaults() {
        let config = Config::parse(MINIMAL).unwrap();
        assert_eq!(config.lifetime_range(), (50, 150));
        assert_eq!(config.max_creates_per_block(), 50);
        assert_eq!(config.extend_by(), 50);
        assert_eq!(config.warmup_commits(), 200);
        assert_eq!(config.operations.purge_page_size, 100);
        assert_eq!(config.metrics.window_commits, 500);
        assert_eq!(config.shape.attributes.len(), 7);
        assert_eq!(config.shape.fields[0].name, "payload");
        assert!(config.queries.is_empty());
    }

    #[test]
    fn unknown_keys_are_errors() {
        for extra in [
            "typo = 1",
            "[pacing]\nblocks_per_secnd = 1",
            "[stop]\nmax_comits = 5",
        ] {
            let text = format!("{MINIMAL}\n{extra}");
            let error = format!("{:#}", Config::parse(&text).unwrap_err());
            assert!(error.contains("unknown field"), "{extra}: {error}");
        }
    }

    #[test]
    fn invalid_settings_are_rejected() {
        for (extra, needle) in [
            (
                "[shape]\nattributes = [{ name = \"$expiresAt\", type = \"u64\" }]",
                "must not name",
            ),
            (
                "[shape]\nattributes = [{ name = \"blob\", type = \"bytes\" }]",
                "fields only",
            ),
            (
                "[shape]\nattributes = [{ name = \"long\", type = \"str\", len = 65 }]",
                "exceed the database limit",
            ),
            (
                "[metrics]\nwindow_commits = 300\ntables_every = 1000",
                "multiple of",
            ),
            ("[stop]\nmax_duration = \"10x\"", "max_duration"),
            ("[operations]\npurge_limit = 0", "purge_limit"),
        ] {
            let text = format!("{MINIMAL}\n{extra}");
            let error = format!("{:#}", Config::parse(&text).unwrap_err());
            assert!(error.contains(needle), "{extra}: {error}");
        }
    }

    #[test]
    fn durations_parse_with_units() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("2d").unwrap(), Duration::from_secs(172_800));
        for bad in ["", "10", "m", "5w"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_example_config_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("soak-small.toml");
        let config = Config::load(&path).unwrap();
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
    }
}
