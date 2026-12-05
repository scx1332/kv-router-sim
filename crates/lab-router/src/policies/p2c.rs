//! `p2c` -- power of two choices: sample two eligible workers at random,
//! keep the one with fewer requests in flight.
//!
//! What it teaches: one extra comparison turns random's `log n / log log n`
//! worst-case load into `log log n` (Mitzenmacher). It also avoids the herd
//! behaviour of a strict least-loaded rule when many routers share stale
//! load information, because two routers rarely sample the same pair.
//!
//! The explain table shows each worker's exact chance of being picked under
//! this rule: a pair `{a, b}` is sampled with probability `1 / C(n, 2)` and
//! the less loaded of the two wins (a tie is a coin flip).

use crate::eligibility::{self, DisaggKnobs, Liveness};
use crate::explain;
use crate::params::{self, Knobs};
use crate::policies::InFlight;
use crate::rng::DetRng;
use lab_types::*;
use std::collections::BTreeMap;

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "p2c".into(),
        title: "Power of two choices".into(),
        description: "Sample two eligible workers at random; the one with fewer requests in flight wins."
            .into(),
        params: DisaggKnobs::default().specs(),
    }
}

/// Exact selection probabilities of p2c for these loads.
pub fn p2c_probabilities(loads: &[f64]) -> Vec<f64> {
    let n = loads.len();
    if n <= 1 {
        return vec![1.0; n];
    }
    let mut sorted = loads.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pairs = (n * (n - 1) / 2) as f64;
    loads
        .iter()
        .map(|&l| {
            let below_or_equal = sorted.partition_point(|&x| x <= l);
            let below = sorted.partition_point(|&x| x < l);
            let heavier = (n - below_or_equal) as f64;
            let equal_others = (below_or_equal - below - 1) as f64;
            (heavier + 0.5 * equal_others) / pairs
        })
        .collect()
}

#[derive(Debug)]
pub struct P2c {
    knobs: DisaggKnobs,
    liveness: Liveness,
    in_flight: InFlight,
    rng: DetRng,
}

impl P2c {
    pub fn new(seed: u64) -> Self {
        Self {
            knobs: DisaggKnobs::default(),
            liveness: Liveness::default(),
            in_flight: InFlight::default(),
            rng: DetRng::new(seed),
        }
    }

    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }
}

impl Router for P2c {
    fn kind(&self) -> &str {
        "p2c"
    }

    fn init(&mut self, cluster: &ClusterInfo) {
        self.liveness.init(cluster);
        self.in_flight.init(cluster);
    }

    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        if self.liveness.len() != ctx.cluster.workers.len() {
            self.init(ctx.cluster);
        }
        self.in_flight.before_route(ctx.now, stage, req);
        let pool = eligibility::pool(stage, req, ctx.cluster, &self.liveness, &self.knobs, None);
        if pool.is_empty() {
            self.in_flight.rejected(req);
            return explain::reject_empty("p2c", stage, &pool);
        }
        let n = pool.workers.len();
        let loads: Vec<f64> = pool.workers.iter().map(|&w| self.in_flight.count(w) as f64).collect();
        let (pick, note) = if n == 1 {
            (0, "only one eligible worker".to_string())
        } else {
            // Two distinct indices, uniformly.
            let a = self.rng.below(n as u64) as usize;
            let mut b = self.rng.below(n as u64 - 1) as usize;
            if b >= a {
                b += 1;
            }
            let pick = match loads[a].total_cmp(&loads[b]) {
                std::cmp::Ordering::Less => a,
                std::cmp::Ordering::Greater => b,
                std::cmp::Ordering::Equal => [a, b][self.rng.below(2) as usize],
            };
            let note = format!(
                "sampled {} ({} in flight) and {} ({} in flight); fewer wins",
                pool.workers[a], loads[a], pool.workers[b], loads[b]
            );
            (pick, note)
        };
        let chosen = pool.workers[pick];
        self.in_flight.assigned(ctx.now, stage, req, chosen);
        let rows = pool
            .workers
            .iter()
            .zip(&loads)
            .map(|(&w, &c)| explain::row(w, 0, c, &[("active_requests", c)]))
            .collect();
        let rows = explain::with_probabilities(rows, Some(&p2c_probabilities(&loads)));
        explain::assign("p2c", chosen, rows, format!("{} · {note}", pool.why))
    }

    fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        if let RouterEvent::WorkerStatus { worker, alive } = event {
            self.liveness.set(*worker, *alive);
        }
        self.in_flight.on_event(now, event);
    }

    fn params(&self) -> BTreeMap<String, f64> {
        params::to_map(&self.knobs)
    }

    fn set_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        params::set_checked(&mut self.knobs, name, value)
    }
}
