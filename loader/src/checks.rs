//! Self-checks between blocks: the database must hold exactly what the loader
//! tracks, and history must be readable exactly inside the pruning window.

use std::ops::Bound;
use std::time::Instant;

use anyhow::Result;
use golemdb_api::{
    Api, ApiError, Budget, CommitId, CountOp, Database, Filter, ReadTarget, RecordOp,
};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use crate::block::Loader;
use crate::config::EXPIRES_AT;
use crate::filters::{entities, expires_between};
use crate::keys::{STATE_KEY, splitmix};
use crate::state::State;

pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    pub ms: f64,
}

/// Historical reads at `head − window` must work and at `head − window − 1`
/// be refused, from commit `strict_from` on: after a restart that widened the
/// window, what the old window pruned stays gone until the head has moved on
/// by the widening.
pub struct History {
    pub window: u64,
    pub strict_from: u64,
}

/// Runs every check; failures are results, errors are API failures.
pub fn run(loader: &Loader, history: Option<&History>, samples: u64) -> Result<Vec<Check>> {
    let db = loader.db;
    let head = loader.state.block;
    let cursor = loader.state.purge_cursor;
    let live = &loader.live;
    let mut checks = Vec::new();
    checks.push(timed("entity_count", || {
        let found = count(db, entities())?;
        Ok(equal(found, live.count(), "entities with $expiresAt"))
    })?);
    checks.push(timed("is_live_term", || {
        // `#is_live` lists every record; only the state record lacks $expiresAt.
        let found = count(db, Filter::Not(Box::new(entities())))?;
        Ok(equal(found, 1, "live records without $expiresAt"))
    })?);
    checks.push(timed("none_before_cursor", || {
        let found = count(
            db,
            expires_between(Bound::Unbounded, Bound::Excluded(cursor)),
        )?;
        Ok(equal(
            found,
            0,
            &format!("entities with $expiresAt < cursor {cursor}"),
        ))
    })?);
    checks.push(timed("backlog", || {
        let range = expires_between(Bound::Included(cursor), Bound::Included(head));
        let found = count(db, range)?;
        let tracked = live.expiries().up_to(head);
        Ok(equal(found, tracked, "expired entities not yet purged"))
    })?);
    checks.push(timed("state_record", || {
        let get = RecordOp::get(STATE_KEY, Budget::Unlimited);
        let stored = State::from_record(&db.get(ReadTarget::Head, get).into_result()?)?;
        let ok = stored == loader.state;
        Ok((
            ok,
            if ok {
                String::new()
            } else {
                format!("stored {stored:?}")
            },
        ))
    })?);
    checks.push(timed("sampled_entities", || sampled(loader, samples))?);
    if let Some(history) = history.filter(|h| head > h.window + 1 && head >= h.strict_from) {
        let inside = head - history.window;
        checks.push(timed("history_inside_window", || {
            let get = RecordOp::get(STATE_KEY, Budget::Unlimited).only(["block"]);
            let target = ReadTarget::Commit(CommitId::new(inside));
            Ok(match db.get(target, get).into_result() {
                Ok(record) => {
                    let block = record
                        .cells
                        .get(b"block".as_slice())
                        .and_then(|v| v.as_u64());
                    let ok = block == Some(inside);
                    (ok, format!("state at commit {inside}: block {block:?}"))
                }
                Err(e) => (false, format!("reading commit {inside}: {e}")),
            })
        })?);
        checks.push(timed("history_outside_window", || {
            let get = RecordOp::get(STATE_KEY, Budget::Unlimited).only(["block"]);
            let target = ReadTarget::Commit(CommitId::new(inside - 1));
            Ok(match db.get(target, get).into_result() {
                Err(ApiError::CommitOutsideHistory { earliest, .. }) => (
                    earliest.get() == inside,
                    format!("commit {} refused, earliest {earliest}", inside - 1),
                ),
                Err(e) => (
                    false,
                    format!("commit {}: unexpected error {e}", inside - 1),
                ),
                Ok(_) => (false, format!("commit {} is still readable", inside - 1)),
            })
        })?);
    }
    Ok(checks)
}

/// Random live entities read back: `$expiresAt` and the `unique` cells must
/// hold what the loader tracks and derives from the entity number.
fn sampled(loader: &Loader, samples: u64) -> Result<(bool, String)> {
    let head = loader.state.block;
    let mut rng = ChaCha8Rng::seed_from_u64(splitmix(loader.state.seed ^ splitmix(!head)));
    let mut read = 0;
    for _ in 0..samples {
        let Some(n) = loader.live.sample(&mut rng, 0) else {
            continue;
        };
        let key = loader.keys.key(n);
        let mut names = vec![EXPIRES_AT.to_owned()];
        let unique: Vec<_> = loader.shape.unique_values(n).collect();
        names.extend(unique.iter().map(|(name, _)| (*name).to_owned()));
        let get = RecordOp::get(key, Budget::Unlimited).only(&names);
        let record = match loader.db.get(ReadTarget::Head, get).into_result() {
            Ok(record) => record,
            Err(e) => return Ok((false, format!("entity {n}: {e}"))),
        };
        let expiry = record
            .cells
            .get(EXPIRES_AT.as_bytes())
            .and_then(|v| v.as_u64());
        if expiry != loader.live.expiry(n) {
            let tracked = loader.live.expiry(n);
            return Ok((
                false,
                format!("entity {n}: $expiresAt {expiry:?}, tracked {tracked:?}"),
            ));
        }
        for (name, value) in unique {
            // Stored values carry the attribute's indexable bit; compare type and payload.
            let stored = record.cells.get(name.as_bytes());
            if !stored
                .is_some_and(|s| s.cell_type() == value.cell_type() && s.value() == value.value())
            {
                return Ok((
                    false,
                    format!("entity {n}: `{name}` holds {stored:?}, expected {value:?}"),
                ));
            }
        }
        read += 1;
    }
    Ok((true, format!("{read} entities read")))
}

fn timed(name: &'static str, f: impl FnOnce() -> Result<(bool, String)>) -> Result<Check> {
    let start = Instant::now();
    let (ok, detail) = f()?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(Check {
        name,
        ok,
        detail,
        ms,
    })
}

fn count(db: &Database, filter: Filter) -> Result<u64> {
    Ok(db
        .count(None, CountOp::filter(filter, Budget::Unlimited))
        .into_result()?)
}

fn equal(found: u64, expected: u64, what: &str) -> (bool, String) {
    (
        found == expected,
        format!("{what}: {found}, expected {expected}"),
    )
}
