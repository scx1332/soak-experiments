//! The configured queries, run between blocks every `queries_every` commits.

use std::ops::Bound;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use golemdb_api::{Api, Budget, CountOp, Database, EqValue, Filter, QueryOp};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use crate::config::{FilterConfig, QueryConfig, Rank};
use crate::filters::{expires_between, name};
use crate::keys::splitmix;
use crate::live::Live;
use crate::shape::Shape;

pub const HEADER: &str = "commit,live,query,matches,returned,runs,first_ms,p50_ms,max_ms";

/// A query stops repeating after this long, even short of its runs.
const MAX_TIME_PER_QUERY: Duration = Duration::from_secs(10);

/// One query's result at one commit.
pub struct Row {
    pub name: String,
    pub matches: u64,
    pub returned: u64,
    pub runs: usize,
    pub first_ms: f64,
    pub p50_ms: f64,
    pub max_ms: f64,
}

impl Row {
    pub fn csv(&self, commit: u64, live: u64) -> String {
        format!(
            "{commit},{live},\"{}\",{},{},{},{:.3},{:.3},{:.3}",
            self.name.replace('"', "\"\""),
            self.matches,
            self.returned,
            self.runs,
            self.first_ms,
            self.p50_ms,
            self.max_ms
        )
    }
}

/// Where a query is evaluated: the head and the live entities (`None` when
/// a query is only validated).
pub struct At<'a> {
    pub head: u64,
    pub live: Option<&'a Live>,
}

enum Op {
    Query(QueryOp),
    Count(CountOp),
}

/// Builds every query once, so a bad filter fails before the first block.
pub fn validate(queries: &[QueryConfig], shape: &Shape) -> Result<()> {
    let at = At {
        head: 1,
        live: None,
    };
    let mut rng = ChaCha8Rng::seed_from_u64(0);
    for query in queries {
        build(query, shape, &at, &mut rng).with_context(|| format!("query `{}`", query.name))?;
    }
    Ok(())
}

/// Runs each query up to `runs` times; `random` ranks are drawn per run from
/// a stream seeded by (seed, commit, query).
pub fn run(
    db: &Database,
    queries: &[QueryConfig],
    shape: &Shape,
    at: &At,
    seed: u64,
    runs: u64,
) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for (i, query) in queries.iter().enumerate() {
        let mut rng =
            ChaCha8Rng::seed_from_u64(splitmix(seed ^ splitmix(at.head ^ splitmix(i as u64))));
        let (mut times, mut matches, mut returned) = (Vec::new(), Vec::new(), Vec::new());
        let start = Instant::now();
        while (times.len() as u64) < runs && start.elapsed() < MAX_TIME_PER_QUERY {
            // Built outside the timer: only the engine call is measured.
            let op = build(query, shape, at, &mut rng)?;
            let t = Instant::now();
            let (matched, got) = match op {
                Op::Query(op) => {
                    let page = db.query(None, op).into_result()?;
                    (page.total_matched.unwrap_or(0), page.records.len() as u64)
                }
                Op::Count(op) => (db.count(None, op).into_result()?, 0),
            };
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            matches.push(matched);
            returned.push(got);
        }
        let first_ms = times[0];
        let max_ms = times.iter().copied().fold(0.0, f64::max);
        let runs = times.len();
        times.sort_by(f64::total_cmp);
        rows.push(Row {
            name: query.name.clone(),
            matches: median(matches),
            returned: median(returned),
            runs,
            first_ms,
            p50_ms: times[times.len() / 2],
            max_ms,
        });
    }
    Ok(rows)
}

fn build(query: &QueryConfig, shape: &Shape, at: &At, rng: &mut ChaCha8Rng) -> Result<Op> {
    let filter = filter(&query.filter, shape, at, rng)?;
    if query.count {
        return Ok(Op::Count(CountOp::filter(filter, Budget::Unlimited)));
    }
    let mut op = QueryOp::from_filter(filter, Budget::Unlimited).with_total();
    if let Some(limit) = query.limit {
        op = op.limit(limit);
    }
    Ok(Op::Query(op))
}

fn filter(spec: &FilterConfig, shape: &Shape, at: &At, rng: &mut ChaCha8Rng) -> Result<Filter> {
    Ok(match spec {
        FilterConfig::Eq(leaf) => {
            let (attribute, rank) = match leaf.iter().next() {
                Some((attribute, rank)) if leaf.len() == 1 => (attribute, *rank),
                _ => bail!("`eq` names exactly one attribute"),
            };
            let rank = match rank {
                Rank::Fixed(n) => n,
                // A `unique` value is looked up for an entity that exists.
                Rank::Random(_) if shape.is_unique(attribute)? => {
                    let entity = at.live.and_then(|live| live.sample(rng, 0));
                    entity.map_or(1, |n| n + 1)
                }
                Rank::Random(_) => shape.random_rank(attribute, rng)?,
            };
            let value = shape.value_at(attribute, rank)?;
            Filter::Eq {
                field: name(attribute),
                value: EqValue::try_from(value).map_err(|e| anyhow!("`{attribute}`: {e:?}"))?,
            }
        }
        FilterConfig::ExpiresWithin(blocks) => expires_between(
            Bound::Excluded(at.head),
            Bound::Included(at.head.saturating_add(*blocks)),
        ),
        FilterConfig::And(children) => {
            if children.is_empty() {
                bail!("`and` needs a child");
            }
            Filter::And(
                (children.iter())
                    .map(|child| filter(child, shape, at, rng))
                    .collect::<Result<_>>()?,
            )
        }
    })
}

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values.get(values.len() / 2).copied().unwrap_or(0)
}
