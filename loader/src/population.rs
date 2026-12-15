//! How many entities to create in a block, and when they expire.

use rand::Rng;

/// Entity lifetimes: uniform in `min..=max` blocks.
#[derive(Clone, Copy, Debug)]
pub struct Lifetime {
    pub min: u64,
    pub max: u64,
}

impl Lifetime {
    /// A lifetime for an entity created in the steady state.
    pub fn sample(&self, rng: &mut impl Rng) -> u64 {
        rng.random_range(self.min..=self.max)
    }

    /// The time left to expiry of an entity met at a random moment in the
    /// steady state: density proportional to P(lifetime ≥ d). Fill entities
    /// get it from the fill's end, so the steady state starts with a flat
    /// expiry profile instead of a wave. At least 1, at most `max`.
    pub fn residual(&self, rng: &mut impl Rng) -> u64 {
        let (a, b) = (self.min as f64, self.max as f64);
        let u = rng.random::<f64>() * (a + b) / 2.0;
        let d = if u < a || b == a {
            u
        } else {
            // The trapezoid past `a`: ∫ₐᵈ (b − x)/(b − a) dx = u − a.
            b - ((b - a) * (b - a) - 2.0 * (b - a) * (u - a))
                .max(0.0)
                .sqrt()
        };
        (d.ceil() as u64).clamp(1, self.max)
    }
}

/// The last block of the fill: creates at `fill_rate` per block from block 1
/// reach `target`. Nothing expires or is deleted during the fill.
pub fn fill_end(target: u64, fill_rate: u64) -> u64 {
    target.div_ceil(fill_rate)
}

/// Creates that bring `live` back to `target`, capped per block.
pub fn creates(target: u64, live: u64, cap: u64) -> u64 {
    target.saturating_sub(live).min(cap)
}

/// A per-block count with mean `mean`: its whole part, plus one with the
/// probability of its fractional part.
pub fn per_block(mean: f64, rng: &mut impl Rng) -> u64 {
    let whole = mean.floor();
    let extra = rng.random::<f64>() < mean - whole;
    whole as u64 + u64::from(extra)
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use super::*;

    #[test]
    fn the_fill_creates_up_to_the_rate_then_the_target_holds() {
        assert_eq!(fill_end(1000, 300), 4);
        assert_eq!(fill_end(900, 300), 3);
        assert_eq!(creates(1000, 0, 300), 300);
        assert_eq!(creates(1000, 900, 300), 100);
        assert_eq!(creates(1000, 1000, 300), 0);
        // A purge or delete is replaced in the next block, up to the cap.
        assert_eq!(creates(1000, 993, 50), 7);
        assert_eq!(creates(1000, 600, 50), 50);
    }

    #[test]
    fn per_block_counts_keep_the_mean() {
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        let total: u64 = (0..10_000).map(|_| per_block(2.25, &mut rng)).sum();
        assert!((22_000..23_000).contains(&total), "{total}");
        assert_eq!(per_block(3.0, &mut rng), 3);
        assert_eq!(per_block(0.0, &mut rng), 0);
    }

    #[test]
    fn residual_lifetimes_match_the_steady_state() {
        let mut rng = ChaCha8Rng::seed_from_u64(4);
        let lifetime = Lifetime { min: 50, max: 150 };
        let draws: Vec<u64> = (0..200_000).map(|_| lifetime.residual(&mut rng)).collect();
        assert!(draws.iter().all(|&d| (1..=150).contains(&d)));
        // E[L²] / (2 E[L]) for L uniform on [50, 150]: (100² + 100²/12) / 200.
        let mean = draws.iter().sum::<u64>() as f64 / draws.len() as f64;
        assert!((mean - 54.17).abs() < 1.0, "{mean}");
        // Flat up to `min`, then falling: about as many at 1..=10 as at 41..=50.
        let in_range =
            |r: std::ops::RangeInclusive<u64>| draws.iter().filter(|d| r.contains(d)).count();
        let (early, late) = (in_range(1..=10), in_range(41..=50));
        assert!(early.abs_diff(late) < early / 10, "{early} vs {late}");
        assert!(in_range(141..=150) < early / 5);
    }

    #[test]
    fn a_fixed_lifetime_has_a_uniform_residual() {
        let mut rng = ChaCha8Rng::seed_from_u64(5);
        let lifetime = Lifetime { min: 10, max: 10 };
        let mut seen = [0u32; 11];
        for _ in 0..10_000 {
            seen[lifetime.residual(&mut rng) as usize] += 1;
        }
        assert_eq!(seen[0], 0);
        assert!(
            seen[1..].iter().all(|&c| (800..1200).contains(&c)),
            "{seen:?}"
        );
        assert_eq!(lifetime.sample(&mut rng), 10);
    }
}
