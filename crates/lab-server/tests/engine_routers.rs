//! The engine (`lab-sim`) and the real routers (`lab-router`) together.
//!
//! Each crate was tested on its own: the engine with a trivial round-robin,
//! the routers against hand-built clusters. These tests run every preset
//! under every policy and check what neither side could check alone:
//! engine invariants under real routing, no request failed by an invalid
//! routing decision, the router's books empty once the cluster has drained,
//! hot swaps between every pair of policies, faults, and determinism of the
//! whole stack.

mod common;

use common::*;
use lab_sim::Simulation;
use lab_types::*;

/// Arrival window of most runs here (the presets default to 600 s; two
/// minutes covers many sessions while keeping the suite fast).
const ARRIVALS_S: f64 = 120.0;
const DRAIN_LIMIT: SimTime = 1_200 * S;

/// [`DRAIN_LIMIT`], or 600 s past the end of arrivals for a scenario whose
/// arrivals go on longer than the usual 600 s (`steady-chat`: an hour).
fn drain_limit(sc: &Scenario) -> SimTime {
    let after_arrivals = ((sc.duration_s.unwrap_or(0.0) + 600.0) * 1e6) as SimTime;
    DRAIN_LIMIT.max(after_arrivals)
}

fn scenario(id: &str, arrivals_s: f64) -> Scenario {
    let mut sc = preset(id);
    sc.duration_s = Some(arrivals_s);
    sc
}

fn combos() -> Vec<(String, String)> {
    let kinds = all_kinds();
    preset_ids().into_iter().flat_map(|p| kinds.iter().map(move |k| (p.clone(), k.clone()))).collect()
}

/// Every preset under every router: runs to completion with the engine's
/// invariants intact, every request completes (no faults are injected, so
/// nothing may fail or be rejected), and the router's books are empty at
/// the end (no leaked charges). The full preset duration, as the dashboard
/// runs it -- except `template`, which sends everything to one worker and
/// would need hours to drain a full-length rack run.
#[test]
fn every_preset_under_every_router() {
    par_each(&combos(), |(id, kind)| {
        let what = format!("{id} x {kind}");
        let shared = Shared::new(kind);
        let sc = if kind == "template" { scenario(id, ARRIVALS_S) } else { preset(id) };
        let limit = drain_limit(&sc);
        let sim = Simulation::new(sc, Box::new(shared.clone())).unwrap();
        let mut c = Checked::new(sim, &what);
        c.finish(limit);
        let s = c.sim.summary();
        assert!(c.not_ok.is_empty(), "{what}: {} failed/rejected, e.g. {:?}", c.not_ok.len(), c.not_ok[0].error);
        assert_eq!(c.completed, s.totals.completed, "{what}: every completion is logged once");
        assert!(s.totals.completed > 100, "{what}: only {} completed", s.totals.completed);
        assert_eq!(s.totals.arrived, s.totals.completed, "{what}");
        assert_books_empty(&shared, &c.sim, &what);
    });
}

/// The leak probe is not vacuous: mid-run, the stateful routers do report
/// charges through it.
#[test]
fn books_probe_sees_load_mid_run() {
    for kind in ["kv", "kv-plus", "least-loaded", "p2c"] {
        let shared = Shared::new(kind);
        let mut sim = Simulation::new(scenario("burst-overload", 200.0), Box::new(shared.clone())).unwrap();
        sim.run_until(110 * S); // inside a burst
        let terms = active_terms(&shared, &sim);
        assert!(terms.iter().any(|t| t.3 > 0.0), "{kind}: the probe should see in-flight work: {terms:?}");
    }
}

/// A walk through the complete directed graph on `n` nodes that uses every
/// edge (ordered pair, no self-loops) exactly once (Hierholzer).
fn every_ordered_pair_walk(n: usize) -> Vec<usize> {
    let mut next = vec![0usize; n];
    let mut stack = vec![0usize];
    let mut circuit = Vec::new();
    while let Some(&v) = stack.last() {
        let mut found = None;
        while next[v] < n {
            let u = next[v];
            next[v] += 1;
            if u != v {
                found = Some(u);
                break;
            }
        }
        match found {
            Some(u) => stack.push(u),
            None => circuit.push(stack.pop().expect("non-empty")),
        }
    }
    circuit.reverse();
    circuit
}

/// Hot-swapping mid-run from every policy to every other one: the new
/// router is primed with the caches, inherits requests it never routed
/// (their `FirstToken`/`Finished` reach it), and must still never route
/// invalidly nor leak.
#[test]
fn hot_swap_between_every_pair_of_routers() {
    let kinds = all_kinds();
    let walk = every_ordered_pair_walk(kinds.len());
    let mut pairs: Vec<(usize, usize)> = walk.windows(2).map(|w| (w[0], w[1])).collect();
    pairs.sort();
    pairs.dedup();
    assert_eq!(pairs.len(), kinds.len() * (kinds.len() - 1), "the walk covers every ordered pair");

    let swap_every = 4 * S;
    let arrivals = (walk.len() as u64 * swap_every / S + 20) as f64;
    par_each(&preset_ids(), |id| {
        let what = format!("{id} hot swaps");
        let sim = Simulation::new(scenario(id, arrivals), build(&kinds[walk[0]])).unwrap();
        let mut c = Checked::new(sim, &what);
        let mut last = None;
        for (i, &k) in walk.iter().enumerate().skip(1) {
            c.until(i as u64 * swap_every);
            let shared = Shared::new(&kinds[k]);
            c.sim.set_router(Box::new(shared.clone()));
            last = Some((k, shared));
        }
        c.finish(DRAIN_LIMIT);
        assert!(c.not_ok.is_empty(), "{what}: {} failed/rejected, e.g. {:?}", c.not_ok.len(), c.not_ok[0].error);
        assert!(c.completed > 200, "{what}: {}", c.completed);
        let (k, shared) = last.expect("at least one swap");
        assert_books_empty(&shared, &c.sim, &format!("{what}, final router {}", kinds[k]));
    });
}

/// Workers to kill: the first of each role that has a spare, so every stage
/// keeps at least one live worker.
fn victims(cluster: &ClusterInfo) -> Vec<WorkerId> {
    let mut out = Vec::new();
    for role in [WorkerRole::Encode, WorkerRole::Prefill, WorkerRole::Decode, WorkerRole::Aggregated] {
        let of_role: Vec<_> = cluster.workers.iter().filter(|w| w.role == role).collect();
        if of_role.len() >= 2 {
            out.push(of_role[0].id);
        }
    }
    out
}

fn is_fault_error(r: &RequestRecord) -> bool {
    r.status == RequestStatus::Failed && r.error.as_deref().is_some_and(|e| e.contains("failed") || e.contains("died"))
}

/// Under every router: kill one worker of each role, degrade every link,
/// revive, restore. Only requests caught on a dying worker may fail; nothing
/// is routed to a dead worker; revived workers get work again; transfers on
/// degraded links complete; the books are empty at the end.
#[test]
fn faults_under_every_router() {
    par_each(&combos(), |(id, kind)| {
        let what = format!("{id} x {kind} with faults");
        let shared = Shared::new(kind);
        let sim = Simulation::new(scenario(id, ARRIVALS_S), Box::new(shared.clone())).unwrap();
        let mut c = Checked::new(sim, &what);
        let victims = victims(c.sim.cluster());
        assert!(!victims.is_empty(), "{what}: nothing to kill");
        let links: Vec<LinkInfo> = c.sim.cluster().links.clone();

        // "Work" = requests finished there + prompt tokens prefilled there
        // (a prefill-only worker never *finishes* a request).
        let work = |sim: &Simulation| -> Vec<u64> {
            sim.summary().workers.iter().map(|w| w.completed + w.prefill_tokens).collect()
        };
        c.until(20 * S);
        let before_kill = work(&c.sim);
        for &w in &victims {
            c.sim.set_worker_alive(w, false).unwrap();
        }
        c.until(40 * S);
        for l in &links {
            c.sim.set_link(l.id, Some(l.bandwidth_gbps / 10.0), Some(l.latency_us * 4)).unwrap();
        }
        c.until(70 * S);
        let before = work(&c.sim);
        for &w in &victims {
            c.sim.set_worker_alive(w, true).unwrap();
        }
        c.until(90 * S);
        for l in &links {
            c.sim.set_link(l.id, Some(l.bandwidth_gbps), Some(l.latency_us)).unwrap();
        }
        c.finish(DRAIN_LIMIT);

        c.assert_no_invalid_routing();
        let unexpected: Vec<_> = c.not_ok.iter().filter(|r| !is_fault_error(r)).collect();
        assert!(unexpected.is_empty(), "{what}: unexpected failures, e.g. {:?}", unexpected[0]);
        let after = work(&c.sim);
        for &w in &victims {
            // A policy may legitimately never use a worker (kv-plus leaves a
            // slow card idle at low load); one that used it must again.
            if before_kill[w.index()] > 0 {
                assert!(after[w.index()] > before[w.index()], "{what}: revived worker {w} got no work");
            }
        }
        assert!(c.completed > 100, "{what}: {}", c.completed);
        assert_books_empty(&shared, &c.sim, &what);
    });
}

/// Kill every worker: arrivals are *rejected* by the router (no candidate),
/// never sent to a dead worker; after a revive the cluster serves again.
#[test]
fn killing_every_worker_rejects_cleanly() {
    par_each(&combos(), |(id, kind)| {
        let what = format!("{id} x {kind}, everything dead");
        let shared = Shared::new(kind);
        let sim = Simulation::new(scenario(id, 60.0), Box::new(shared.clone())).unwrap();
        let mut c = Checked::new(sim, &what);
        let n = c.sim.cluster().workers.len();
        c.until(10 * S);
        for w in 0..n {
            c.sim.set_worker_alive(WorkerId(w as u32), false).unwrap();
        }
        c.until(20 * S);
        let rejected = c.not_ok.iter().filter(|r| r.status == RequestStatus::Rejected).count();
        assert!(rejected > 0, "{what}: arrivals while everything is dead must be rejected");
        let done_before = c.completed;
        for w in 0..n {
            c.sim.set_worker_alive(WorkerId(w as u32), true).unwrap();
        }
        c.finish(DRAIN_LIMIT);
        c.assert_no_invalid_routing();
        assert!(c.completed > done_before + 20, "{what}: the revived cluster serves again");
        assert!(c.not_ok.iter().all(|r| r.status == RequestStatus::Rejected || is_fault_error(r)), "{what}");
        assert_books_empty(&shared, &c.sim, &what);
    });
}

/// Same scenario, seed, router and live changes at the same simulated
/// times = the same run, bit for bit; another seed differs.
#[test]
fn whole_stack_is_deterministic() {
    let kinds = ["random", "p2c", "session-affinity", "kv", "kv-plus"];
    let cases: Vec<(String, &str)> = preset_ids().into_iter().flat_map(|p| kinds.iter().map(move |k| (p.clone(), *k))).collect();
    par_each(&cases, |(id, kind)| {
        let run = |seed: u64| {
            let mut sc = scenario(id, 90.0);
            sc.seed = seed;
            let mut cfg = config(kind);
            if *kind == "kv" {
                cfg.params.insert("router_temperature".into(), 0.3); // exercise the RNG
            }
            let mut sim = Simulation::new(sc, lab_router::build_router(&cfg).unwrap()).unwrap();
            sim.run_until(30 * S);
            sim.set_router(build("kv"));
            sim.run_until(45 * S);
            sim.set_worker_alive(WorkerId(0), false).unwrap();
            sim.set_arrival_scale(1.5);
            sim.run_until(60 * S);
            sim.set_worker_alive(WorkerId(0), true).unwrap();
            sim.set_router(lab_router::build_router(&cfg).unwrap());
            sim.run_until(400 * S);
            let recs: Vec<RequestRecord> = sim.recent_records().cloned().collect();
            (sim.summary(), sim.metrics().to_vec(), recs)
        };
        let seed = preset(id).seed;
        let a = run(seed);
        let b = run(seed);
        assert_eq!(a.0, b.0, "{id} x {kind}: summary differs between identical runs");
        assert_eq!(a.1, b.1, "{id} x {kind}: metrics differ");
        assert_eq!(a.2, b.2, "{id} x {kind}: records differ");
        let c = run(seed + 1);
        assert_ne!(a.0, c.0, "{id} x {kind}: another seed should give another run");
    });
}

/// `headless::compare` (threads) gives exactly what sequential runs give.
#[test]
fn parallel_compare_equals_sequential_runs() {
    let sc = preset("homelab-3pc");
    let routers: Vec<RouterConfig> = ["round-robin", "kv", "p2c"].iter().map(|k| config(k)).collect();
    let opts = lab_server::headless::RunOptions { duration_s: Some(60.0), seed: None, wall_budget: None };
    let par = lab_server::headless::compare(&sc, &routers, &opts).unwrap();
    for (r, got) in routers.iter().zip(&par) {
        let prepared = lab_server::headless::prepare(&sc, &opts).unwrap();
        let want = lab_server::headless::run(prepared, r, None).unwrap();
        assert_eq!(&want, got, "{}", r.kind);
        assert_eq!(got.router.kind, r.kind);
    }
}
