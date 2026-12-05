//! Preset scenarios, determinism, lifecycle of a run.

mod common;

use common::*;
use lab_sim::{build_cluster, Simulation};
use lab_types::*;

const ROUTER_KINDS: [&str; 7] = ["round-robin", "random", "least-loaded", "p2c", "session-affinity", "kv", "kv-plus"];

/// Every preset parses, validates, is documented, and runs to completion
/// without failures, leaks or broken invariants.
#[test]
fn presets_parse_validate_and_run() {
    let ids = preset_ids();
    for want in ["homelab-3pc", "homelab-disagg", "rack-prefix-heavy", "vlm-epd", "burst-overload", "steady-chat"] {
        assert!(ids.iter().any(|i| i == want), "missing preset {want}");
    }
    for id in &ids {
        let mut sc = load_preset(id);
        assert!(sc.description.len() > 100, "{id}: describe what the scenario teaches");
        assert!(ROUTER_KINDS.contains(&sc.router.kind.as_str()), "{id}: router kind {}", sc.router.kind);
        let cluster = build_cluster(&sc).unwrap_or_else(|e| panic!("{id}: {e}"));
        assert!(cluster.nodes.iter().all(|n| n.pos.is_some()), "{id}: every node needs a layout hint");
        sc.duration_s = Some(90.0);
        let (router, obs) = Recorder::new(RoundRobin::default());
        let mut sim = Simulation::new(sc, Box::new(router)).unwrap();
        run_checked(&mut sim, 1200);
        assert!(sim.is_finished(), "{id} did not drain");
        let s = sim.summary();
        assert!(s.totals.completed > 50, "{id}: {:?}", s.totals);
        assert_eq!(s.totals.failed + s.totals.rejected, 0, "{id}: {:?}", records(&sim).iter().find(|r| r.error.is_some()));
        let snap = sim.snapshot(10);
        assert!(snap.finished && snap.requests.is_empty() && snap.totals.in_flight == 0);
        for w in &snap.workers {
            assert_eq!((w.kv_active_blocks, w.queue_len, w.prefilling + w.decoding + w.awaiting_kv), (0, 0, 0), "{id}");
        }
        assert!(snap.links.iter().all(|l| l.active_transfers == 0));
        let o = obs.lock().unwrap();
        assert!(!o.time_went_backwards && !o.saw_future_load, "{id}");
        assert_eq!(o.finished, s.totals.completed);
        assert_eq!(o.first_tokens, s.totals.completed);
        let disagg = sim.cluster().workers.iter().any(|w| w.role == WorkerRole::Prefill);
        assert_eq!(o.prefill_done > 0, disagg, "{id}");
        if disagg {
            assert!(s.totals.kv_transfer_bytes > 0);
        }
    }
}

fn run_for(id: &str, seed: u64, secs: u64) -> Simulation {
    let mut sc = load_preset(id);
    sc.seed = seed;
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    sim.run_until(secs * S);
    sim
}

/// Same scenario + seed + router = identical run; another seed differs.
#[test]
fn deterministic_per_seed() {
    for id in ["homelab-3pc", "vlm-epd", "homelab-disagg"] {
        let seed = load_preset(id).seed;
        let a = run_for(id, seed, 120);
        let b = run_for(id, seed, 120);
        assert_eq!(a.summary(), b.summary(), "{id}");
        assert_eq!(a.metrics(), b.metrics(), "{id}");
        assert_eq!(records(&a), records(&b), "{id}");
        assert_eq!(a.snapshot(usize::MAX), b.snapshot(usize::MAX), "{id}");
        let c = run_for(id, seed + 1, 120);
        assert_ne!(a.summary(), c.summary(), "{id}");
        assert_ne!(a.summary().totals.arrived, 0);
    }
}

/// Run in different chunk sizes: the result must not depend on how the
/// caller slices time.
#[test]
fn chunking_does_not_change_the_run() {
    let mut sc = load_preset("homelab-disagg");
    sc.duration_s = Some(60.0);
    let mut a = Simulation::new(sc.clone(), Box::new(RoundRobin::default())).unwrap();
    a.run_until(100 * S);
    let mut b = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    let mut t = 0;
    while t < 100 * S {
        t = (t + 7_777).min(100 * S);
        b.run_until(t);
    }
    assert_eq!(a.summary(), b.summary());
    assert_eq!(a.metrics(), b.metrics());
}

/// After `duration_s` no new turns start and the run drains to finished.
#[test]
fn finishes_after_duration() {
    let mut sc = load_preset("burst-overload");
    sc.duration_s = Some(45.0);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    sim.run_until(44 * S);
    assert!(!sim.is_finished());
    run_checked(&mut sim, 1200);
    assert!(sim.is_finished());
    assert!(sim.now() >= 45 * S);
    let arrived = sim.summary().totals.arrived;
    assert!(records(&sim).iter().all(|r| r.timeline.arrival_us < 45 * S));
    // Nothing more happens afterwards.
    sim.run_until(sim.now() + 100 * S);
    assert_eq!(sim.summary().totals.arrived, arrived);
    assert!(sim.is_finished());
}

/// `run_until(t)` leaves `now() == t` even through idle stretches, and the
/// metrics keep ticking.
#[test]
fn run_until_advances_through_idle_time() {
    let sc = tiny(100, 10, 5, 1.0, 1, 10.0);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    assert!(sim.next_event_time().is_some());
    sim.run_until(500_000);
    assert_eq!(sim.now(), 500_000);
    assert!(sim.metrics().is_empty());
    sim.run_until(50 * S + 3);
    assert_eq!(sim.now(), 50 * S + 3);
    assert!(sim.is_finished(), "max_sessions = 1 and it is done");
    let pts = sim.metrics();
    assert_eq!(pts.len(), 50);
    for (i, p) in pts.iter().enumerate() {
        assert_eq!((p.seq, p.t_us), (i as u64, (i as u64 + 1) * S));
    }
    assert_eq!(pts.iter().map(|p| p.completions).sum::<u32>(), 1);
    // The only arrival happens at exactly t = 1 s, a sample boundary: it
    // belongs to the interval (0, 1 s] that the first point closes.
    assert_eq!(pts[0].arrivals, 1);
    assert_eq!(pts[1].arrivals, 0);
    // Time never goes backwards.
    sim.run_until(10 * S);
    assert_eq!(sim.now(), 50 * S + 3);
}

/// `Snapshot.requests` is the oldest `max_requests` in-flight requests;
/// `totals.in_flight` is the true count.
#[test]
fn snapshot_truncates_oldest_first() {
    let mut sim = run_for("burst-overload", 99, 115);
    let full = sim.snapshot(usize::MAX);
    assert!(full.totals.in_flight > 20, "burst should pile up requests: {}", full.totals.in_flight);
    assert_eq!(full.requests.len() as u64, full.totals.in_flight);
    assert!(full.requests.windows(2).all(|w| w[0].id < w[1].id));
    let few = sim.snapshot(5);
    assert_eq!(few.requests, full.requests[..5]);
    assert_eq!(few.totals, full.totals);
    sim.check_invariants().unwrap();
    // Event log is bounded and drains.
    let ev = sim.drain_events();
    assert!(!ev.is_empty() && ev.len() <= 20_000);
    assert!(sim.drain_events().is_empty());
    sim.set_event_log(false);
    sim.run_until(120 * S);
    assert!(sim.drain_events().is_empty());
}

/// VLM paths: encode stage, embedding cache, and inline encoding when the
/// cluster has no encode workers.
#[test]
fn vlm_encode_paths() {
    let mut sc = load_preset("vlm-epd");
    sc.duration_s = Some(90.0);
    let mut sim = Simulation::new(sc.clone(), Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 900);
    let recs = records(&sim);
    let with_images: Vec<_> = recs.iter().filter(|r| r.images > 0).collect();
    assert!(!with_images.is_empty());
    for r in &with_images {
        let t = &r.timeline;
        assert!(r.encode_worker.is_some());
        assert!(t.encode_start_us.unwrap() <= t.encode_end_us.unwrap());
        assert!(t.encode_end_us.unwrap() < t.prefill_enqueue_us.unwrap());
    }
    // Popular images hit the encoder's embedding cache: zero encode time.
    assert!(with_images.iter().any(|r| r.timeline.encode_start_us == r.timeline.encode_end_us));
    assert!(recs.iter().filter(|r| r.images == 0).all(|r| r.encode_worker.is_none()));

    // Same traffic, no encode workers: prefill workers encode inline.
    sc.workers.retain(|w| w.role != WorkerRole::Encode);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 900);
    let s = sim.summary();
    assert!(s.totals.completed > 50 && s.totals.failed == 0);
    assert!(records(&sim).iter().all(|r| r.encode_worker.is_none() && r.timeline.encode_start_us.is_none()));
}
