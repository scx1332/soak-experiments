//! One block: begin, purge, the loader's operations, the state record, seal,
//! commit. Generating values happens between the purge and the operations
//! and is outside every timer.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use golemdb_api::{Api, Budget, CellValue, Database, RecordOp, op};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use crate::config::{Config, EXPIRES_AT};
use crate::keys::{Keys, splitmix};
use crate::live::Live;
use crate::population::{self, Lifetime};
use crate::purge::Purge;
use crate::shape::Shape;
use crate::state::{State, Totals};
use crate::trace::Digest;

/// Draws for an update, extend or delete target before the operation is skipped.
const PICK_ATTEMPTS: usize = 8;

/// Extends pick among the youngest `EXTEND_HORIZON × target` entities, so a
/// few entities extended again and again cannot hold the window open forever.
const EXTEND_HORIZON: u64 = 3;

/// The per-block workload, from the configuration.
pub struct Workload {
    seed: u64,
    target: u64,
    fill_rate: u64,
    max_creates: u64,
    lifetime: Lifetime,
    extend_by: u64,
    updates: f64,
    extends: f64,
    deletes: f64,
    purge: Purge,
}

impl Workload {
    pub fn new(config: &Config) -> Self {
        let (min, max) = config.lifetime_range();
        let o = &config.operations;
        Self {
            seed: config.seed,
            target: config.population.target_entities,
            fill_rate: config.population.fill_rate,
            max_creates: config.max_creates_per_block(),
            lifetime: Lifetime { min, max },
            extend_by: config.extend_by(),
            updates: o.updates_per_block,
            extends: o.extends_per_block,
            deletes: o.deletes_per_block,
            purge: Purge {
                limit: o.purge_limit,
                page_size: o.purge_page_size,
                offset_paging: o.purge_offset_paging,
            },
        }
    }
}

/// What a block did and how long its parts took.
pub struct BlockReport {
    pub block: u64,
    pub counts: Totals,
    pub purge_queries: u64,
    pub purge: Duration,
    pub ops: Duration,
    pub seal: Duration,
    pub commit: Duration,
    pub state_root: [u8; 32],
    pub index_root: [u8; 32],
    /// The digest of the block's operations, in the order they were applied.
    pub input: String,
}

impl BlockReport {
    /// Engine time: everything but generating values.
    pub fn total(&self) -> Duration {
        self.purge + self.ops + self.seal + self.commit
    }
}

enum Op {
    Create(RecordOp<op::Create>),
    Patch(RecordOp<op::Patch>),
    Delete(RecordOp<op::Delete>),
}

/// The database, the workload and what the loader knows of the entities.
pub struct Loader<'a> {
    pub db: &'a Database,
    pub keys: Keys,
    pub shape: Shape,
    pub workload: Workload,
    pub state: State,
    pub live: Live,
}

impl Loader<'_> {
    /// Runs and commits the next block.
    pub fn block(&mut self) -> Result<BlockReport> {
        let block = self.state.block + 1;
        let db = self.db;
        let branch = db.begin()?;
        let mut input = Digest::default();
        let start = Instant::now();
        let purged = (self.workload.purge)
            .run(
                db,
                branch,
                block,
                &mut self.state.purge_cursor,
                &mut self.live,
                &self.keys,
                &mut input,
            )
            .with_context(|| format!("purge in block {block}"))?;
        let purge = start.elapsed();

        let mut counts = Totals {
            purged: purged.entities,
            ..Totals::default()
        };
        let mut rng = ChaCha8Rng::seed_from_u64(splitmix(self.workload.seed ^ splitmix(block)));
        let ops = self.plan(block, &mut rng, &mut counts)?;
        self.state.block = block;
        self.state.next_n = self.live.next();
        self.state.base_n = self.live.base();
        self.state.live = self.live.count();
        self.state.totals.add(&counts);
        let state = if block == 1 {
            Op::Create(self.state.create())
        } else {
            Op::Patch(self.state.patch())
        };
        for op in ops.iter().chain([&state]) {
            match op {
                Op::Create(op) => input.create(op),
                Op::Patch(op) => input.patch(op),
                Op::Delete(op) => input.delete(op.record_key()),
            }
        }

        let start = Instant::now();
        for op in ops.into_iter().chain([state]) {
            let (kind, result) = match op {
                Op::Create(op) => ("create", db.create(branch, op).into_result().map(drop)),
                Op::Patch(op) => ("patch", db.patch(branch, op).into_result()),
                Op::Delete(op) => ("delete", db.delete(branch, op).into_result()),
            };
            result.with_context(|| format!("a {kind} in block {block}"))?;
        }
        let ops = start.elapsed();
        let start = Instant::now();
        let sealed = db
            .seal(branch)
            .with_context(|| format!("sealing block {block}"))?;
        let seal = start.elapsed();
        let start = Instant::now();
        let commit = db
            .commit(branch)
            .with_context(|| format!("committing block {block}"))?;
        let commit_time = start.elapsed();
        ensure!(
            commit.get() == block,
            "block {block} was committed as commit {commit}"
        );
        Ok(BlockReport {
            block,
            counts,
            purge_queries: purged.queries,
            purge,
            ops,
            seal,
            commit: commit_time,
            state_root: sealed.state_root,
            index_root: sealed.index_root,
            input: input.finish(),
        })
    }

    /// The block's operations after the purge, updating `live` as it goes, so
    /// no entity is picked twice in a block and none that has expired.
    fn plan(&mut self, block: u64, rng: &mut ChaCha8Rng, counts: &mut Totals) -> Result<Vec<Op>> {
        let w = &self.workload;
        let fill = block <= self.state.fill_end;
        let mut ops = Vec::new();
        if !fill {
            let mut touched = HashSet::new();
            for _ in 0..population::per_block(w.deletes, rng) {
                let Some((n, _)) = self.pick(rng, block, 0, &touched) else {
                    continue;
                };
                touched.insert(n);
                self.live.remove(n)?;
                ops.push(Op::Delete(RecordOp::delete(
                    self.keys.key(n),
                    Budget::Unlimited,
                )));
                counts.deleted += 1;
            }
            for _ in 0..population::per_block(w.updates, rng) {
                let Some((n, _)) = self.pick(rng, block, 0, &touched) else {
                    continue;
                };
                touched.insert(n);
                let update = self.shape.update(self.keys.key(n), rng);
                ops.push(Op::Patch(update.op));
                counts.updated += 1;
                counts.payload_bytes += update.bytes;
            }
            let horizon = self.live.next().saturating_sub(EXTEND_HORIZON * w.target);
            let latest = block + w.lifetime.max;
            for _ in 0..population::per_block(w.extends, rng) {
                // An extend moves the expiry later, at most `max` lifetime ahead.
                let found = (0..PICK_ATTEMPTS)
                    .filter_map(|_| self.pick(rng, block, horizon, &touched))
                    .find(|&(_, expiry)| expiry < latest);
                let Some((n, expiry)) = found else { continue };
                touched.insert(n);
                let extended = (expiry + w.extend_by).min(latest);
                self.live.set_expiry(n, extended)?;
                self.state.max_expiry = self.state.max_expiry.max(extended);
                let patch = RecordOp::patch(self.keys.key(n), Budget::Unlimited)
                    .attribute(EXPIRES_AT, CellValue::from_u64(extended));
                ops.push(Op::Patch(patch));
                counts.extended += 1;
                counts.payload_bytes += 8;
            }
        }
        let cap = if fill { w.fill_rate } else { w.max_creates };
        for _ in 0..population::creates(w.target, self.live.count(), cap) {
            let expiry = if fill {
                self.state.fill_end + w.lifetime.residual(rng)
            } else {
                block + w.lifetime.sample(rng)
            };
            let n = self.live.insert(expiry)?;
            self.state.max_expiry = self.state.max_expiry.max(expiry);
            let created = self.shape.create(self.keys.key(n), n, expiry, rng);
            ops.push(Op::Create(created.op));
            counts.created += 1;
            counts.payload_bytes += created.bytes;
        }
        Ok(ops)
    }

    /// A live entity numbered at least `from`, not expired at `block` and not
    /// yet touched in it, with its expiry.
    fn pick(
        &self,
        rng: &mut ChaCha8Rng,
        block: u64,
        from: u64,
        touched: &HashSet<u64>,
    ) -> Option<(u64, u64)> {
        (0..PICK_ATTEMPTS)
            .filter_map(|_| self.live.sample(rng, from))
            .filter_map(|n| Some((n, self.live.expiry(n)?)))
            .find(|&(n, expiry)| expiry > block && !touched.contains(&n))
    }
}
