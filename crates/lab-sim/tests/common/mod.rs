//! Test helpers: tiny routers (lab-sim must not depend on lab-router) and
//! scenario builders.

#![allow(dead_code)]

use lab_sim::{parse_scenario_toml, Simulation};
use lab_types::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const S: u64 = US_PER_S;

/// Rotates through alive workers eligible for each stage; prefers dedicated
/// prefill workers for the prefill stage when there are any.
#[derive(Default)]
pub struct RoundRobin {
    next: [usize; 3],
}

pub fn eligible(stage: Stage, cluster: &ClusterInfo) -> Vec<WorkerId> {
    let has_prefill = cluster.workers_where(|w| w.role == WorkerRole::Prefill).next().is_some();
    cluster
        .workers_where(|w| match stage {
            Stage::Encode => w.role.can_encode(),
            Stage::Prefill => {
                if has_prefill {
                    w.role == WorkerRole::Prefill
                } else {
                    w.role.can_prefill()
                }
            }
            Stage::Decode => w.role.can_decode(),
        })
        .map(|w| w.id)
        .collect()
}

impl Router for RoundRobin {
    fn kind(&self) -> &str {
        "test-rr"
    }
    fn init(&mut self, _cluster: &ClusterInfo) {}
    fn route(&mut self, stage: Stage, _req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        let e = eligible(stage, ctx.cluster);
        if e.is_empty() {
            return RouteDecision::reject("no eligible worker");
        }
        let slot = &mut self.next[stage as usize];
        let w = e[*slot % e.len()];
        *slot += 1;
        RouteDecision::assign(w)
    }
    fn on_event(&mut self, _now: SimTime, _event: &RouterEvent) {}
}

/// Always the same worker per stage.
pub struct Fixed {
    pub encode: WorkerId,
    pub prefill: WorkerId,
    pub decode: WorkerId,
}

impl Router for Fixed {
    fn kind(&self) -> &str {
        "test-fixed"
    }
    fn init(&mut self, _cluster: &ClusterInfo) {}
    fn route(&mut self, stage: Stage, _req: &RouteRequest, _ctx: &RouteContext<'_>) -> RouteDecision {
        RouteDecision::assign(match stage {
            Stage::Encode => self.encode,
            Stage::Prefill => self.prefill,
            Stage::Decode => self.decode,
        })
    }
    fn on_event(&mut self, _now: SimTime, _event: &RouterEvent) {}
}

/// What a recording router observed.
#[derive(Default, Debug)]
pub struct Observed {
    /// The router's reconstruction of every worker's cache from KV events.
    pub kv: BTreeMap<WorkerId, BTreeSet<BlockHash>>,
    pub status: Vec<(WorkerId, bool)>,
    pub first_tokens: u64,
    pub finished: u64,
    pub failed: u64,
    pub prefill_done: u64,
    pub routed: u64,
    pub removed_events: u64,
    /// Max `now` seen in on_event / route (time must never go backwards).
    pub last_now: SimTime,
    pub time_went_backwards: bool,
    /// (request id, stage) for which a load newer than `now` was visible.
    pub saw_future_load: bool,
}

/// Wraps another router and records everything it is told.
pub struct Recorder<R: Router> {
    pub inner: R,
    pub obs: Arc<Mutex<Observed>>,
}

impl<R: Router> Recorder<R> {
    pub fn new(inner: R) -> (Self, Arc<Mutex<Observed>>) {
        let obs = Arc::new(Mutex::new(Observed::default()));
        (Self { inner, obs: obs.clone() }, obs)
    }
}

impl<R: Router> Router for Recorder<R> {
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn init(&mut self, cluster: &ClusterInfo) {
        self.inner.init(cluster)
    }
    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        {
            let mut o = self.obs.lock().unwrap();
            o.routed += 1;
            if ctx.now < o.last_now {
                o.time_went_backwards = true;
            }
            o.last_now = ctx.now;
            if ctx.loads.iter().any(|l| l.at_us > ctx.now) {
                o.saw_future_load = true;
            }
        }
        self.inner.route(stage, req, ctx)
    }
    fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        {
            let mut o = self.obs.lock().unwrap();
            if now < o.last_now {
                o.time_went_backwards = true;
            }
            o.last_now = now;
            match event {
                RouterEvent::Kv(KvEvent::Stored { worker, blocks, .. }) => {
                    o.kv.entry(*worker).or_default().extend(blocks.iter().copied());
                }
                RouterEvent::Kv(KvEvent::Removed { worker, blocks }) => {
                    o.removed_events += 1;
                    let set = o.kv.entry(*worker).or_default();
                    for b in blocks {
                        set.remove(b);
                    }
                }
                RouterEvent::Kv(KvEvent::Cleared { worker }) => {
                    o.kv.entry(*worker).or_default().clear();
                }
                RouterEvent::WorkerStatus { worker, alive } => o.status.push((*worker, *alive)),
                RouterEvent::FirstToken { .. } => o.first_tokens += 1,
                RouterEvent::Finished { .. } => o.finished += 1,
                RouterEvent::Failed { .. } => o.failed += 1,
                RouterEvent::PrefillDone { .. } => o.prefill_done += 1,
            }
        }
        self.inner.on_event(now, event)
    }
}

/// Compare the router's reconstructed view with the pools' ground truth.
pub fn assert_kv_view_matches(sim: &Simulation, obs: &Observed) {
    for w in &sim.cluster().workers {
        let truth: BTreeSet<BlockHash> = sim.worker_kv_blocks(w.id).into_iter().collect();
        let empty = BTreeSet::new();
        let seen = obs.kv.get(&w.id).unwrap_or(&empty);
        assert!(
            &truth == seen,
            "router's KV view of {} differs from the pool at t={}: pool {} blocks, router {} blocks, \
             only in pool {}, only in router {}",
            w.name,
            sim.now(),
            truth.len(),
            seen.len(),
            truth.difference(seen).count(),
            seen.difference(&truth).count()
        );
    }
}

pub fn scenarios_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scenarios")
}

pub fn load_preset(id: &str) -> Scenario {
    let path = scenarios_dir().join(format!("{id}.toml"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    parse_scenario_toml(&text).unwrap_or_else(|e| panic!("{id}: {e}"))
}

pub fn preset_ids() -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(scenarios_dir())
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "toml").then(|| p.file_stem().unwrap().to_string_lossy().to_string())
        })
        .collect();
    ids.sort();
    ids
}

/// A small, fully controlled scenario:
///
/// ```text
/// gw --(10 Gb/s, 100 us)-- sw --(bw_b, 100 us)-- a [rtx-4090]
///                             \--(bw_b, 100 us)-- b [rtx-4090]
/// ```
///
/// One class: a single system prompt of `sys` tokens, `user` user tokens,
/// `out` output tokens, one turn; constant arrivals at `rate` sessions/s,
/// `sessions` sessions. Workers: one aggregated on `a` (tests change it).
pub fn tiny(sys: u32, user: u32, out: u32, rate: f64, sessions: u64, bw_b: f64) -> Scenario {
    let text = format!(
        r#"
name = "tiny"
gateway = "gw"
seed = 1

[model]
name = "m"
weights_gb = 5.0
kv_bytes_per_token = 131072
max_context_tokens = 100000

[[nodes]]
name = "gw"
[[nodes]]
name = "sw"
kind = "switch"
[[nodes]]
name = "a"
gpus = ["rtx-4090"]
[[nodes]]
name = "b"
gpus = ["rtx-4090"]

[[links]]
a = "gw"
b = "sw"
bandwidth_gbps = 10.0
latency_us = 100
[[links]]
a = "sw"
b = "a"
bandwidth_gbps = {bw_b}
latency_us = 100
[[links]]
a = "sw"
b = "b"
bandwidth_gbps = {bw_b}
latency_us = 100

[[workers]]
node = "a"
role = "aggregated"

[workload]
arrival = {{ kind = "constant", rate = {rate} }}
max_sessions = {sessions}

[[workload.classes]]
name = "c"
system_prompts = {{ count = 1, tokens = {{ dist = "fixed", value = {sys} }} }}
turns = {{ dist = "fixed", value = 1 }}
user_tokens = {{ dist = "fixed", value = {user} }}
output_tokens = {{ dist = "fixed", value = {out} }}
think_time_s = {{ dist = "fixed", value = 1.0 }}

[router]
kind = "test"
"#
    );
    parse_scenario_toml(&text).unwrap()
}

/// Run until finished (or `limit_s`), checking invariants every `check_every_s`.
pub fn run_checked(sim: &mut Simulation, limit_s: u64) {
    let mut t = sim.now();
    while !sim.is_finished() && t < limit_s * S {
        t += S;
        sim.run_until(t);
        sim.check_invariants().unwrap_or_else(|e| panic!("t={t}: {e}"));
    }
}

pub fn records(sim: &Simulation) -> Vec<RequestRecord> {
    let mut v: Vec<RequestRecord> = sim.recent_records().cloned().collect();
    v.sort_by_key(|r| r.id);
    v
}
