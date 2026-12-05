//! Helpers for the engine x router integration tests.

#![allow(dead_code)]

pub mod net;

use lab_server::presets::{default_dir, Presets};
use lab_sim::Simulation;
use lab_types::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub const S: u64 = US_PER_S;

pub fn presets() -> Presets {
    let p = Presets::load(&default_dir("scenarios"));
    assert!(p.errors.is_empty(), "presets failed to load: {:?}", p.errors);
    p
}

pub fn preset(id: &str) -> Scenario {
    presets().get(id).unwrap_or_else(|| panic!("no preset {id}")).scenario.clone()
}

pub fn preset_ids() -> Vec<String> {
    presets().list.iter().map(|p| p.id.clone()).collect()
}

/// Every policy the router crate offers (including `template`).
pub fn all_kinds() -> Vec<String> {
    lab_router::descriptors().into_iter().map(|d| d.kind).collect()
}

pub fn config(kind: &str) -> RouterConfig {
    RouterConfig { kind: kind.to_string(), seed: 7, params: BTreeMap::new() }
}

pub fn build(kind: &str) -> Box<dyn Router> {
    lab_router::build_router(&config(kind)).unwrap()
}

/// A router the test can still reach after handing it to the engine, to
/// probe its books once the run is over.
#[derive(Clone)]
pub struct Shared(pub Arc<Mutex<Box<dyn Router>>>);

impl Shared {
    pub fn new(kind: &str) -> Self {
        Shared(Arc::new(Mutex::new(build(kind))))
    }
}

impl Router for Shared {
    fn kind(&self) -> &str {
        // The engine only uses this for display; a static name avoids holding
        // the lock across the borrow.
        "shared"
    }
    fn init(&mut self, cluster: &ClusterInfo) {
        self.0.lock().unwrap().init(cluster)
    }
    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        self.0.lock().unwrap().route(stage, req, ctx)
    }
    fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        self.0.lock().unwrap().on_event(now, event)
    }
    fn params(&self) -> BTreeMap<String, f64> {
        self.0.lock().unwrap().params()
    }
    fn set_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        self.0.lock().unwrap().set_param(name, value)
    }
}

/// After a run has drained, nothing should be charged anywhere in the
/// router's books: ask it to route a probe request for every stage the
/// cluster has and check that every `active_*` term of every candidate is 0.
pub fn assert_books_empty(shared: &Shared, sim: &Simulation, what: &str) {
    let busy: Vec<_> = active_terms(shared, sim).into_iter().filter(|t| t.3.abs() > 1e-9).collect();
    assert!(
        busy.is_empty(),
        "{what}: after the run drained the router still charges workers (books leak): {:?}",
        &busy[..busy.len().min(5)]
    );
}

/// `(stage, worker, term, value)` for every `active_*` term the router
/// reports when asked to route a probe request at each stage.
pub fn active_terms(shared: &Shared, sim: &Simulation) -> Vec<(Stage, WorkerId, String, f64)> {
    let mut out = Vec::new();
    let cluster = sim.cluster();
    let has = |f: fn(WorkerRole) -> bool| cluster.workers.iter().any(|w| w.alive && f(w.role));
    let mut stages = vec![Stage::Prefill];
    if has(|r| r.can_encode()) {
        stages.push(Stage::Encode);
    }
    let prefill_only = cluster.workers.iter().find(|w| w.alive && w.role == WorkerRole::Prefill).map(|w| w.id);
    if prefill_only.is_some() {
        stages.push(Stage::Decode);
    }
    let tokens: Vec<u32> = (0..100).map(|i| 4_000_000_000 - i).collect();
    for stage in stages {
        let req = RouteRequest {
            id: RequestId(u64::MAX - stage as u64),
            session: SessionId(u64::MAX),
            arrival_us: sim.now(),
            prompt_tokens: 100,
            block_hashes: kv::compute_block_hashes(&tokens, cluster.kv_block_size as usize).into(),
            image_ids: if stage == Stage::Encode { vec![u64::MAX].into() } else { Vec::new().into() },
            expected_output_tokens: None,
            encode_worker: None,
            prefill_worker: if stage == Stage::Decode { prefill_only } else { None },
        };
        let ctx = RouteContext { now: sim.now(), cluster, loads: sim.published_loads() };
        let d = shared.0.lock().unwrap().route(stage, &req, &ctx);
        // The probe was charged like any request; release it again.
        shared.0.lock().unwrap().on_event(sim.now(), &RouterEvent::Failed { request: req.id });
        let Some(explain) = d.explain else { continue };
        for c in &explain.candidates {
            for t in &c.terms {
                if t.name.starts_with("active_") {
                    out.push((stage, c.worker, t.name.clone(), t.value));
                }
            }
        }
    }
    out
}

/// A simulation advanced in 1 s steps with every check the tests rely on:
/// engine invariants, and every finished request seen through the event log.
pub struct Checked {
    pub sim: Simulation,
    pub completed: u64,
    /// Failed or rejected requests (from `Done` events).
    pub not_ok: Vec<RequestRecord>,
    pub what: String,
}

impl Checked {
    pub fn new(sim: Simulation, what: impl Into<String>) -> Self {
        Self { sim, completed: 0, not_ok: Vec::new(), what: what.into() }
    }

    fn drain(&mut self) {
        for e in self.sim.drain_events() {
            if let LogEvent::Done { record, .. } = e {
                if record.status == RequestStatus::Completed {
                    self.completed += 1;
                } else {
                    self.not_ok.push(record);
                }
            }
        }
    }

    /// Advance to `t`, checking invariants every simulated second.
    pub fn until(&mut self, t: SimTime) {
        while self.sim.now() < t {
            let next = (self.sim.now() + S).min(t);
            self.sim.run_until(next);
            if let Err(e) = self.sim.check_invariants() {
                panic!("{}: invariant broken at {:.1} s: {e}", self.what, self.sim.now() as f64 / 1e6);
            }
            self.drain();
        }
    }

    /// Run until the workload is done and drained (or `limit`).
    pub fn finish(&mut self, limit: SimTime) {
        while !self.sim.is_finished() && self.sim.now() < limit {
            let t = self.sim.now() + S;
            self.until(t);
        }
        assert!(self.sim.is_finished(), "{}: did not drain by {} s: {:?}", self.what, limit / S, self.sim.summary().totals);
    }

    /// Failures caused by the router choosing a dead / wrong-role / unknown
    /// worker -- these must never happen with the shipped routers.
    pub fn invalid_routing(&self) -> Vec<&RequestRecord> {
        self.not_ok.iter().filter(|r| r.error.as_deref().is_some_and(|e| e.contains("invalid routing"))).collect()
    }

    pub fn assert_no_invalid_routing(&self) {
        let bad = self.invalid_routing();
        assert!(bad.is_empty(), "{}: {} requests failed by invalid routing, e.g. {:?}", self.what, bad.len(), bad[0].error);
    }
}

/// Run `f` for every item on its own thread (the runs are independent); a
/// panic in any of them fails the test with its message.
pub fn par_each<T: Send + Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    std::thread::scope(|s| {
        let handles: Vec<_> = items.iter().map(|it| s.spawn(|| f(it))).collect();
        let mut first_err = None;
        for h in handles {
            if let Err(e) = h.join() {
                first_err.get_or_insert(e);
            }
        }
        if let Some(e) = first_err {
            std::panic::resume_unwind(e);
        }
    });
}
