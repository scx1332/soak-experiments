//! Entity number `n` ↔ 32-byte record key. Keys look random but invert, so a
//! key returned by a query maps back to the entity it names, with no table.
//!
//! The first 8 bytes are a bijective 64-bit mix of `n` and the seed; the other
//! 24 are derived from them. Decoding inverts the mix and re-encodes: a key
//! that the loader did not make (such as the state record's) does not
//! round-trip, except with probability 2^-192.

use golemdb_api::RecordKey;

/// The loader's own state record. Not an entity key (see `Keys::entity`).
pub const STATE_KEY: RecordKey = RecordKey(*b"golemdb-soak loader state record");

#[derive(Clone, Copy)]
pub struct Keys {
    salt: u64,
}

impl Keys {
    pub fn new(seed: u64) -> Self {
        Self {
            salt: splitmix(seed),
        }
    }

    pub fn key(&self, n: u64) -> RecordKey {
        let head = mix(n ^ self.salt);
        let mut key = [0u8; 32];
        key[..8].copy_from_slice(&head.to_be_bytes());
        let mut state = head;
        for chunk in key[8..].chunks_exact_mut(8) {
            state = splitmix(state ^ self.salt);
            chunk.copy_from_slice(&state.to_be_bytes());
        }
        RecordKey(key)
    }

    /// The entity number of a key made by `key`, or `None`.
    pub fn entity(&self, key: &RecordKey) -> Option<u64> {
        let head = u64::from_be_bytes(*key.0.first_chunk::<8>()?);
        let n = unmix(head) ^ self.salt;
        (self.key(n) == *key).then_some(n)
    }
}

const M1: u64 = 0xBF58_476D_1CE4_E5B9;
const M2: u64 = 0x94D0_49BB_1331_11EB;

/// SplitMix64's output step: a bijection on u64.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(M1);
    x = (x ^ (x >> 27)).wrapping_mul(M2);
    x ^ (x >> 31)
}

/// The inverse of `mix`.
fn unmix(mut x: u64) -> u64 {
    x = unshift(x, 31).wrapping_mul(inverse(M2));
    x = unshift(x, 27).wrapping_mul(inverse(M1));
    unshift(x, 30)
}

/// Inverts `x ^ (x >> shift)`.
fn unshift(x: u64, shift: u32) -> u64 {
    let mut y = x;
    let mut s = shift;
    while s < 64 {
        y = x ^ (y >> shift);
        s += shift;
    }
    y
}

/// The multiplicative inverse of an odd `a` modulo 2^64 (Newton's iteration).
const fn inverse(a: u64) -> u64 {
    let mut x = a; // correct to 3 bits for odd a
    let mut i = 0;
    while i < 5 {
        x = x.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(x)));
        i += 1;
    }
    x
}

/// SplitMix64: nearby inputs give unrelated outputs. Also seeds the per-block
/// random streams.
pub fn splitmix(x: u64) -> u64 {
    mix(x.wrapping_add(0x9E37_79B9_7F4A_7C15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        for seed in [0, 1, 6, u64::MAX] {
            let keys = Keys::new(seed);
            for n in (0..2000).chain([u64::MAX - 1, u64::MAX, 1 << 40]) {
                assert_eq!(keys.entity(&keys.key(n)), Some(n), "seed {seed}, n {n}");
            }
        }
    }

    #[test]
    fn mix_inverts() {
        for x in [0, 1, 2, 0xDEAD_BEEF, u64::MAX, 1 << 63] {
            assert_eq!(unmix(mix(x)), x);
        }
        assert_eq!(M1.wrapping_mul(inverse(M1)), 1);
        assert_eq!(M2.wrapping_mul(inverse(M2)), 1);
    }

    #[test]
    fn foreign_keys_do_not_decode() {
        let keys = Keys::new(6);
        assert_eq!(keys.entity(&STATE_KEY), None);
        assert_eq!(keys.entity(&RecordKey([0; 32])), None);
        // Another seed's keys are foreign too.
        assert_eq!(Keys::new(7).entity(&keys.key(5)), None);
        let mut tampered = keys.key(5);
        tampered.0[31] ^= 1;
        assert_eq!(keys.entity(&tampered), None);
    }

    #[test]
    fn neighbouring_entities_get_unrelated_keys() {
        let keys = Keys::new(1);
        let (a, b) = (keys.key(100).0, keys.key(101).0);
        let same = a.iter().zip(&b).filter(|(x, y)| x == y).count();
        assert!(same < 6, "{same} equal bytes");
    }
}
