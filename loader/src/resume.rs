//! Continuing a stopped run: read the state record from the head, then
//! rebuild what the loader knows of the entities from the `$expiresAt` index.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use golemdb_api::{Api, Budget, Database, QueryOp, ReadTarget, RecordOp};

use crate::filters::{NO_CELLS, expires_at};
use crate::keys::{Keys, STATE_KEY};
use crate::live::Live;
use crate::state::State;

const PROGRESS: Duration = Duration::from_secs(10);

/// The state record at the head, which must be the record of the head's block.
pub fn read_state(db: &Database) -> Result<State> {
    let head = db.head()?.get();
    let get = RecordOp::get(STATE_KEY, Budget::Unlimited);
    let record = (db.get(ReadTarget::Head, get).into_result())
        .context("reading the loader's state record: is this a golemdb-soak database?")?;
    let state = State::from_record(&record)?;
    ensure!(
        state.block == head,
        "the state record is of block {}, the head is {head}: something else committed",
        state.block
    );
    Ok(state)
}

/// Every live entity and its expiry, by reading each expiry block from the
/// purge cursor to the latest expiry ever set: one query per expiry block,
/// more for one holding over a page, all at the same head (nothing commits
/// meanwhile). `None` if `stop` was raised first.
pub fn rebuild(
    db: &Database,
    keys: &Keys,
    state: &State,
    page_size: u64,
    stop: &AtomicBool,
) -> Result<Option<Live>> {
    let mut live = Live::gone(state.base_n, state.next_n, state.purge_cursor)?;
    let started = Instant::now();
    let mut reported = Instant::now();
    for term in state.purge_cursor..=state.max_expiry {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut offset = 0;
        loop {
            let query = QueryOp::from_filter(expires_at(term), Budget::Unlimited)
                .only(NO_CELLS)
                .limit(page_size)
                .offset(offset)
                .with_total();
            let page = (db.query(None, query).into_result())
                .with_context(|| format!("reading $expiresAt = {term}"))?;
            for record in &page.records {
                let n = (keys.entity(&record.key)).with_context(|| {
                    format!(
                        "$expiresAt = {term} holds a key the loader never made: {:?}",
                        record.key
                    )
                })?;
                live.revive(n, term)?;
            }
            offset += page.records.len() as u64;
            let total = page
                .total_matched
                .context("a query asked for its total has none")?;
            if offset >= total {
                break;
            }
            ensure!(
                !page.records.is_empty(),
                "an empty page at offset {offset} of {total}"
            );
        }
        if reported.elapsed() >= PROGRESS {
            println!(
                "  rebuilding: expiry block {term} of {}, {} entities, {:.0} s",
                state.max_expiry,
                live.count(),
                started.elapsed().as_secs_f64()
            );
            reported = Instant::now();
        }
    }
    live.trim();
    ensure!(
        live.count() == state.live,
        "the index holds {} entities from the purge cursor on; the state record counts {}",
        live.count(),
        state.live
    );
    ensure!(
        live.base() == state.base_n,
        "the oldest live entity is {}; the state record says {}",
        live.base(),
        state.base_n
    );
    Ok(Some(live))
}
