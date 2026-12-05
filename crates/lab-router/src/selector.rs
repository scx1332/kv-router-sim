//! Turning per-candidate costs into one choice.
//!
//! Mirrors Dynamo's reference picker
//! (`lib/router/worker-selection/src/reference_picker.rs` on Dynamo's main
//! branch at the time of writing):
//!
//! * `temperature == 0`: the lowest cost wins; ties are broken uniformly at
//!   random (a reservoir draw, so no tie list is needed). Random ties matter:
//!   with "lowest id wins", an idle cluster would send every first request to
//!   worker 0.
//! * `temperature > 0`: softmax sampling. Costs are first normalised to
//!   `[0, 1]` by `(cost - min) / (max - min)`, then `p_i ∝ exp(-norm_i / T)`.
//!   Normalising makes `T` scale-free: `T = 0.1` means the same thing whether
//!   costs are 5 blocks apart or 5000. If every cost is equal the
//!   distribution is uniform.
//!
//! Candidates must be offered in a fixed order (ascending worker id) so that
//! a seeded RNG replays the same choices.

use crate::rng::DetRng;

/// The outcome of a selection over `costs[0..n]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    /// Index into the `costs` slice.
    pub index: usize,
    /// Selection probability of every candidate (softmax only).
    pub probabilities: Option<Vec<f64>>,
    /// How many candidates shared the minimum cost (argmin only; 1 = no tie).
    pub tied: usize,
}

/// A NaN cost (a bug upstream, e.g. a 0 tokens/s card) must not win or
/// poison the softmax: treat it as "infinitely expensive".
fn sane(c: f64) -> f64 {
    if c.is_nan() {
        f64::INFINITY
    } else {
        c
    }
}

/// Lowest cost, uniformly random among ties. `None` only for an empty slice.
pub fn argmin(costs: &[f64], rng: &mut DetRng) -> Option<Selection> {
    let mut best: Option<usize> = None;
    let mut best_cost = f64::INFINITY;
    let mut tied = 0usize;
    for (i, &c) in costs.iter().enumerate() {
        let c = sane(c);
        if best.is_none() || c < best_cost {
            best = Some(i);
            best_cost = c;
            tied = 1;
        } else if c == best_cost {
            tied += 1;
            // Reservoir sampling: the k-th tied candidate replaces the
            // current pick with probability 1/k, so each of the k ends up
            // chosen with probability 1/k.
            if rng.below(tied as u64) == 0 {
                best = Some(i);
            }
        }
    }
    best.map(|index| Selection { index, probabilities: None, tied })
}

/// Softmax probabilities over normalised costs (see module docs).
pub fn softmax_probabilities(costs: &[f64], temperature: f64) -> Vec<f64> {
    let n = costs.len();
    if n == 0 {
        return Vec::new();
    }
    let finite = || costs.iter().map(|&c| sane(c)).filter(|c| c.is_finite());
    let min = finite().fold(f64::INFINITY, f64::min);
    let max = finite().fold(f64::NEG_INFINITY, f64::max);
    if !min.is_finite() {
        // Every cost is infinite: nothing to prefer.
        return vec![1.0 / n as f64; n];
    }
    let range = max - min;
    let t = temperature.max(1e-12);
    let mut p: Vec<f64> = costs
        .iter()
        .map(|&c| {
            let c = sane(c);
            if !c.is_finite() {
                0.0
            } else if range <= 0.0 {
                1.0
            } else {
                // The cheapest candidate has logit 0, the rest negative:
                // exp never overflows.
                (-((c - min) / range) / t).exp()
            }
        })
        .collect();
    let sum: f64 = p.iter().sum();
    for x in &mut p {
        *x /= sum;
    }
    p
}

/// Sample from the softmax distribution.
pub fn softmax_sample(costs: &[f64], temperature: f64, rng: &mut DetRng) -> Option<Selection> {
    if costs.is_empty() {
        return None;
    }
    let p = softmax_probabilities(costs, temperature);
    let u = rng.unit_f64();
    let mut cumulative = 0.0;
    let mut index = None;
    for (i, &pi) in p.iter().enumerate() {
        cumulative += pi;
        if u < cumulative {
            index = Some(i);
            break;
        }
    }
    // Rounding can leave `cumulative` a hair below 1: fall back to the last
    // candidate that had any probability.
    let index = index.or_else(|| p.iter().rposition(|&pi| pi > 0.0)).unwrap_or(0);
    Some(Selection { index, probabilities: Some(p), tied: 1 })
}

/// Dispatch on temperature, as Dynamo does.
pub fn select(costs: &[f64], temperature: f64, rng: &mut DetRng) -> Option<Selection> {
    if temperature > 0.0 {
        softmax_sample(costs, temperature, rng)
    } else {
        argmin(costs, rng)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argmin_picks_lowest_and_breaks_ties_uniformly() {
        let mut rng = DetRng::new(7);
        assert_eq!(argmin(&[3.0, 1.0, 2.0], &mut rng).unwrap().index, 1);
        assert!(argmin(&[], &mut rng).is_none());
        let mut counts = [0u32; 4];
        for _ in 0..40_000 {
            let s = argmin(&[1.0, 5.0, 1.0, 1.0], &mut rng).unwrap();
            assert_eq!(s.tied, 3);
            counts[s.index] += 1;
        }
        assert_eq!(counts[1], 0);
        for i in [0, 2, 3] {
            assert!((12_500..14_200).contains(&counts[i]), "{counts:?}");
        }
    }

    #[test]
    fn nan_never_wins() {
        let mut rng = DetRng::new(1);
        assert_eq!(argmin(&[f64::NAN, 2.0], &mut rng).unwrap().index, 1);
        let p = softmax_probabilities(&[f64::NAN, 2.0, 3.0], 1.0);
        assert_eq!(p[0], 0.0);
        assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn softmax_probabilities_sum_to_one_and_follow_temperature() {
        let costs = [10.0, 20.0, 30.0, 40.0];
        for t in [0.01, 0.1, 1.0, 10.0, 1000.0] {
            let p = softmax_probabilities(&costs, t);
            assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
            assert!(p.windows(2).all(|w| w[0] >= w[1]), "cheaper must be likelier");
        }
        // Cold: essentially argmin. Hot: essentially uniform.
        assert!(softmax_probabilities(&costs, 0.01)[0] > 0.999_99);
        let hot = softmax_probabilities(&costs, 1000.0);
        assert!(hot.iter().all(|&x| (x - 0.25).abs() < 1e-3), "{hot:?}");
        // Hand-computed at T = 1: norm = [0, 1/3, 2/3, 1], p ∝ exp(-norm).
        let w: Vec<f64> = [0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0].iter().map(|x: &f64| (-x).exp()).collect();
        let s: f64 = w.iter().sum();
        let p = softmax_probabilities(&costs, 1.0);
        for i in 0..4 {
            assert!((p[i] - w[i] / s).abs() < 1e-12);
        }
        // Scale-free: multiplying every cost by 100 changes nothing.
        let scaled: Vec<f64> = costs.iter().map(|c| c * 100.0).collect();
        assert_eq!(softmax_probabilities(&scaled, 1.0), p);
        // All equal: uniform.
        assert_eq!(softmax_probabilities(&[5.0, 5.0], 0.5), vec![0.5, 0.5]);
    }

    #[test]
    fn softmax_sampling_matches_probabilities() {
        let costs = [0.0, 1.0, 2.0];
        let p = softmax_probabilities(&costs, 0.5);
        let mut rng = DetRng::new(11);
        let mut counts = [0f64; 3];
        let n = 60_000;
        for _ in 0..n {
            counts[softmax_sample(&costs, 0.5, &mut rng).unwrap().index] += 1.0;
        }
        for i in 0..3 {
            assert!((counts[i] / n as f64 - p[i]).abs() < 0.01, "{counts:?} vs {p:?}");
        }
    }

    #[test]
    fn select_dispatches_on_temperature() {
        let mut rng = DetRng::new(3);
        assert!(select(&[1.0, 2.0], 0.0, &mut rng).unwrap().probabilities.is_none());
        assert!(select(&[1.0, 2.0], 0.5, &mut rng).unwrap().probabilities.is_some());
    }
}
