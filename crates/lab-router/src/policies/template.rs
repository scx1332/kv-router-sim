//! `template` -- the smallest router that is correct. Copy this file to
//! start your own (see the crate README, "Write your own router").
//!
//! Policy: send every stage to the *first* eligible worker. That is a
//! terrible policy (one worker gets everything), but it shows the whole
//! contract with nothing in the way.

use crate::eligibility::{self, DisaggKnobs, Liveness};
use crate::explain;
use lab_types::*;

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "template".into(),
        title: "Template (first eligible)".into(),
        description: "A deliberately minimal skeleton: always the first eligible worker. Copy \
                      src/policies/template.rs to start your own router."
            .into(),
        // No knobs. To add one, see `least_loaded.rs`: a knob struct that
        // implements `params::Knobs`, plus `params()` / `set_param()`.
        params: Vec::new(),
    }
}

/// Router state. Keep it small: everything here must be correct no matter
/// in which order the engine calls you.
#[derive(Debug, Default)]
pub struct Template {
    /// Which workers are up, from `init` and `WorkerStatus` events. (The
    /// engine's `ClusterInfo` says so too; we track it ourselves because a
    /// router should never send work to a worker it was told is dead.)
    liveness: Liveness,
}

impl Template {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Router for Template {
    fn kind(&self) -> &str {
        "template"
    }

    /// Called once before anything else, and again if the cluster changes.
    /// Size your per-worker state here.
    fn init(&mut self, cluster: &ClusterInfo) {
        self.liveness.init(cluster);
    }

    /// Called for each stage of each request: `Encode` (only VLM requests in
    /// clusters with encode workers), `Prefill` (every request), `Decode`
    /// (only when the prefill worker cannot decode). Must return a worker
    /// that is alive and allowed to do the stage, or a rejection.
    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        // Who may do this stage? The shared rules handle roles, liveness and
        // disaggregation (classic flow: knobs at their defaults).
        let pool = eligibility::pool(stage, req, ctx.cluster, &self.liveness, &DisaggKnobs::default(), None);

        // Nobody: reject with a reason the dashboard can show.
        if pool.is_empty() {
            return explain::reject_empty("template", stage, &pool);
        }

        // The policy. Pools are sorted by worker id, so this is the lowest id.
        let chosen = pool.workers[0];

        // Explain: one row per candidate. Here the "cost" is just the rank.
        let rows = pool
            .workers
            .iter()
            .enumerate()
            .map(|(rank, &w)| explain::row(w, 0, rank as f64, &[("eligible_rank", rank as f64)]))
            .collect();
        explain::assign("template", chosen, rows, format!("{} · first eligible worker", pool.why))
        // A stateful router would now record the decision (the engine sends
        // no separate "dispatched" event) -- see `least_loaded.rs`.
    }

    /// Everything the router observes: KV cache changes, request progress,
    /// worker deaths. A stateful router must release what it recorded in
    /// `route` on `Finished` *and* `Failed` -- or it leaks.
    fn on_event(&mut self, _now: SimTime, event: &RouterEvent) {
        if let RouterEvent::WorkerStatus { worker, alive } = event {
            self.liveness.set(*worker, *alive);
        }
    }
}
