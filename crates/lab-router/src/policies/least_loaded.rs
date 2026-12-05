//! `least-loaded` -- the worker with the fewest requests this router has
//! in flight on it (Dynamo: "fewest active connections").
//!
//! Why count our own requests instead of reading `ctx.loads`? Load reports
//! are published periodically (every 100 ms by default), so between two
//! reports every request would see the same "least loaded" worker and pile
//! onto it. Our own count changes the instant we decide. (`ctx.loads` is
//! still useful -- e.g. queue lengths caused by other routers -- and is a
//! good thing to try in your own policy.)
//!
//! What it teaches: the bookkeeping every stateful router needs -- charge on
//! `route`, release on `PrefillDone` / `Finished` / `Failed` -- and its
//! blind spot: a request is a request, whatever its size or cache hit.

use crate::eligibility::{self, DisaggKnobs, Liveness};
use crate::explain;
use crate::params::{self, Knobs};
use crate::policies::InFlight;
use crate::rng::DetRng;
use crate::selector;
use lab_types::*;
use std::collections::BTreeMap;

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "least-loaded".into(),
        title: "Least loaded".into(),
        description: "The eligible worker with the fewest requests this router has in flight on it \
                      (ties broken at random)."
            .into(),
        params: DisaggKnobs::default().specs(),
    }
}

#[derive(Debug)]
pub struct LeastLoaded {
    knobs: DisaggKnobs,
    liveness: Liveness,
    in_flight: InFlight,
    rng: DetRng,
}

impl LeastLoaded {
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

impl Router for LeastLoaded {
    fn kind(&self) -> &str {
        "least-loaded"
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
        let counts: Vec<f64> = pool.workers.iter().map(|&w| self.in_flight.count(w) as f64).collect();
        let Some(sel) = selector::argmin(&counts, &mut self.rng) else {
            self.in_flight.rejected(req);
            return explain::reject_empty("least-loaded", stage, &pool);
        };
        let chosen = pool.workers[sel.index];
        // Record the decision now: the next request must already see it.
        self.in_flight.assigned(ctx.now, stage, req, chosen);
        let rows = pool
            .workers
            .iter()
            .zip(&counts)
            .map(|(&w, &c)| explain::row(w, 0, c, &[("active_requests", c)]))
            .collect();
        let ties = if sel.tied > 1 { format!(" ({}-way tie broken at random)", sel.tied) } else { String::new() };
        explain::assign("least-loaded", chosen, rows, format!("{} · fewest requests in flight{ties}", pool.why))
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
