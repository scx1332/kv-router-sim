//! No panics and no leaks whatever the call order; determinism per seed.

use super::*;
use crate::kv::KvRouter;
use crate::policies::{least_loaded::LeastLoaded, p2c::P2c, session_affinity::SessionAffinity};

fn clusters() -> Vec<ClusterInfo> {
    use WorkerRole::*;
    vec![
        aggregated(4),
        disaggregated(2, 3),
        epd_cluster(),
        star(16, &[Encode, Prefill, Aggregated, Decode], "rtx-3090"),
        // 70 workers: bitsets wider than one word.
        star(8, &[Aggregated; 70], "rtx-4090"),
    ]
}

/// Long chaotic runs for every policy: never panics, never routes to a dead
/// or wrong-role worker (both asserted inside `drive`).
#[test]
fn chaos_never_panics() {
    for kind in ALL_KINDS {
        for (ci, c) in clusters().iter().enumerate() {
            let mut r = build(kind, ci as u64);
            drive(r.as_mut(), c, 1000 + ci as u64, 1500, true);
        }
    }
}

/// Run `drive`, wind everything down, and return the router for inspection.
fn chaos_then_settle<R: Router>(mut r: R, c: &ClusterInfo, seed: u64) -> R {
    drive(&mut r, c, seed, 2000, true);
    r
}

#[test]
fn ledgers_return_to_zero_after_any_order_of_events() {
    for (ci, c) in clusters().iter().enumerate() {
        let seed = 7 + ci as u64;
        let r = chaos_then_settle(KvRouter::new(false, 1), c, seed);
        assert!(r.ledger().is_idle(), "kv on cluster {ci}: {} tracked", r.ledger().tracked_requests());
        let r = chaos_then_settle(KvRouter::new(true, 1), c, seed);
        assert!(r.ledger().is_idle(), "kv-plus on cluster {ci}");
        let r = chaos_then_settle(LeastLoaded::new(1), c, seed);
        assert!(r.in_flight().ledger().is_idle(), "least-loaded on cluster {ci}");
        let r = chaos_then_settle(P2c::new(1), c, seed);
        assert!(r.in_flight().ledger().is_idle(), "p2c on cluster {ci}");
        let r = chaos_then_settle(SessionAffinity::new(1), c, seed);
        assert!(r.in_flight().ledger().is_idle(), "session-affinity on cluster {ci}");
    }
}

/// The indexer must not keep anything for workers that are gone.
#[test]
fn killing_every_worker_empties_the_indexer() {
    let c = epd_cluster();
    let mut r = KvRouter::new(false, 1);
    drive(&mut r, &c, 3, 1500, false);
    assert!(r.indexer().tree().num_nodes() > 0, "the run cached something");
    let mut h = Harness::new(c.clone());
    for w in 0..c.workers.len() {
        h.set_alive(&mut r, WorkerId(w as u32), false);
    }
    assert_eq!(r.indexer().tree().num_nodes(), 0);
    assert!(r.ledger().is_idle());
}

#[test]
fn same_seed_same_decisions() {
    for kind in ALL_KINDS {
        for c in [epd_cluster(), disaggregated(2, 2)] {
            let mut a = build_with(kind, 42, &[]);
            let mut b = build_with(kind, 42, &[]);
            let la = drive(a.as_mut(), &c, 9, 1000, true);
            let lb = drive(b.as_mut(), &c, 9, 1000, true);
            assert_eq!(la, lb, "{kind}");
        }
    }
    // ... and the seed matters where there is randomness.
    let c = aggregated(4);
    let mut a = build("random", 1);
    let mut b = build("random", 2);
    assert_ne!(drive(a.as_mut(), &c, 9, 300, false), drive(b.as_mut(), &c, 9, 300, false));
    let mut a = build_with("kv", 1, &[("router_temperature", 1.0)]);
    let mut b = build_with("kv", 2, &[("router_temperature", 1.0)]);
    assert_ne!(drive(a.as_mut(), &c, 9, 300, false), drive(b.as_mut(), &c, 9, 300, false));
}

/// Calls before `init`, and a `ClusterInfo` with more workers than `init`
/// saw, must be handled, not indexed out of bounds.
#[test]
fn route_before_init_and_grown_cluster() {
    for kind in ALL_KINDS {
        let mut r = build(kind, 1);
        let h = Harness::new(aggregated(2));
        r.on_event(0, &RouterEvent::Finished { request: RequestId(1), output_tokens: 1 });
        let req = request(1, &tokens(1, 40), 16);
        assert!(assigned(&h.route(r.as_mut(), Stage::Prefill, &req)).is_some(), "{kind}");
        let h = Harness::new(aggregated(5));
        let d = h.route(r.as_mut(), Stage::Prefill, &req);
        assert!(assigned(&d).is_some(), "{kind}");
        assert_eq!(explain_of(&d).candidates.len(), 5, "{kind}");
    }
}

/// Zero-length and zero-full-block prompts, empty image lists.
#[test]
fn degenerate_requests() {
    for kind in ALL_KINDS {
        let h = Harness::new(epd_cluster());
        let mut r = build(kind, 1);
        h.init(r.as_mut());
        for (i, n) in [0usize, 1, 15, 16].into_iter().enumerate() {
            let mut req = request(i as u64, &tokens(1, n), 16);
            for stage in [Stage::Encode, Stage::Prefill, Stage::Decode] {
                let d = h.route(r.as_mut(), stage, &req);
                if stage == Stage::Prefill {
                    req.prefill_worker = assigned(&d);
                }
            }
            h.event(r.as_mut(), RouterEvent::Finished { request: req.id, output_tokens: 0 });
        }
    }
}

/// Guard against the chaos driver silently testing nothing: on the E/P/D
/// cluster it must reach every stage, see rejections (dead pools) and give
/// the KV router real overlaps.
#[test]
fn the_driver_exercises_every_path() {
    let mut r = build("kv", 1);
    let log = drive(r.as_mut(), &epd_cluster(), 1002, 2000, true);
    let n = |s: Stage| log.iter().filter(|l| l.stage == s && l.worker.is_some()).count();
    assert!(n(Stage::Encode) > 50 && n(Stage::Prefill) > 200 && n(Stage::Decode) > 30, "{log:?}");
    assert!(log.iter().filter(|l| l.worker.is_none()).count() > 10);
    assert!(log.iter().filter(|l| l.costs.iter().any(|c| c.1 > 0)).count() > 100);
}
