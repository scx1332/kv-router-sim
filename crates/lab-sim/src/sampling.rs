//! Randomness: seeded RNG streams, scalar distributions, Zipf popularity.
//!
//! Determinism rule: every random draw comes from a ChaCha8 stream derived
//! from `Scenario::seed`. Different concerns get *independent* streams
//! (arrivals, each session, each pool item), so that e.g. a router that makes
//! a session's request finish earlier does not shift the random numbers seen
//! by other sessions. That is what makes two routers comparable on exactly
//! the same workload.

use lab_types::Dist;
use rand_chacha::ChaCha8Rng;
use rand_core::{RngCore, SeedableRng};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

pub(crate) type Rng = ChaCha8Rng;

/// SplitMix64 finaliser: a cheap, well-mixed 64-bit hash.
pub(crate) fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Derive a seed for sub-stream (`stream`, `index`) of the scenario seed.
pub(crate) fn derive_seed(seed: u64, stream: u64, index: u64) -> u64 {
    mix64(mix64(mix64(seed) ^ stream.wrapping_mul(0xA24B_AED4_963E_E407)) ^ index)
}

/// Independent RNG stream for (`stream`, `index`).
pub(crate) fn rng_for(seed: u64, stream: u64, index: u64) -> Rng {
    let s = derive_seed(seed, stream, index);
    let mut bytes = [0u8; 32];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        chunk.copy_from_slice(&mix64(s ^ (i as u64 + 1)).to_le_bytes());
    }
    Rng::from_seed(bytes)
}

/// Stream ids (arbitrary distinct constants).
pub(crate) mod streams {
    pub const ARRIVALS: u64 = 1;
    pub const SESSION: u64 = 2;
    pub const SYSTEM_PROMPT: u64 = 3;
    pub const DOC: u64 = 4;
    pub const IMAGE: u64 = 5;
}

/// Uniform in [0, 1) with 53 bits of precision.
pub(crate) fn uniform01(rng: &mut Rng) -> f64 {
    (rng.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
}

/// Standard normal (Box-Muller).
fn standard_normal(rng: &mut Rng) -> f64 {
    let u1 = 1.0 - uniform01(rng); // (0, 1]
    let u2 = uniform01(rng);
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

/// Exponential with the given mean.
pub(crate) fn exponential(rng: &mut Rng, mean: f64) -> f64 {
    -mean * (1.0 - uniform01(rng)).ln()
}

pub(crate) fn sample(dist: &Dist, rng: &mut Rng) -> f64 {
    match *dist {
        Dist::Fixed { value } => value,
        Dist::Uniform { min, max } => min + (max - min) * uniform01(rng),
        Dist::LogNormal { median, sigma, min, max } => {
            let mut v = median * (sigma * standard_normal(rng)).exp();
            if let Some(lo) = min {
                v = v.max(lo);
            }
            if let Some(hi) = max {
                v = v.min(hi);
            }
            v
        }
        Dist::Exponential { mean } => exponential(rng, mean),
    }
}

/// Sample and round to a non-negative integer, at least `min`.
pub(crate) fn sample_count(dist: &Dist, rng: &mut Rng, min: u32) -> u32 {
    let v = sample(dist, rng).round();
    if v.is_finite() {
        (v.max(0.0).min(u32::MAX as f64) as u32).max(min)
    } else {
        min
    }
}

/// Check a distribution's parameters; `what` names it in the error.
pub(crate) fn validate_dist(dist: &Dist, what: &str, errs: &mut Vec<String>) {
    let finite = |x: f64| x.is_finite();
    match *dist {
        Dist::Fixed { value } => {
            if !finite(value) || value < 0.0 {
                errs.push(format!("{what}: fixed value must be a finite number >= 0 (got {value})"));
            }
        }
        Dist::Uniform { min, max } => {
            if !finite(min) || !finite(max) || min < 0.0 || max < min {
                errs.push(format!("{what}: uniform needs 0 <= min <= max (got min={min}, max={max})"));
            }
        }
        Dist::LogNormal { median, sigma, min, max } => {
            if !finite(median) || median <= 0.0 || !finite(sigma) || sigma < 0.0 {
                errs.push(format!("{what}: log_normal needs median > 0 and sigma >= 0 (got median={median}, sigma={sigma})"));
            }
            if let (Some(lo), Some(hi)) = (min, max) {
                if lo > hi {
                    errs.push(format!("{what}: log_normal min ({lo}) > max ({hi})"));
                }
            }
        }
        Dist::Exponential { mean } => {
            if !finite(mean) || mean < 0.0 {
                errs.push(format!("{what}: exponential needs mean >= 0 (got {mean})"));
            }
        }
    }
}

/// Draws item ranks `0..count` with probability proportional to
/// `1 / (rank + 1)^s` (Zipf). `s = 0` is uniform; `s ~ 1` is the classic
/// "a few items are very popular, most are rare" shape of real traffic.
#[derive(Debug, Clone)]
pub(crate) struct Zipf {
    cdf: Vec<f64>,
}

impl Zipf {
    pub fn new(count: u32, s: f64) -> Self {
        let mut cdf = Vec::with_capacity(count as usize);
        let mut acc = 0.0;
        for k in 0..count {
            acc += 1.0 / ((k + 1) as f64).powf(s);
            cdf.push(acc);
        }
        Self { cdf }
    }

    pub fn sample(&self, rng: &mut Rng) -> u32 {
        let total = *self.cdf.last().unwrap_or(&0.0);
        let x = uniform01(rng) * total;
        let i = self.cdf.partition_point(|&c| c <= x);
        i.min(self.cdf.len().saturating_sub(1)) as u32
    }
}

/// A trivial hasher for keys that are already well-distributed 64-bit values
/// (block hashes, ids): one multiply instead of SipHash. Only used for
/// lookups, never for iteration order, so determinism does not depend on it.
#[derive(Default, Clone, Copy)]
pub(crate) struct U64Hasher(u64);

impl Hasher for U64Hasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0 ^ x).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
    fn write_u32(&mut self, x: u32) {
        self.write_u64(x as u64)
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<U64Hasher>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_are_deterministic_and_independent() {
        let mut a = rng_for(1, streams::SESSION, 5);
        let mut b = rng_for(1, streams::SESSION, 5);
        let mut c = rng_for(1, streams::SESSION, 6);
        let va: Vec<u64> = (0..4).map(|_| a.next_u64()).collect();
        let vb: Vec<u64> = (0..4).map(|_| b.next_u64()).collect();
        let vc: Vec<u64> = (0..4).map(|_| c.next_u64()).collect();
        assert_eq!(va, vb);
        assert_ne!(va, vc);
    }

    #[test]
    fn dist_means() {
        let mut r = rng_for(7, 0, 0);
        let n = 20_000;
        let mean = |d: &Dist, r: &mut Rng| (0..n).map(|_| sample(d, r)).sum::<f64>() / n as f64;
        let m = mean(&Dist::Exponential { mean: 3.0 }, &mut r);
        assert!((m - 3.0).abs() < 0.15, "{m}");
        let m = mean(&Dist::Uniform { min: 10.0, max: 20.0 }, &mut r);
        assert!((m - 15.0).abs() < 0.2, "{m}");
        // Log-normal median check.
        let mut v: Vec<f64> = (0..n)
            .map(|_| sample(&Dist::LogNormal { median: 100.0, sigma: 0.5, min: None, max: None }, &mut r))
            .collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!((v[n / 2] - 100.0).abs() < 4.0, "{}", v[n / 2]);
    }

    #[test]
    fn zipf_is_skewed() {
        let z = Zipf::new(10, 1.0);
        let mut r = rng_for(3, 0, 0);
        let mut hist = [0u32; 10];
        for _ in 0..10_000 {
            hist[z.sample(&mut r) as usize] += 1;
        }
        assert!(hist[0] > hist[1] && hist[1] > hist[5] && hist[5] > 0);
        let u = Zipf::new(4, 0.0);
        let mut h = [0u32; 4];
        for _ in 0..8_000 {
            h[u.sample(&mut r) as usize] += 1;
        }
        assert!(h.iter().all(|&c| (1700..2300).contains(&c)), "{h:?}");
    }
}
