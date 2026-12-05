//! The non-KV policies, simplest first. Each file is self-contained and
//! commented as a worked example; `template.rs` is the one to copy.

pub mod least_loaded;
pub mod p2c;
pub mod random;
pub mod round_robin;
pub mod session_affinity;
pub mod template;

use crate::eligibility::DisaggKnobs;
use crate::ledger::{ActiveSequences, LegLoad};
use crate::params::Knobs;
use lab_types::*;

/// Policies whose only knobs are the shared disaggregation ones.
impl Knobs for DisaggKnobs {
    fn specs(&self) -> Vec<ParamSpec> {
        DisaggKnobs::specs()
    }
    fn get(&self, name: &str) -> Option<f64> {
        DisaggKnobs::get(self, name)
    }
    fn store(&mut self, name: &str, value: f64) -> bool {
        DisaggKnobs::store(self, name, value)
    }
}

/// "Requests this router currently has in flight on each worker" -- the
/// load measure of `least-loaded`, `p2c` and `session-affinity` (Dynamo:
/// "fewest active connections").
///
/// It is the KV router's ledger with only its request-count column in use,
/// and the same release rules: a request stops counting against
/// * its encode worker when it is routed to prefill (encoding is over),
/// * a prefill-only worker at `PrefillDone`,
/// * every worker at `Finished` / `Failed` / rejection,
/// * and after 300 s without news (safety expiry).
#[derive(Debug, Default)]
pub struct InFlight {
    ledger: ActiveSequences,
    roles: Vec<WorkerRole>,
}

impl InFlight {
    pub fn init(&mut self, cluster: &ClusterInfo) {
        self.ledger.resize(cluster.workers.len(), cluster.kv_block_size);
        self.roles = cluster.workers.iter().map(|w| w.role).collect();
        for w in cluster.workers.iter().filter(|w| !w.alive) {
            self.ledger.drop_worker(w.id);
        }
    }

    pub fn len(&self) -> usize {
        self.roles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roles.is_empty()
    }

    /// Call at the start of every `route`.
    pub fn before_route(&mut self, now: SimTime, stage: Stage, req: &RouteRequest) {
        self.ledger.expire(now);
        if stage == Stage::Prefill {
            self.ledger.release_stage(now, req.id, Stage::Encode);
        }
    }

    pub fn assigned(&mut self, now: SimTime, stage: Stage, req: &RouteRequest, worker: WorkerId) {
        self.ledger.assign(now, req, stage, worker, LegLoad::default());
    }

    pub fn rejected(&mut self, req: &RouteRequest) {
        self.ledger.finish(req.id);
    }

    pub fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        self.ledger.expire(now);
        match event {
            RouterEvent::PrefillDone { request, worker } => {
                if !self.roles.get(worker.index()).is_some_and(|r| r.can_decode()) {
                    self.ledger.release_stage(now, *request, Stage::Prefill);
                }
            }
            RouterEvent::FirstToken { request, .. } => self.ledger.prefill_complete(now, *request),
            RouterEvent::Finished { request, .. } | RouterEvent::Failed { request } => self.ledger.finish(*request),
            RouterEvent::WorkerStatus { worker, .. } => self.ledger.drop_worker(*worker),
            RouterEvent::Kv(_) => {}
        }
    }

    pub fn count(&self, worker: WorkerId) -> u32 {
        self.ledger.active_requests(worker)
    }

    pub fn ledger(&self) -> &ActiveSequences {
        &self.ledger
    }
}
