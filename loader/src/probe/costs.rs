//! Probes of work per operation: queries timed at a checkpoint, at the data
//! size the probe has built. Run one at two sizes (`n=`) and compare.

use std::ops::Bound;
use std::time::Instant;

use anyhow::{Result, ensure};
use golemdb_api::{
    Api, Bounds, BranchId, Budget, CellValue, CountOp, Database, EqValue, Filter, QueryOp,
    ReadTarget, RecordOp, SortKey, marker,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::patterns::{Fifo, create};
use super::{Params, Pattern, Probe};
use crate::filters::{NO_CELLS, name};
use crate::metrics::quantile;

pub const PROBES: &[Probe] = &[Probe {
    name: "query",
    about: "n entities, then queries timed at every checkpoint after the fill: huge terms, an empty \
            intersection, deep offset, sort, Exists/Range over a unique attribute, Not",
    params: "n=10000 fill=5000 runs=5",
    commits: 40,
    make: |p| Ok(Box::new(Queries::new(p)?)),
}];

/// Entity i: `all = 1`; `a = 1` (even i) or `b = 1` (odd i); `uniq = i`;
/// `r` a random u64.
struct Queries {
    n: u64,
    fill: u64,
    runs: u64,
    entities: Fifo,
    rng: ChaCha8Rng,
}

impl Queries {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            n: p.u64("n", 10_000)?,
            fill: p.u64("fill", 5000)?.max(1),
            runs: p.u64("runs", 5)?.max(1),
            entities: Fifo::new(12),
            rng: ChaCha8Rng::seed_from_u64(37),
        })
    }
}

fn eq(field: &str, value: u64) -> Filter {
    Filter::Eq {
        field: name(field),
        value: EqValue::of(marker::U64, value),
    }
}

fn whole_range(field: &str) -> Filter {
    Filter::Range {
        field: name(field),
        bounds: Bounds::new(marker::U64, Bound::Unbounded, Bound::Unbounded),
    }
}

enum Query {
    Count(Filter),
    Page(QueryOp),
    Get(u64),
}

impl Pattern for Queries {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        let creates = self.fill.min(self.n - self.entities.len());
        for _ in 0..creates {
            let (i, key) = self.entities.push();
            let op = RecordOp::create(key, Budget::Unlimited)
                .attribute("all", CellValue::from_u64(1))
                .attribute(if i % 2 == 0 { "a" } else { "b" }, CellValue::from_u64(1))
                .attribute("uniq", CellValue::from_u64(i))
                .attribute("r", CellValue::from_u64(self.rng.random()));
            create(db, branch, op)?;
        }
        Ok(creates)
    }

    fn measure(&mut self, db: &Database, _: u64) -> Result<Vec<(String, f64)>> {
        if self.entities.len() < self.n {
            return Ok(Vec::new());
        }
        let n = self.n;
        let page = |filter: Filter| QueryOp::from_filter(filter, Budget::Unlimited).only(NO_CELLS);
        let queries = [
            ("count_all", Query::Count(eq("all", 1))),
            (
                "page_all_total",
                Query::Page(page(eq("all", 1)).limit(10).with_total()),
            ),
            (
                "and_empty",
                Query::Page(
                    page(Filter::And(vec![eq("a", 1), eq("b", 1)]))
                        .limit(10)
                        .with_total(),
                ),
            ),
            (
                "offset_deep",
                Query::Page(page(eq("all", 1)).offset(n.saturating_sub(10)).limit(10)),
            ),
            (
                "sort_all",
                Query::Page(
                    page(eq("all", 1))
                        .sort([SortKey::asc("r", marker::U64)])
                        .limit(10),
                ),
            ),
            (
                "exists_uniq",
                Query::Count(Filter::Exists {
                    field: name("uniq"),
                    ty: None,
                }),
            ),
            ("range_uniq", Query::Count(whole_range("uniq"))),
            (
                "and_one_then_range",
                Query::Count(Filter::And(vec![eq("uniq", 7), whole_range("r")])),
            ),
            ("not_a", Query::Count(Filter::Not(Box::new(eq("a", 1))))),
            ("eq_uniq", Query::Count(eq("uniq", 7))),
            ("get_one", Query::Get(7)),
        ];
        let mut out = Vec::new();
        for (label, query) in &queries {
            let mut times = Vec::new();
            let mut result = 0;
            for _ in 0..self.runs {
                let start = Instant::now();
                result = match query {
                    Query::Count(filter) => db
                        .count(None, CountOp::filter(filter.clone(), Budget::Unlimited))
                        .into_result()?,
                    Query::Page(op) => {
                        let page = db.query(None, op.clone()).into_result()?;
                        page.total_matched.unwrap_or(page.records.len() as u64)
                    }
                    Query::Get(i) => {
                        let get = RecordOp::get(self.entities.key(*i), Budget::Unlimited);
                        let record = db.get(ReadTarget::Head, get).into_result()?;
                        record.cells.len() as u64
                    }
                };
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            ensure!(
                *label != "and_empty" || result == 0,
                "and_empty matched {result}"
            );
            out.push((format!("{label}.ms"), quantile(&times, 0.5)));
            out.push((format!("{label}.result"), result as f64));
        }
        Ok(out)
    }
}
