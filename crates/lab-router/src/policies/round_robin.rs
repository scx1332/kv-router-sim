//! `round-robin` -- take turns. Dynamo's default policy.
//!
//! Each stage keeps its own rotation (encode workers, prefill workers and
//! decode workers take turns independently). The rotation remembers the
//! *id* last chosen rather than a position, so a worker dying or reviving
//! does not make anyone skip or repeat a turn.
//!
//! What it teaches: perfect fairness in *count* is not fairness in *work*.
//! A 50-token chat and a 20 000-token RAG prompt each count as one turn, and
//! a cached prefix on worker 3 is ignored when it is worker 5's turn.

use crate::eligibility::{self, stage_index, DisaggKnobs, Liveness};
use crate::explain;
use crate::params::{self, Knobs};
use lab_types::*;
use std::collections::BTreeMap;

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "round-robin".into(),
        title: "Round robin".into(),
        description: "Eligible workers take turns, per stage, regardless of load or cache. \
                      Dynamo's default."
            .into(),
        params: DisaggKnobs::default().specs(),
    }
}

#[derive(Debug, Default)]
pub struct RoundRobin {
    knobs: DisaggKnobs,
    liveness: Liveness,
    /// Last worker chosen, per stage.
    last: [Option<WorkerId>; 3],
}

impl RoundRobin {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Router for RoundRobin {
    fn kind(&self) -> &str {
        "round-robin"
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
            return explain::reject_empty("round-robin", stage, &pool);
        }
        let n = pool.workers.len();
        // Next in line: the first eligible id after the last one chosen.
        let start = match self.last[stage_index(stage)] {
            Some(last) => pool.workers.iter().position(|&w| w > last).unwrap_or(0),
            None => 0,
        };
        let chosen = pool.workers[start];
        self.last[stage_index(stage)] = Some(chosen);
        let rows = pool
            .workers
            .iter()
            .enumerate()
            .map(|(i, &w)| {
                let turns = ((i + n - start) % n) as f64;
                explain::row(w, 0, turns, &[("turns_until_due", turns)])
            })
            .collect();
        explain::assign("round-robin", chosen, rows, format!("{} · next in rotation", pool.why))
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
