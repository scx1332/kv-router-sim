//! `random` -- a uniformly random eligible worker.
//!
//! What it teaches: randomness balances load *on average* with no state at
//! all, but with n workers and n requests some worker typically gets several
//! (the max load grows like log n / log log n). Compare with `p2c`, which
//! adds one comparison and does dramatically better.

use crate::eligibility::{self, DisaggKnobs, Liveness};
use crate::explain;
use crate::params::{self, Knobs};
use crate::rng::DetRng;
use lab_types::*;
use std::collections::BTreeMap;

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "random".into(),
        title: "Random".into(),
        description: "A uniformly random eligible worker (seeded, so runs are reproducible).".into(),
        params: DisaggKnobs::default().specs(),
    }
}

#[derive(Debug)]
pub struct Random {
    knobs: DisaggKnobs,
    liveness: Liveness,
    rng: DetRng,
}

impl Random {
    pub fn new(seed: u64) -> Self {
        Self { knobs: DisaggKnobs::default(), liveness: Liveness::default(), rng: DetRng::new(seed) }
    }
}

impl Router for Random {
    fn kind(&self) -> &str {
        "random"
    }

    fn init(&mut self, cluster: &ClusterInfo) {
        self.liveness.init(cluster);
    }

    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        if self.liveness.len() != ctx.cluster.workers.len() {
            self.init(ctx.cluster);
        }
        let pool = eligibility::pool(stage, req, ctx.cluster, &self.liveness, &self.knobs, None);
        if pool.is_empty() {
            return explain::reject_empty("random", stage, &pool);
        }
        let n = pool.workers.len();
        let chosen = pool.workers[self.rng.below(n as u64) as usize];
        // No cost to speak of: every row costs 0 and has probability 1/n.
        let rows = pool.workers.iter().map(|&w| explain::row(w, 0, 0.0, &[])).collect();
        let rows = explain::with_probabilities(rows, Some(&vec![1.0 / n as f64; n]));
        explain::assign("random", chosen, rows, format!("{} · uniform random draw", pool.why))
    }

    fn on_event(&mut self, _now: SimTime, event: &RouterEvent) {
        if let RouterEvent::WorkerStatus { worker, alive } = event {
            self.liveness.set(*worker, *alive);
        }
    }

    fn params(&self) -> BTreeMap<String, f64> {
        params::to_map(&self.knobs)
    }

    fn set_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        params::set_checked(&mut self.knobs, name, value)
    }
}
