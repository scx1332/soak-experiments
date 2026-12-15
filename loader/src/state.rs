//! The loader's state, written into the database as one record in every
//! block and committed with it, as the Arkiv host keeps `arkiv_state`. Every
//! value is a function of the configuration and the block number, so runs
//! with the same configuration produce the same database.

use anyhow::{Context, Result, ensure};
use golemdb_api::{Budget, CellValue, Record, RecordOp, op};
use serde::Serialize;

use crate::keys::STATE_KEY;

/// Bumped when the record's meaning changes; older records are refused.
const FORMAT: u64 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct State {
    /// The last committed block (= commit number).
    pub block: u64,
    pub seed: u64,
    /// The next entity number to create.
    pub next_n: u64,
    /// The oldest entity number that may still be alive.
    pub base_n: u64,
    /// The oldest expiry block not fully purged.
    pub purge_cursor: u64,
    /// Entities in the database (expired but not yet purged ones included).
    pub live: u64,
    /// The last block of the initial fill.
    pub fill_end: u64,
    /// The latest expiry block ever set; a rebuild reads up to it.
    pub max_expiry: u64,
    /// The pruning window in use when this block was written; 0 for none.
    pub pruning_window: u64,
    pub totals: Totals,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    pub created: u64,
    pub updated: u64,
    pub extended: u64,
    pub deleted: u64,
    pub purged: u64,
    /// Value bytes written by creates, updates and extends.
    pub payload_bytes: u64,
}

impl Totals {
    pub fn add(&mut self, other: &Totals) {
        self.created += other.created;
        self.updated += other.updated;
        self.extended += other.extended;
        self.deleted += other.deleted;
        self.purged += other.purged;
        self.payload_bytes += other.payload_bytes;
    }
}

impl State {
    fn cells(&self) -> [(&'static str, u64); 16] {
        let t = &self.totals;
        [
            ("format", FORMAT),
            ("block", self.block),
            ("seed", self.seed),
            ("nextN", self.next_n),
            ("baseN", self.base_n),
            ("purgeCursor", self.purge_cursor),
            ("live", self.live),
            ("fillEnd", self.fill_end),
            ("maxExpiry", self.max_expiry),
            ("pruningWindow", self.pruning_window),
            ("created", t.created),
            ("updated", t.updated),
            ("extended", t.extended),
            ("deleted", t.deleted),
            ("purged", t.purged),
            ("payloadBytes", t.payload_bytes),
        ]
    }

    /// The record's first version, in block 1.
    pub fn create(&self) -> RecordOp<op::Create> {
        (self.cells().into_iter()).fold(
            RecordOp::create(STATE_KEY, Budget::Unlimited),
            |op, (name, value)| op.field(name, CellValue::from_u64(value)),
        )
    }

    /// Every later version.
    pub fn patch(&self) -> RecordOp<op::Patch> {
        (self.cells().into_iter()).fold(
            RecordOp::patch(STATE_KEY, Budget::Unlimited),
            |op, (name, value)| op.field(name, CellValue::from_u64(value)),
        )
    }

    pub fn from_record(record: &Record) -> Result<Self> {
        let get = |name: &str| -> Result<u64> {
            record
                .cells
                .get(name.as_bytes())
                .and_then(CellValue::as_u64)
                .with_context(|| format!("the state record has no u64 `{name}`"))
        };
        let format = get("format")?;
        ensure!(
            format == FORMAT,
            "the state record has format {format}; this loader reads {FORMAT}"
        );
        Ok(Self {
            block: get("block")?,
            seed: get("seed")?,
            next_n: get("nextN")?,
            base_n: get("baseN")?,
            purge_cursor: get("purgeCursor")?,
            live: get("live")?,
            fill_end: get("fillEnd")?,
            max_expiry: get("maxExpiry")?,
            pruning_window: get("pruningWindow")?,
            totals: Totals {
                created: get("created")?,
                updated: get("updated")?,
                extended: get("extended")?,
                deleted: get("deleted")?,
                purged: get("purged")?,
                payload_bytes: get("payloadBytes")?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use golemdb_api::{
        Api, CellLimits, Database, Genesis, HashAlgorithm, OpenConfig, PricingConfig, ReadTarget,
        RecordLimits,
    };

    use super::*;

    #[test]
    fn the_state_round_trips_through_the_database() {
        let genesis = Genesis::new(
            HashAlgorithm::Keccak256,
            CellLimits {
                max_cell_name_len: 32,
                max_str_len: 64,
                max_bytes_len: 128,
            },
            RecordLimits {
                max_cells: 100,
                max_indexed_cells: 100,
            },
            0,
            None,
            PricingConfig::zero(),
        );
        let db = Database::open_memory(&OpenConfig::new(genesis).genesis).unwrap();
        let mut state = State {
            block: 1,
            seed: 9,
            next_n: 120,
            base_n: 3,
            purge_cursor: 1,
            live: 117,
            fill_end: 2,
            max_expiry: 400,
            pruning_window: 64,
            totals: Totals {
                created: 120,
                deleted: 3,
                payload_bytes: 4096,
                ..Totals::default()
            },
        };
        let branch = db.begin().unwrap();
        db.create(branch, state.create()).into_result().unwrap();
        db.commit(branch).unwrap();
        state.block = 2;
        state.totals.purged = 5;
        let branch = db.begin().unwrap();
        db.patch(branch, state.patch()).into_result().unwrap();
        db.commit(branch).unwrap();
        let get = RecordOp::get(STATE_KEY, Budget::Unlimited);
        let record = db.get(ReadTarget::Head, get).into_result().unwrap();
        assert_eq!(State::from_record(&record).unwrap(), state);
    }
}
