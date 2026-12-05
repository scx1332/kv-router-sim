//! Faults, live changes, invalid routing, and the router's (delayed) view.

mod common;

use common::*;
use lab_sim::Simulation;
use lab_types::*;

/// With zero event delay, the router's KV view rebuilt from Stored / Removed
/// / Cleared events equals the pools' content after every `run_until`,
/// through evictions, a worker kill, a revive and a router hot-swap.
#[test]
fn kv_events_match_pool_content() {
    let mut evictions = 0;
    for id in ["homelab-3pc", "homelab-disagg", "vlm-epd"] {
        let mut sc = load_preset(id);
        sc.engine.kv_event_delay_us = 0;
        // Shrink KV memory to force evictions (keeping the smallest card
        // able to hold a max-context request).
        sc.engine.gpu_memory_overhead_gb = match id {
            "homelab-3pc" => 4.0,     // RTX 3060: 2.5 GB of KV
            "homelab-disagg" => 9.0,  // RTX 4070 Ti: 2 GB of KV
            _ => 25.0,                // L40S: 6.4 GB of KV
        };
        sc.duration_s = Some(150.0);
        let (router, obs) = Recorder::new(RoundRobin::default());
        let mut sim = Simulation::new(sc, Box::new(router)).unwrap();
        let mut obs = obs;
        let victim = sim.cluster().workers.iter().find(|w| w.role != WorkerRole::Encode).unwrap().id;
        let mut t = 0;
        while t < 200 * S {
            t += S / 2;
            sim.run_until(t);
            sim.check_invariants().unwrap();
            assert_kv_view_matches(&sim, &obs.lock().unwrap());
            if t == 40 * S {
                sim.set_worker_alive(victim, false).unwrap();
                assert!(sim.worker_kv_blocks(victim).is_empty());
            }
            if t == 70 * S {
                sim.set_worker_alive(victim, true).unwrap();
            }
            if t == 90 * S {
                // Hot swap: the new router is primed with every worker's cache.
                let (r2, o2) = Recorder::new(RoundRobin::default());
                sim.set_router(Box::new(r2));
                obs = o2;
                assert_kv_view_matches(&sim, &obs.lock().unwrap());
            }
        }
        assert!(sim.is_finished(), "{id}");
        let o = obs.lock().unwrap();
        assert!(!o.time_went_backwards && !o.saw_future_load);
        evictions += o.removed_events;
        let s = sim.summary();
        assert!(s.totals.completed > 100, "{id}: {:?}", s.totals);
    }
    assert!(evictions > 0, "the test should exercise eviction");
}

/// With the default event delay the router lags behind the pools, but once
/// the cluster is quiet its view converges to the truth.
#[test]
fn delayed_kv_events_converge() {
    let mut sc = load_preset("rack-prefix-heavy");
    sc.duration_s = Some(60.0);
    sc.engine.gpu_memory_overhead_gb = 35.0; // 11 GB of KV per GPU: heavy eviction
    let (router, obs) = Recorder::new(RoundRobin::default());
    let mut sim = Simulation::new(sc, Box::new(router)).unwrap();
    run_checked(&mut sim, 600);
    assert!(sim.is_finished());
    // Before the delay has elapsed the router may lag; after it, it matches.
    sim.run_until(sim.now() + 10_000);
    assert_kv_view_matches(&sim, &obs.lock().unwrap());
    assert!(obs.lock().unwrap().removed_events > 0);
    let s = sim.summary();
    assert_eq!(s.totals.failed, 0);
}

/// Killing a worker fails what it holds, clears its cache and tells the
/// router; reviving brings it back into service.
#[test]
fn kill_and_revive_worker() {
    let mut sc = load_preset("homelab-3pc");
    sc.duration_s = Some(240.0);
    let (router, obs) = Recorder::new(RoundRobin::default());
    let mut sim = Simulation::new(sc, Box::new(router)).unwrap();
    let w = WorkerId(1);
    sim.run_until(60 * S);
    let before = sim.snapshot(0);
    let held = before.workers[1].queue_len + before.workers[1].prefilling + before.workers[1].decoding;
    assert!(held > 0, "the victim should be busy at t=60s");
    sim.set_worker_alive(w, false).unwrap();
    sim.check_invariants().unwrap();
    let snap = sim.snapshot(1000);
    let ws = &snap.workers[1];
    assert!(!ws.alive);
    assert_eq!((ws.queue_len, ws.prefilling, ws.decoding, ws.kv_active_blocks, ws.kv_cached_blocks), (0, 0, 0, 0, 0));
    assert!(!sim.cluster().workers[1].alive);
    let failed: Vec<RequestRecord> =
        records(&sim).into_iter().filter(|r| r.status == RequestStatus::Failed).collect();
    // Everything queued or running there, plus requests on their way to it.
    assert!(failed.len() >= held as usize && snap.totals.failed == failed.len() as u64);
    for r in &failed {
        assert_eq!(r.prefill_worker, Some(w));
        assert!(r.error.as_deref().unwrap().contains("failed"), "{:?}", r.error);
    }
    // Survivors that used it already have their whole answer on the wire.
    for r in snap.requests.iter().filter(|r| r.prefill_worker == Some(w)) {
        assert_eq!(r.generated_tokens, r.output_tokens);
    }
    let held = failed.len() as u32;
    assert_eq!(obs.lock().unwrap().status, vec![(w, false)]);
    assert_eq!(obs.lock().unwrap().failed, held as u64);
    // Idempotent.
    sim.set_worker_alive(w, false).unwrap();

    // While dead: the round-robin router skips it, nothing else fails.
    sim.run_until(120 * S);
    assert_eq!(sim.snapshot(0).totals.failed, held as u64);
    let done_while_dead = sim.summary().workers[1].completed;
    sim.set_worker_alive(w, true).unwrap();
    sim.run_until(180 * S);
    assert!(sim.summary().workers[1].completed > done_while_dead, "revived worker serves again");
    assert_eq!(obs.lock().unwrap().status, vec![(w, false), (w, true)]);
    assert!(matches!(sim.set_worker_alive(WorkerId(99), false), Err(lab_sim::SimError::UnknownWorker(_))));
    run_checked(&mut sim, 900);
    assert!(sim.is_finished());
}

/// Killing a decode worker mid hand-off fails the requests in transfer and
/// releases the KV the prefill workers pinned for them.
#[test]
fn kill_decode_worker_releases_prefill_pins() {
    let mut sc = load_preset("homelab-disagg");
    sc.duration_s = Some(120.0);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    // Find a moment with a KV transfer in flight.
    let mut t = 0;
    let victim = loop {
        t += 10_000;
        sim.run_until(t);
        let snap = sim.snapshot(usize::MAX);
        if let Some(r) = snap.requests.iter().find(|r| r.phase == RequestPhase::KvTransfer) {
            break r.decode_worker.unwrap();
        }
        assert!(t < 120 * S, "no KV transfer seen");
    };
    sim.set_worker_alive(victim, false).unwrap();
    sim.check_invariants().unwrap();
    run_checked(&mut sim, 900);
    assert!(sim.is_finished());
    let s = sim.snapshot(0);
    assert!(s.totals.failed > 0);
    for w in &s.workers {
        assert_eq!(w.kv_active_blocks, 0, "leaked pins on {:?}", w.id);
    }
    assert!(s.links.iter().all(|l| l.active_transfers == 0));
}

/// A router that returns nonsense fails requests instead of crashing the
/// engine.
struct Bad {
    mode: u8,
}

impl Router for Bad {
    fn kind(&self) -> &str {
        "bad"
    }
    fn init(&mut self, _cluster: &ClusterInfo) {}
    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        match self.mode {
            0 => RouteDecision::assign(WorkerId(9999)),
            1 => RouteDecision::assign(WorkerId(0)), // killed by the test
            2 => match stage {
                // vlm-epd: worker 0 is an encode worker.
                Stage::Prefill => RouteDecision::assign(WorkerId(0)),
                _ => RouteDecision::assign(eligible(stage, ctx.cluster)[0]),
            },
            3 => match stage {
                // homelab-disagg: worker 0 is a prefill worker.
                Stage::Decode => RouteDecision::assign(WorkerId(0)),
                _ => RouteDecision::assign(eligible(stage, ctx.cluster)[0]),
            },
            _ => {
                if req.id.0.is_multiple_of(2) {
                    RouteDecision::reject("shed")
                } else {
                    RouteDecision::assign(eligible(stage, ctx.cluster)[0])
                }
            }
        }
    }
    fn on_event(&mut self, _now: SimTime, _event: &RouterEvent) {}
}

#[test]
fn invalid_routing_fails_the_request() {
    let cases: [(u8, &str, &str); 4] = [
        (0, "homelab-3pc", "unknown worker"),
        (1, "homelab-3pc", "dead"),
        (2, "vlm-epd", "for the prefill stage"),
        (3, "homelab-disagg", "for the decode stage"),
    ];
    for (mode, id, needle) in cases {
        let mut sc = load_preset(id);
        sc.duration_s = Some(30.0);
        let (router, obs) = Recorder::new(Bad { mode });
        let mut sim = Simulation::new(sc, Box::new(router)).unwrap();
        if mode == 1 {
            sim.set_worker_alive(WorkerId(0), false).unwrap();
        }
        run_checked(&mut sim, 600);
        assert!(sim.is_finished(), "{id}/{mode}");
        let s = sim.summary();
        assert!(s.totals.failed > 0, "{id}/{mode}: {:?}", s.totals);
        let recs = records(&sim);
        let failed: Vec<_> = recs.iter().filter(|r| r.status == RequestStatus::Failed).collect();
        assert!(failed.iter().all(|r| r.error.as_deref().unwrap().contains(needle)), "{id}/{mode}: {:?}", failed[0].error);
        assert_eq!(s.totals.completed, 0, "{id}/{mode}");
        // The router assigned these requests, so it hears that they failed.
        assert_eq!(obs.lock().unwrap().failed, s.totals.failed);
        for w in &sim.snapshot(0).workers {
            assert_eq!(w.kv_active_blocks, 0);
        }
    }
    // Rejections are counted separately and end the session.
    let mut sc = load_preset("homelab-3pc");
    sc.duration_s = Some(30.0);
    let mut sim = Simulation::new(sc, Box::new(Bad { mode: 4 })).unwrap();
    run_checked(&mut sim, 600);
    let s = sim.summary();
    assert!(s.totals.rejected > 0 && s.totals.completed > 0 && s.totals.failed == 0);
    let rej = records(&sim).into_iter().find(|r| r.status == RequestStatus::Rejected).unwrap();
    assert!(rej.error.unwrap().contains("shed"));
}

#[test]
fn live_changes() {
    let mut sc = load_preset("homelab-disagg");
    sc.duration_s = None;
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    sim.run_until(60 * S);
    // Pause arrivals.
    sim.set_arrival_scale(0.0);
    let started = sim.snapshot(0).totals.sessions_started;
    sim.run_until(120 * S);
    assert_eq!(sim.snapshot(0).totals.sessions_started, started);
    assert_eq!(sim.snapshot(0).arrival_scale, 0.0);
    // Ignored: negative / NaN.
    sim.set_arrival_scale(-1.0);
    sim.set_arrival_scale(f64::NAN);
    assert_eq!(sim.snapshot(0).arrival_scale, 0.0);
    // Triple the rate: ~0.4 * 3 * 60 = 72 new sessions expected.
    sim.set_arrival_scale(3.0);
    sim.run_until(180 * S);
    let n = sim.snapshot(0).totals.sessions_started - started;
    assert!((45..110).contains(&n), "{n}");

    // Degrade every link out of the prefill PCs: later KV pulls get slower.
    let before: Vec<u64> = kv_transfer_durations(&sim);
    for l in 1..=2 {
        sim.set_link(LinkId(l), Some(0.25), Some(2_000)).unwrap();
    }
    assert_eq!(sim.cluster().links[1].bandwidth_gbps, 0.25);
    assert_eq!(sim.cluster().path_latency_us(NodeId(2), NodeId(4)), 2_000 + 100);
    sim.run_until(240 * S);
    let after: Vec<u64> = kv_transfer_durations(&sim);
    let mean = |v: &[u64]| v.iter().sum::<u64>() as f64 / v.len().max(1) as f64;
    assert!(mean(&after[before.len().min(after.len())..]) > 5.0 * mean(&before), "{} vs {}", mean(&after), mean(&before));
    assert!(sim.set_link(LinkId(99), Some(1.0), None).is_err());
    assert!(sim.set_link(LinkId(0), Some(0.0), None).is_err());
    assert!(sim.set_link(LinkId(0), Some(f64::INFINITY), None).is_err());
    // Router params: the test router has none.
    assert!(sim.set_router_param("x", 1.0).is_err());
    sim.check_invariants().unwrap();
}

fn kv_transfer_durations(sim: &Simulation) -> Vec<u64> {
    let mut v: Vec<&RequestRecord> = sim.recent_records().collect();
    v.sort_by_key(|r| r.id);
    v.iter()
        .filter_map(|r| Some(r.timeline.transfer_end_us? - r.timeline.transfer_start_us?))
        .collect()
}

/// Absurd live inputs neither panic nor hang the engine.
#[test]
fn extreme_live_inputs_are_survivable() {
    let mut sc = load_preset("homelab-disagg");
    sc.duration_s = Some(20.0);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    sim.run_until(5 * S);
    sim.set_arrival_scale(1e12);
    assert_eq!(sim.snapshot(0).arrival_scale, lab_sim::MAX_ARRIVAL_SCALE);
    sim.run_until(5 * S + 20_000); // 1000x the rate for 20 ms: finite work
    sim.set_arrival_scale(1.0);
    // A link so slow that transfers effectively never end.
    sim.set_link(LinkId(1), Some(1e-300), None).unwrap();
    assert!(sim.set_link(LinkId(1), None, Some(u64::MAX)).is_err());
    for w in 0..5 {
        sim.set_worker_alive(WorkerId(w), w % 2 == 0).unwrap();
    }
    sim.run_until(30 * S);
    sim.check_invariants().unwrap();
    // Everything can be revived and the run still drains (minus requests
    // stuck behind the dead-slow link, which a kill releases).
    for w in 0..5 {
        sim.set_worker_alive(WorkerId(w), false).unwrap();
        sim.set_worker_alive(WorkerId(w), true).unwrap();
    }
    sim.set_link(LinkId(1), Some(2.5), None).unwrap();
    run_checked(&mut sim, 900);
    assert!(sim.is_finished());
}
