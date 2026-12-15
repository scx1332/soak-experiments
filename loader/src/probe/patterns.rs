//! Probes of growth: patterns that keep the live data constant (or grow it
//! by a known amount) and ask whether any table grows anyway.

use std::collections::VecDeque;

use anyhow::{Result, ensure};
use golemdb_api::{
    Api, BranchId, Budget, CellValue, CountOp, Database, EqValue, Filter, RecordKey, RecordOp,
    marker, op,
};
use rand::{Rng, SeedableRng, seq::index::sample};
use rand_chacha::ChaCha8Rng;

use super::{Params, Pattern, Probe};
use crate::filters::name;
use crate::keys::Keys;

pub const PROBES: &[Probe] = &[
    Probe {
        name: "empty",
        about: "empty blocks: the baseline every other probe is compared with",
        params: "",
        commits: 10_000,
        make: |_| Ok(Box::new(Empty)),
    },
    Probe {
        name: "churn",
        about: "n small entities; each block deletes the per_block oldest and creates per_block new ones",
        params: "n=1000 per_block=10 fill=1000 attrs=2 payload=64 values=small|random64|prefix64|unique \
                 card=100 names=fixed|fresh hot_share=0",
        commits: 10_000,
        make: |p| Ok(Box::new(Churn::new(p)?)),
    },
    Probe {
        name: "longlived",
        about: "churn plus `long` entities that are never deleted: one per block (spread) or all in one block (bulk)",
        params: "mode=spread|bulk long=5000 + the churn params",
        commits: 6_000,
        make: |p| Ok(Box::new(LongLived::new(p)?)),
    },
    Probe {
        name: "keyreuse",
        about: "k keys deleted and created again every block (every), every other block (alternate), \
                or created and deleted inside one block (sameblock)",
        params: "mode=every|alternate|sameblock k=100 attrs=2 payload=64",
        commits: 10_000,
        make: |p| Ok(Box::new(KeyReuse::new(p)?)),
    },
    Probe {
        name: "update",
        about: "n entities; each block patches attribute `v` of per_block of them to a new value",
        params: "n=1000 per_block=10 values=random64|inc|dec|cycle card=4 targets=random|same",
        commits: 10_000,
        make: |p| Ok(Box::new(Update::new(p)?)),
    },
    Probe {
        name: "hot",
        about: "one entity patched every block: same value (noop), two values (toggle), a cell added and \
                removed (addremove), attribute<->field (kind), u64<->str (type)",
        params: "mode=noop|toggle|addremove|kind|type cells=4",
        commits: 10_000,
        make: |p| Ok(Box::new(Hot::new(p)?)),
    },
    Probe {
        name: "spread",
        about: "n survivors spread over the record-ID space: before each survivor's create, `burn` IDs are \
                used up by a create and delete in the same block; each block replaces the oldest survivor",
        params: "n=200 burn=4096 per_block=1 fill=20 attrs=2",
        commits: 3_000,
        make: |p| Ok(Box::new(Spread::new(p)?)),
    },
    Probe {
        name: "bigblock",
        about: "each block creates k entities with `fields` byte fields and `attrs` attributes and deletes \
                the k of the block before: pruning's per-commit batch limits",
        params: "k=1000 fields=16 attrs=0 payload=32",
        commits: 400,
        make: |p| Ok(Box::new(BigBlock::new(p)?)),
    },
    Probe {
        name: "wide",
        about: "one record of `width` cells; each block patches one cell (patch) or replaces the whole record \
                with a new one (recreate)",
        params: "width=1000 kind=field|attr mode=patch|recreate",
        commits: 5_000,
        make: |p| Ok(Box::new(Wide::new(p)?)),
    },
    Probe {
        name: "discard",
        about: "each block also stages `ops` creates on a second branch and seals it, then discards it \
                (discard), drops the handle without discarding (abandon), or does neither (none)",
        params: "mode=discard|abandon|none ops=10",
        commits: 5_000,
        make: |p| Ok(Box::new(Discard::new(p)?)),
    },
    Probe {
        name: "sawtooth",
        about: "fill to n entities at `rate` per block, delete them all at `rate` per block, repeat",
        params: "n=20000 rate=2000 attrs=2 payload=64",
        commits: 4_000,
        make: |p| Ok(Box::new(Sawtooth::new(p)?)),
    },
];

pub(super) fn create(db: &Database, branch: BranchId, op: RecordOp<op::Create>) -> Result<()> {
    db.create(branch, op).into_result()?;
    Ok(())
}

pub(super) fn patch(db: &Database, branch: BranchId, op: RecordOp<op::Patch>) -> Result<()> {
    db.patch(branch, op).into_result()?;
    Ok(())
}

pub(super) fn delete(db: &Database, branch: BranchId, key: RecordKey) -> Result<()> {
    db.delete(branch, RecordOp::delete(key, Budget::Unlimited))
        .into_result()?;
    Ok(())
}

/// Entities numbered in creation order, oldest first. Separate salts give
/// separate key spaces.
pub(super) struct Fifo {
    keys: Keys,
    next: u64,
    live: VecDeque<u64>,
}

impl Fifo {
    pub(super) fn new(salt: u64) -> Self {
        Self {
            keys: Keys::new(salt),
            next: 0,
            live: VecDeque::new(),
        }
    }

    /// A new entity's number and key.
    pub(super) fn push(&mut self) -> (u64, RecordKey) {
        let n = self.next;
        self.next += 1;
        self.live.push_back(n);
        (n, self.keys.key(n))
    }

    /// The oldest entity's key.
    pub(super) fn pop(&mut self) -> Option<RecordKey> {
        self.live.pop_front().map(|n| self.keys.key(n))
    }

    pub(super) fn len(&self) -> u64 {
        self.live.len() as u64
    }

    pub(super) fn key(&self, n: u64) -> RecordKey {
        self.keys.key(n)
    }
}

const ALPHANUMERIC: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

pub(super) fn random_str(rng: &mut impl Rng, prefix: usize, len: usize) -> String {
    (0..len)
        .map(|i| {
            if i < prefix {
                'p'
            } else {
                ALPHANUMERIC[rng.random_range(0..ALPHANUMERIC.len())] as char
            }
        })
        .collect()
}

/// Values of generated attributes.
#[derive(Clone, Copy)]
enum Values {
    /// `u64` below `card`.
    Small(u64),
    /// 64 random alphanumeric characters.
    Random64,
    /// 60 equal characters, then 4 random ones.
    Prefix64,
    /// A `u64` no other entity or attribute holds.
    Unique,
}

/// Small entities: `attrs` attributes and one byte field of `payload` bytes,
/// optionally an attribute `hot = 1` shared by a fraction of them.
#[derive(Clone)]
struct Shape {
    names: Vec<String>,
    fresh_names: bool,
    payload: usize,
    values: Values,
    hot_share: f64,
}

impl Shape {
    fn new(p: &mut Params) -> Result<Self> {
        let attrs = p.u64("attrs", 2)?;
        let payload = p.u64("payload", 64)? as usize;
        let values = match p
            .choice("values", &["small", "random64", "prefix64", "unique"])?
            .as_str()
        {
            "small" => Values::Small(p.u64("card", 100)?.max(1)),
            "random64" => Values::Random64,
            "prefix64" => Values::Prefix64,
            _ => Values::Unique,
        };
        let fresh_names = p.choice("names", &["fixed", "fresh"])? == "fresh";
        let hot_share = p.f64("hot_share", 0.0)?;
        Ok(Self {
            names: (0..attrs).map(|j| format!("a{j}")).collect(),
            fresh_names,
            payload,
            values,
            hot_share,
        })
    }

    fn value(&self, n: u64, j: usize, rng: &mut impl Rng) -> CellValue {
        match self.values {
            Values::Small(card) => CellValue::from_u64(rng.random_range(0..card)),
            Values::Random64 => CellValue::from_str(&random_str(rng, 0, 64)),
            Values::Prefix64 => CellValue::from_str(&random_str(rng, 60, 64)),
            Values::Unique => CellValue::from_u64(n * self.names.len() as u64 + j as u64),
        }
    }

    /// Entity `n`. Fresh names are never used by another entity.
    fn create(&self, key: RecordKey, n: u64, rng: &mut impl Rng) -> RecordOp<op::Create> {
        let mut op = RecordOp::create(key, Budget::Unlimited);
        for (j, fixed) in self.names.iter().enumerate() {
            let value = self.value(n, j, rng);
            op = if self.fresh_names {
                op.attribute(&format!("n{n}x{j}"), value)
            } else {
                op.attribute(fixed, value)
            };
        }
        if self.hot_share > 0.0 && rng.random_bool(self.hot_share.min(1.0)) {
            op = op.attribute("hot", CellValue::from_u64(1));
        }
        if self.payload > 0 {
            let mut bytes = vec![0u8; self.payload];
            rng.fill(&mut bytes[..]);
            op = op.field("payload", CellValue::from_bytes(&bytes));
        }
        op
    }
}

struct Empty;

impl Pattern for Empty {
    fn block(&mut self, _: &Database, _: BranchId, _: u64) -> Result<u64> {
        Ok(0)
    }
}

/// n entities; once filled, each block deletes the oldest `per_block` and
/// creates as many.
struct Churn {
    n: u64,
    per_block: u64,
    fill: u64,
    shape: Shape,
    live: Fifo,
    rng: ChaCha8Rng,
}

impl Churn {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            n: p.u64("n", 1000)?,
            per_block: p.u64("per_block", 10)?,
            fill: p.u64("fill", 1000)?.max(1),
            shape: Shape::new(p)?,
            live: Fifo::new(1),
            rng: ChaCha8Rng::seed_from_u64(11),
        })
    }

    fn filled(&self) -> bool {
        self.live.len() >= self.n
    }

    fn block(&mut self, db: &Database, branch: BranchId) -> Result<u64> {
        let mut ops = 0;
        let creates = if self.filled() {
            for _ in 0..self.per_block {
                if let Some(key) = self.live.pop() {
                    delete(db, branch, key)?;
                    ops += 1;
                }
            }
            self.per_block
        } else {
            self.fill.min(self.n - self.live.len())
        };
        for _ in 0..creates {
            let (n, key) = self.live.push();
            create(db, branch, self.shape.create(key, n, &mut self.rng))?;
            ops += 1;
        }
        Ok(ops)
    }
}

impl Pattern for Churn {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        Churn::block(self, db, branch)
    }
}

/// Churn, plus `long` entities of the same shape that are never deleted,
/// created once the churn population is full: one per block (spread) or all
/// in the first such block (bulk).
struct LongLived {
    churn: Churn,
    spread: bool,
    long: u64,
    lived: Fifo,
}

impl LongLived {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            spread: p.choice("mode", &["spread", "bulk"])? == "spread",
            long: p.u64("long", 5000)?,
            churn: Churn::new(p)?,
            lived: Fifo::new(2),
        })
    }
}

impl Pattern for LongLived {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        let filled = self.churn.filled();
        let mut ops = self.churn.block(db, branch)?;
        if filled && self.lived.len() < self.long {
            let count = if self.spread { 1 } else { self.long };
            for _ in 0..count {
                let (n, key) = self.lived.push();
                let op = self.churn.shape.create(key, n, &mut self.churn.rng);
                create(db, branch, op)?;
                ops += 1;
            }
        }
        Ok(ops)
    }
}

struct KeyReuse {
    mode: String,
    k: u64,
    shape: Shape,
    keys: Fifo,
    rng: ChaCha8Rng,
}

impl KeyReuse {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            mode: p.choice("mode", &["every", "alternate", "sameblock"])?,
            k: p.u64("k", 100)?,
            shape: Shape::new(p)?,
            keys: Fifo::new(3),
            rng: ChaCha8Rng::seed_from_u64(13),
        })
    }

    fn create_all(&mut self, db: &Database, branch: BranchId) -> Result<u64> {
        for n in 0..self.k {
            let op = self.shape.create(self.keys.key(n), n, &mut self.rng);
            create(db, branch, op)?;
        }
        Ok(self.k)
    }

    fn delete_all(&mut self, db: &Database, branch: BranchId) -> Result<u64> {
        for n in 0..self.k {
            delete(db, branch, self.keys.key(n))?;
        }
        Ok(self.k)
    }
}

impl Pattern for KeyReuse {
    fn block(&mut self, db: &Database, branch: BranchId, commit: u64) -> Result<u64> {
        match self.mode.as_str() {
            "every" if commit == 1 => self.create_all(db, branch),
            "every" => Ok(self.delete_all(db, branch)? + self.create_all(db, branch)?),
            "alternate" if commit % 2 == 1 => self.create_all(db, branch),
            "alternate" => self.delete_all(db, branch),
            _ => Ok(self.create_all(db, branch)? + self.delete_all(db, branch)?),
        }
    }
}

/// n entities with attribute `v` and a 64-byte payload; each block patches
/// `v` of `per_block` of them (random ones, or always the same ones).
struct Update {
    n: u64,
    per_block: u64,
    values: String,
    card: u64,
    same: bool,
    keys: Fifo,
    rng: ChaCha8Rng,
    counter: u64,
}

impl Update {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            n: p.u64("n", 1000)?,
            per_block: p.u64("per_block", 10)?,
            values: p.choice("values", &["random64", "inc", "dec", "cycle"])?,
            card: p.u64("card", 4)?.max(1),
            same: p.choice("targets", &["random", "same"])? == "same",
            keys: Fifo::new(4),
            rng: ChaCha8Rng::seed_from_u64(17),
            counter: 0,
        })
    }

    fn next_value(&mut self) -> CellValue {
        self.counter += 1;
        match self.values.as_str() {
            "random64" => CellValue::from_str(&random_str(&mut self.rng, 0, 64)),
            "inc" => CellValue::from_u64(self.counter),
            "dec" => CellValue::from_u64(u64::MAX - self.counter),
            _ => CellValue::from_u64(self.counter % self.card),
        }
    }
}

impl Pattern for Update {
    fn block(&mut self, db: &Database, branch: BranchId, commit: u64) -> Result<u64> {
        if commit == 1 {
            for _ in 0..self.n {
                let (_, key) = self.keys.push();
                let mut payload = [0u8; 64];
                self.rng.fill(&mut payload[..]);
                let value = self.next_value();
                let op = RecordOp::create(key, Budget::Unlimited)
                    .attribute("v", value)
                    .field("payload", CellValue::from_bytes(&payload));
                create(db, branch, op)?;
            }
            return Ok(self.n);
        }
        let targets: Vec<u64> = if self.same {
            (0..self.per_block.min(self.n)).collect()
        } else {
            (sample(
                &mut self.rng,
                self.n as usize,
                self.per_block.min(self.n) as usize,
            )
            .iter())
            .map(|i| i as u64)
            .collect()
        };
        for n in &targets {
            let value = self.next_value();
            let op = RecordOp::patch(self.keys.key(*n), Budget::Unlimited).attribute("v", value);
            patch(db, branch, op)?;
        }
        Ok(targets.len() as u64)
    }
}

/// One entity patched every block.
struct Hot {
    mode: String,
    cells: u64,
    key: RecordKey,
}

impl Hot {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            mode: p.choice("mode", &["noop", "toggle", "addremove", "kind", "type"])?,
            cells: p.u64("cells", 4)?,
            key: Keys::new(5).key(0),
        })
    }
}

impl Pattern for Hot {
    fn block(&mut self, db: &Database, branch: BranchId, commit: u64) -> Result<u64> {
        if commit == 1 {
            let mut op = RecordOp::create(self.key, Budget::Unlimited)
                .attribute("v", CellValue::from_str("a"));
            for j in 0..self.cells {
                op = op.attribute(&format!("c{j}"), CellValue::from_u64(j));
            }
            create(db, branch, op)?;
            return Ok(1);
        }
        let odd = commit % 2 == 1;
        let op = RecordOp::patch(self.key, Budget::Unlimited);
        let op = match self.mode.as_str() {
            "noop" => op.attribute("v", CellValue::from_str("a")),
            "toggle" => op.attribute("v", CellValue::from_str(if odd { "a" } else { "b" })),
            "addremove" if odd => op.remove("x"),
            "addremove" => op.attribute("x", CellValue::from_u64(commit)),
            "kind" if odd => op.attribute("v", CellValue::from_str("a")),
            "kind" => op.field("v", CellValue::from_str("a")),
            _ if odd => op.attribute("v", CellValue::from_str("a")),
            _ => op.attribute("v", CellValue::from_u64(7)),
        };
        patch(db, branch, op)?;
        Ok(1)
    }
}

/// `n` survivors with attribute `s = 1` and `attrs` small attributes, their
/// record IDs `burn + 1` apart: before each survivor is created, `burn`
/// throwaway records are created and deleted in the same block, which uses
/// up their IDs and stores nothing.
struct Spread {
    n: u64,
    burn: u64,
    per_block: u64,
    fill: u64,
    attrs: u64,
    survivors: Fifo,
    throwaway: Fifo,
    rng: ChaCha8Rng,
}

impl Spread {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            n: p.u64("n", 200)?,
            burn: p.u64("burn", 4096)?,
            per_block: p.u64("per_block", 1)?,
            fill: p.u64("fill", 20)?.max(1),
            attrs: p.u64("attrs", 2)?,
            survivors: Fifo::new(6),
            throwaway: Fifo::new(7),
            rng: ChaCha8Rng::seed_from_u64(19),
        })
    }

    fn survivor(&mut self, db: &Database, branch: BranchId) -> Result<u64> {
        for _ in 0..self.burn {
            let (_, key) = self.throwaway.push();
            create(db, branch, RecordOp::create(key, Budget::Unlimited))?;
            self.throwaway.pop();
            delete(db, branch, key)?;
        }
        let (_, key) = self.survivors.push();
        let mut op =
            RecordOp::create(key, Budget::Unlimited).attribute("s", CellValue::from_u64(1));
        for j in 0..self.attrs {
            op = op.attribute(
                &format!("a{j}"),
                CellValue::from_u64(self.rng.random_range(0..100)),
            );
        }
        create(db, branch, op)?;
        Ok(2 * self.burn + 1)
    }
}

impl Pattern for Spread {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        let mut ops = 0;
        let creates = if self.survivors.len() < self.n {
            self.fill.min(self.n - self.survivors.len())
        } else {
            for _ in 0..self.per_block {
                if let Some(key) = self.survivors.pop() {
                    delete(db, branch, key)?;
                    ops += 1;
                }
            }
            self.per_block
        };
        for _ in 0..creates {
            ops += self.survivor(db, branch)?;
        }
        Ok(ops)
    }

    /// How long counting the survivors' shared term takes.
    fn measure(&mut self, db: &Database, _: u64) -> Result<Vec<(String, f64)>> {
        let filter = Filter::Eq {
            field: name("s"),
            value: EqValue::of(marker::U64, 1),
        };
        let start = std::time::Instant::now();
        let count = db
            .count(None, CountOp::filter(filter, Budget::Unlimited))
            .into_result()?;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        ensure!(count <= self.n, "{count} survivors counted");
        Ok(vec![
            ("count_s.ms".to_owned(), ms),
            ("count_s.result".to_owned(), count as f64),
        ])
    }
}

/// Each block creates k entities and deletes the k created in the block
/// before.
struct BigBlock {
    k: u64,
    fields: Vec<String>,
    attrs: Vec<String>,
    payload: usize,
    live: Fifo,
    rng: ChaCha8Rng,
}

impl BigBlock {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            k: p.u64("k", 1000)?,
            fields: (0..p.u64("fields", 16)?).map(|j| format!("f{j}")).collect(),
            attrs: (0..p.u64("attrs", 0)?).map(|j| format!("a{j}")).collect(),
            payload: p.u64("payload", 32)? as usize,
            live: Fifo::new(8),
            rng: ChaCha8Rng::seed_from_u64(23),
        })
    }
}

impl Pattern for BigBlock {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        let mut ops = 0;
        while self.live.len() > 0 {
            let key = self.live.pop().expect("not empty");
            delete(db, branch, key)?;
            ops += 1;
        }
        let mut bytes = vec![0u8; self.payload];
        for _ in 0..self.k {
            let (_, key) = self.live.push();
            let mut op = RecordOp::create(key, Budget::Unlimited);
            for name in &self.fields {
                self.rng.fill(&mut bytes[..]);
                op = op.field(name, CellValue::from_bytes(&bytes));
            }
            for name in &self.attrs {
                op = op.attribute(name, CellValue::from_u64(self.rng.random_range(0..1000)));
            }
            create(db, branch, op)?;
            ops += 1;
        }
        Ok(ops)
    }
}

/// One record of `width` cells (`u64`, fields or attributes).
struct Wide {
    width: u64,
    attr: bool,
    recreate: bool,
    records: Fifo,
    rng: ChaCha8Rng,
}

impl Wide {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            width: p.u64("width", 1000)?.max(1),
            attr: p.choice("kind", &["field", "attr"])? == "attr",
            recreate: p.choice("mode", &["patch", "recreate"])? == "recreate",
            records: Fifo::new(9),
            rng: ChaCha8Rng::seed_from_u64(29),
        })
    }

    fn cell<O: WithCell>(&self, op: O, j: u64, value: u64) -> O {
        op.with_cell(&format!("w{j}"), CellValue::from_u64(value), self.attr)
    }
}

/// `attribute` or `field` on creates and patches alike.
trait WithCell {
    fn with_cell(self, name: &str, value: CellValue, attr: bool) -> Self;
}

impl WithCell for RecordOp<op::Create> {
    fn with_cell(self, name: &str, value: CellValue, attr: bool) -> Self {
        if attr {
            self.attribute(name, value)
        } else {
            self.field(name, value)
        }
    }
}

impl WithCell for RecordOp<op::Patch> {
    fn with_cell(self, name: &str, value: CellValue, attr: bool) -> Self {
        if attr {
            self.attribute(name, value)
        } else {
            self.field(name, value)
        }
    }
}

impl Pattern for Wide {
    fn block(&mut self, db: &Database, branch: BranchId, commit: u64) -> Result<u64> {
        if commit == 1 || self.recreate {
            let mut ops = 0;
            if let Some(key) = self.records.pop() {
                delete(db, branch, key)?;
                ops += 1;
            }
            let (_, key) = self.records.push();
            let mut op = RecordOp::create(key, Budget::Unlimited);
            for j in 0..self.width {
                let value = self.rng.random_range(0..1_000_000);
                op = self.cell(op, j, value);
            }
            create(db, branch, op)?;
            return Ok(ops + 1);
        }
        let j = self.rng.random_range(0..self.width);
        let value = self.rng.random_range(0..1_000_000);
        let op = self.cell(
            RecordOp::patch(self.records.key(0), Budget::Unlimited),
            j,
            value,
        );
        patch(db, branch, op)?;
        Ok(1)
    }
}

/// Each block also stages creates on a second branch and seals it.
struct Discard {
    mode: String,
    ops: u64,
    keys: Fifo,
}

impl Discard {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            mode: p.choice("mode", &["discard", "abandon", "none"])?,
            ops: p.u64("ops", 10)?,
            keys: Fifo::new(10),
        })
    }
}

impl Pattern for Discard {
    fn block(&mut self, db: &Database, _: BranchId, _: u64) -> Result<u64> {
        if self.mode == "none" {
            return Ok(0);
        }
        let side = db.begin()?;
        for _ in 0..self.ops {
            let (n, key) = self.keys.push();
            self.keys.pop();
            let op = RecordOp::create(key, Budget::Unlimited)
                .attribute("a", CellValue::from_u64(n % 100))
                .field("payload", CellValue::from_bytes(&[7; 64]));
            create(db, side, op)?;
        }
        db.seal(side)?;
        if self.mode == "discard" {
            db.discard(side)?;
        }
        Ok(self.ops)
    }
}

/// Fill to n, delete everything, repeat.
struct Sawtooth {
    n: u64,
    rate: u64,
    shape: Shape,
    live: Fifo,
    filling: bool,
    rng: ChaCha8Rng,
}

impl Sawtooth {
    fn new(p: &mut Params) -> Result<Self> {
        Ok(Self {
            n: p.u64("n", 20_000)?,
            rate: p.u64("rate", 2000)?.max(1),
            shape: Shape::new(p)?,
            live: Fifo::new(11),
            filling: true,
            rng: ChaCha8Rng::seed_from_u64(31),
        })
    }
}

impl Pattern for Sawtooth {
    fn block(&mut self, db: &Database, branch: BranchId, _: u64) -> Result<u64> {
        let mut ops = 0;
        if self.filling {
            for _ in 0..self.rate.min(self.n - self.live.len()) {
                let (n, key) = self.live.push();
                create(db, branch, self.shape.create(key, n, &mut self.rng))?;
                ops += 1;
            }
            self.filling = self.live.len() < self.n;
        } else {
            for _ in 0..self.rate {
                let Some(key) = self.live.pop() else { break };
                delete(db, branch, key)?;
                ops += 1;
            }
            self.filling = self.live.len() == 0;
        }
        Ok(ops)
    }
}
