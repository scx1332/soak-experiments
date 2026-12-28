//! What the loader knows about the entities in the database, in bounded memory.
//!
//! Entities are numbered in creation order. `Live` holds one `u32` per number
//! in the window `[base, next)`: the entity's expiry block, or `GONE` once it
//! was purged or deleted. The window's front advances past gone entities, so
//! its length follows the oldest entity still alive, not the run's length.
//! `ExpiryCounts` holds how many entities expire at each block from the purge
//! cursor on, to check purge queries and measure the backlog.

use std::collections::VecDeque;

use anyhow::{Context, Result, bail, ensure};
use rand::Rng;

/// The slot of an entity that is no longer in the database.
const GONE: u32 = 0;

/// Draws of a random slot before giving up when most of the window is gone.
const SAMPLE_ATTEMPTS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub struct Live {
    base: u64,
    slots: VecDeque<u32>,
    count: u64,
    expiries: ExpiryCounts,
}

impl Live {
    /// An empty set whose next entity is `next`, with the purge cursor at `cursor`.
    pub fn new(next: u64, cursor: u64) -> Self {
        Self {
            base: next,
            slots: VecDeque::new(),
            count: 0,
            expiries: ExpiryCounts::new(cursor),
        }
    }

    /// For a rebuild: the window `[base, next)` with every entity gone until
    /// `revive` finds it, then `trim`.
    pub fn gone(base: u64, next: u64, cursor: u64) -> Result<Self> {
        ensure!(base <= next, "window [{base}, {next}) is reversed");
        let len = usize::try_from(next - base)?;
        Ok(Self {
            base,
            slots: VecDeque::from(vec![GONE; len]),
            count: 0,
            expiries: ExpiryCounts::new(cursor),
        })
    }

    /// Entities in the database.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// The oldest entity number that may still be alive.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The next entity number to create.
    pub fn next(&self) -> u64 {
        self.base + self.slots.len() as u64
    }

    /// Slots held: live entities plus gone ones inside the window.
    pub fn window(&self) -> u64 {
        self.slots.len() as u64
    }

    /// Adds the next entity, expiring at `expiry`, and returns its number.
    pub fn insert(&mut self, expiry: u64) -> Result<u64> {
        let n = self.next();
        self.slots.push_back(slot(expiry)?);
        self.count += 1;
        self.expiries.add(expiry)?;
        Ok(n)
    }

    /// Marks a gone entity of the window live again (a rebuild found it).
    pub fn revive(&mut self, n: u64, expiry: u64) -> Result<()> {
        let i = (n.checked_sub(self.base))
            .filter(|&i| i < self.window())
            .with_context(|| format!("entity {n} is outside [{}, {})", self.base, self.next()))?;
        let entry = &mut self.slots[i as usize];
        ensure!(*entry == GONE, "entity {n} is found twice");
        *entry = slot(expiry)?;
        self.count += 1;
        self.expiries.add(expiry)
    }

    /// Advances the window past gone entities at its front.
    pub fn trim(&mut self) {
        while self.slots.front() == Some(&GONE) {
            self.slots.pop_front();
            self.base += 1;
        }
    }

    /// The expiry block of a live entity.
    pub fn expiry(&self, n: u64) -> Option<u64> {
        let i = n.checked_sub(self.base)?;
        let slot = *self.slots.get(usize::try_from(i).ok()?)?;
        (slot != GONE).then_some(slot.into())
    }

    /// Removes a live entity (purged or deleted) and returns its expiry block.
    pub fn remove(&mut self, n: u64) -> Result<u64> {
        let Some(expiry) = self.expiry(n) else {
            bail!("entity {n} is not live");
        };
        self.slots[(n - self.base) as usize] = GONE;
        self.count -= 1;
        self.expiries.remove(expiry)?;
        self.trim();
        Ok(expiry)
    }

    /// Moves a live entity's expiry (an extend).
    pub fn set_expiry(&mut self, n: u64, expiry: u64) -> Result<()> {
        let Some(old) = self.expiry(n) else {
            bail!("entity {n} is not live");
        };
        let new = slot(expiry)?;
        self.expiries.remove(old)?;
        self.expiries.add(expiry)?;
        self.slots[(n - self.base) as usize] = new;
        Ok(())
    }

    /// A random live entity numbered at least `from`, or `None` when no draw hits one.
    pub fn sample(&self, rng: &mut impl Rng, from: u64) -> Option<u64> {
        let (low, high) = (from.max(self.base), self.next());
        if low >= high {
            return None;
        }
        (0..SAMPLE_ATTEMPTS)
            .map(|_| rng.random_range(low..high))
            .find(|&n| self.expiry(n).is_some())
    }

    /// The numbers of the entities in the database, ascending.
    pub fn entities(&self) -> impl Iterator<Item = u64> {
        (self.base..)
            .zip(&self.slots)
            .filter(|&(_, &slot)| slot != GONE)
            .map(|(n, _)| n)
    }

    pub fn expiries(&self) -> &ExpiryCounts {
        &self.expiries
    }

    /// Moves the purge cursor; no live entity may expire before it.
    pub fn advance_cursor(&mut self, cursor: u64) -> Result<()> {
        self.expiries.advance(cursor)
    }
}

/// Live entities per expiry block, for blocks from the purge cursor on.
#[derive(Debug, PartialEq, Eq)]
pub struct ExpiryCounts {
    first: u64,
    counts: VecDeque<u32>,
}

impl ExpiryCounts {
    fn new(first: u64) -> Self {
        Self {
            first,
            counts: VecDeque::new(),
        }
    }

    /// Live entities expiring at `block`.
    pub fn at(&self, block: u64) -> u64 {
        block
            .checked_sub(self.first)
            .and_then(|i| self.counts.get(i as usize))
            .map_or(0, |&c| c.into())
    }

    /// Live entities expiring at or before `block`: the purge backlog at `block`.
    pub fn up_to(&self, block: u64) -> u64 {
        let len = (block + 1).saturating_sub(self.first) as usize;
        self.counts.iter().take(len).map(|&c| u64::from(c)).sum()
    }

    fn add(&mut self, block: u64) -> Result<()> {
        ensure!(
            block >= self.first,
            "expiry block {block} is before the purge cursor {}",
            self.first
        );
        let i = (block - self.first) as usize;
        if i >= self.counts.len() {
            self.counts.resize(i + 1, 0);
        }
        self.counts[i] += 1;
        Ok(())
    }

    fn remove(&mut self, block: u64) -> Result<()> {
        let i = block.checked_sub(self.first).map(|i| i as usize);
        match i.and_then(|i| self.counts.get_mut(i)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                Ok(())
            }
            _ => bail!("no live entity is counted at expiry block {block}"),
        }
    }

    fn advance(&mut self, cursor: u64) -> Result<()> {
        while self.first < cursor {
            let count = self.counts.pop_front().unwrap_or(0);
            ensure!(
                count == 0,
                "{count} live entities expire at block {}, behind the purge cursor {cursor}",
                self.first
            );
            self.first += 1;
        }
        Ok(())
    }
}

/// An expiry block as a slot: blocks are kept in 32 bits.
fn slot(expiry: u64) -> Result<u32> {
    let slot =
        u32::try_from(expiry).with_context(|| format!("block {expiry} needs over 32 bits"))?;
    ensure!(slot != GONE, "expiry block 0");
    Ok(slot)
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use super::*;

    #[test]
    fn the_window_advances_past_gone_entities() {
        let mut live = Live::new(0, 1);
        for n in 0..5 {
            assert_eq!(live.insert(10 + n).unwrap(), n);
        }
        assert_eq!((live.base(), live.next(), live.count()), (0, 5, 5));
        live.remove(1).unwrap();
        assert_eq!((live.base(), live.window()), (0, 5));
        live.remove(0).unwrap();
        assert_eq!((live.base(), live.window(), live.count()), (2, 3, 3));
        assert_eq!(live.expiry(1), None);
        assert_eq!(live.expiry(3), Some(13));
        assert!(live.remove(1).is_err());
        for n in 2..5 {
            live.remove(n).unwrap();
        }
        assert_eq!((live.base(), live.next(), live.count()), (5, 5, 0));
        assert_eq!(live.insert(20).unwrap(), 5);
        assert_eq!((live.base(), live.next()), (5, 6));
        assert!(live.insert(0).is_err());
        assert!(live.insert(1 << 32).is_err());
    }

    #[test]
    fn a_rebuild_revives_entities_in_any_order() {
        let mut built = Live::new(3, 1);
        for expiry in [9, 4, 7, 9, 5] {
            built.insert(expiry).unwrap();
        }
        built.remove(3).unwrap();
        built.remove(5).unwrap();
        let mut rebuilt = Live::gone(3, 8, 1).unwrap();
        for (n, expiry) in [(7, 5), (4, 4), (6, 9)] {
            rebuilt.revive(n, expiry).unwrap();
        }
        assert!(rebuilt.revive(6, 9).is_err(), "twice");
        assert!(rebuilt.revive(8, 9).is_err(), "outside");
        rebuilt.trim();
        assert_eq!(rebuilt.base(), 4);
        assert_eq!(rebuilt, built);
    }

    #[test]
    fn expiry_counts_follow_inserts_extends_and_removals() {
        let mut live = Live::new(0, 2);
        live.insert(2).unwrap();
        live.insert(2).unwrap();
        live.insert(4).unwrap();
        assert!(live.insert(1).is_err(), "before the cursor");
        let counts = live.expiries();
        assert_eq!((counts.at(2), counts.at(3), counts.at(4)), (2, 0, 1));
        assert_eq!(counts.up_to(3), 2);
        live.set_expiry(1, 6).unwrap();
        assert_eq!(live.expiry(1), Some(6));
        assert_eq!((live.expiries().at(2), live.expiries().at(6)), (1, 1));
        assert!(
            live.advance_cursor(3).is_err(),
            "entity 0 still expires at 2"
        );
        let mut live = Live::new(0, 2);
        live.insert(2).unwrap();
        live.insert(5).unwrap();
        live.remove(0).unwrap();
        live.advance_cursor(4).unwrap();
        assert_eq!((live.expiries().at(4), live.expiries().at(5)), (0, 1));
        assert_eq!(live.expiries().up_to(10), 1);
    }

    #[test]
    fn samples_hit_only_live_entities_at_or_after_the_horizon() {
        let mut live = Live::new(0, 1);
        for _ in 0..100 {
            live.insert(50).unwrap();
        }
        for n in (0..100).filter(|n| n % 3 != 0) {
            live.remove(n).unwrap();
        }
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        for _ in 0..200 {
            let n = live.sample(&mut rng, 40).unwrap();
            assert!(n >= 40 && n.is_multiple_of(3), "{n}");
        }
        assert_eq!(live.sample(&mut rng, 100), None);
        assert!(live.entities().eq((0..100).step_by(3)));
    }
}
