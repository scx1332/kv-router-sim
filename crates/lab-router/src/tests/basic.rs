//! Each policy's basic behaviour, eligibility per stage and role mix,
//! rejection, and the shape of its explanation.

use super::*;
use WorkerRole::*;

/// Every kind, every role mix, every stage: assignments are alive workers
/// of a valid role, and the explanation has one row per eligible worker.
#[test]
fn every_policy_respects_roles_and_liveness() {
    let clusters = [
        aggregated(3),
        disaggregated(2, 2),
        epd_cluster(),
        star(16, &[Encode, Aggregated, Aggregated], "rtx-4090"),
        star(16, &[Prefill, Aggregated, Decode], "rtx-4090"),
    ];
    for kind in ALL_KINDS {
        for c in &clusters {
            let mut h = Harness::new(c.clone());
            let mut r = build(kind, 1);
            h.init(r.as_mut());
            // Kill one worker of the first role to check liveness filtering.
            h.set_alive(r.as_mut(), WorkerId(0), false);
            for i in 0..20u64 {
                let mut req = request(i, &tokens(i, 100 + 10 * i as usize), 16);
                req.image_ids = vec![i % 3].into();
                for stage in [Stage::Encode, Stage::Prefill, Stage::Decode] {
                    let d = h.route(r.as_mut(), stage, &req);
                    let e = explain_of(&d);
                    match assigned(&d) {
                        Some(w) => {
                            let info = &h.cluster.workers[w.index()];
                            assert!(info.alive, "{kind}: dead worker chosen");
                            let ok = match stage {
                                Stage::Encode => info.role.can_encode(),
                                Stage::Prefill => info.role.can_prefill(),
                                Stage::Decode => info.role.can_decode(),
                            };
                            assert!(ok, "{kind}: {stage:?} -> {:?}", info.role);
                            assert!(e.candidates.iter().any(|c| c.worker == w));
                            for c in &e.candidates {
                                assert!(h.cluster.workers[c.worker.index()].alive);
                            }
                            if stage == Stage::Prefill {
                                req.prefill_worker = Some(w);
                            }
                        }
                        None => {
                            // Only acceptable when nobody can do the stage.
                            let possible = h.cluster.workers.iter().any(|w| {
                                w.alive
                                    && match stage {
                                        Stage::Encode => w.role.can_encode(),
                                        Stage::Prefill => w.role.can_prefill(),
                                        Stage::Decode => w.role.can_decode(),
                                    }
                            });
                            assert!(!possible, "{kind}: rejected {stage:?} although a worker could do it");
                            assert!(e.candidates.is_empty());
                        }
                    }
                }
                h.event(r.as_mut(), RouterEvent::Finished { request: req.id, output_tokens: 1 });
            }
        }
    }
}

#[test]
fn every_policy_rejects_when_nothing_is_eligible() {
    for kind in ALL_KINDS {
        let mut h = Harness::new(aggregated(2));
        let mut r = build(kind, 1);
        h.init(r.as_mut());
        let req = request(1, &tokens(1, 64), 16);
        // No encode workers in this cluster.
        let d = h.route(r.as_mut(), Stage::Encode, &req);
        assert_eq!(d.outcome, RouteOutcome::Reject("no alive encode worker".into()), "{kind}");
        // Everybody dead.
        h.set_alive(r.as_mut(), WorkerId(0), false);
        h.set_alive(r.as_mut(), WorkerId(1), false);
        for stage in [Stage::Prefill, Stage::Decode] {
            let d = h.route(r.as_mut(), stage, &req);
            assert!(matches!(d.outcome, RouteOutcome::Reject(_)), "{kind} {stage:?}");
            assert!(explain_of(&d).note.as_ref().unwrap().contains("no alive worker"));
        }
        // Revival brings them back.
        h.set_alive(r.as_mut(), WorkerId(1), true);
        assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &req)), WorkerId(1), "{kind}");
    }
}

#[test]
fn classic_disaggregation_never_prefills_on_decode_workers_by_default() {
    for kind in ALL_KINDS {
        let h = Harness::new(disaggregated(1, 3));
        let mut r = build(kind, 3);
        h.init(r.as_mut());
        for i in 0..30u64 {
            let req = request(i, &tokens(i, 40), 16); // short prompts
            let w = worker_of(&h.route(r.as_mut(), Stage::Prefill, &req));
            assert_eq!(w, WorkerId(0), "{kind}");
        }
    }
}

#[test]
fn conditional_disaggregation_prefills_short_prompts_locally() {
    for kind in ALL_KINDS.iter().filter(|k| **k != "template") {
        let h = Harness::new(disaggregated(1, 2));
        let mut r = build_with(kind, 3, &[("conditional_disagg", 1.0), ("conditional_disagg_eff_isl_threshold", 512.0)]);
        h.init(r.as_mut());
        let short = request(1, &tokens(1, 100), 16);
        let long = request(2, &tokens(2, 3000), 16);
        let w = worker_of(&h.route(r.as_mut(), Stage::Prefill, &short));
        assert_eq!(h.cluster.workers[w.index()].role, Decode, "{kind}: short prompt goes local");
        assert!(explain_of(&h.route(r.as_mut(), Stage::Prefill, &short)).note.as_ref().unwrap().contains("conditional"));
        assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &long)), WorkerId(0), "{kind}");
    }
}

#[test]
fn round_robin_rotates_per_stage_and_skips_the_dead() {
    let mut h = Harness::new(star(16, &[Encode, Encode, Aggregated, Aggregated, Aggregated], "rtx-4090"));
    let mut r = build("round-robin", 0);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 50), 16);
    let picks: Vec<u32> = (0..4).map(|_| worker_of(&h.route(r.as_mut(), Stage::Prefill, &req)).0).collect();
    assert_eq!(picks, vec![2, 3, 4, 2]);
    // The encode rotation is independent.
    let enc: Vec<u32> = (0..3).map(|_| worker_of(&h.route(r.as_mut(), Stage::Encode, &req)).0).collect();
    assert_eq!(enc, vec![0, 1, 0]);
    // w3 dies: the rotation continues 4, 2, 4 ...
    h.set_alive(r.as_mut(), WorkerId(3), false);
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert_eq!(worker_of(&d), WorkerId(4));
    assert_eq!(term(row(&d, WorkerId(4)), "turns_until_due"), 0.0);
    assert_eq!(term(row(&d, WorkerId(2)), "turns_until_due"), 1.0);
    assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &req)), WorkerId(2));
}

#[test]
fn random_is_roughly_uniform_and_says_so() {
    let h = Harness::new(aggregated(4));
    let mut r = build("random", 5);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 50), 16);
    let mut counts = [0; 4];
    for _ in 0..4000 {
        let d = h.route(r.as_mut(), Stage::Prefill, &req);
        counts[worker_of(&d).index()] += 1;
        assert!(explain_of(&d).candidates.iter().all(|c| c.probability == Some(0.25)));
    }
    assert!(counts.iter().all(|&c| (850..1150).contains(&c)), "{counts:?}");
}

#[test]
fn least_loaded_counts_requests_until_they_finish() {
    let h = Harness::new(aggregated(3));
    let mut r = crate::policies::least_loaded::LeastLoaded::new(1);
    h.init(&mut r);
    let reqs: Vec<RouteRequest> = (0..6).map(|i| request(i, &tokens(i, 50), 16)).collect();
    let mut picked = Vec::new();
    for q in &reqs {
        picked.push(worker_of(&h.route(&mut r, Stage::Prefill, q)));
    }
    // Six requests over three workers: two each, whatever the tie-breaks.
    for w in 0..3 {
        assert_eq!(r.in_flight().count(WorkerId(w)), 2);
    }
    // Finish both of w0's requests: the next one must go to w0.
    for (q, w) in reqs.iter().zip(&picked) {
        if *w == WorkerId(0) {
            h.event(&mut r, RouterEvent::Finished { request: q.id, output_tokens: 5 });
        }
    }
    let d = h.route(&mut r, Stage::Prefill, &request(99, &tokens(99, 50), 16));
    assert_eq!(worker_of(&d), WorkerId(0));
    assert_eq!(term(row(&d, WorkerId(1)), "active_requests"), 2.0);
}

#[test]
fn least_loaded_releases_prefill_workers_at_prefill_done_and_encoders_at_prefill() {
    let h = Harness::new(epd_cluster());
    let mut r = crate::policies::least_loaded::LeastLoaded::new(1);
    h.init(&mut r);
    let mut req = request(1, &tokens(1, 50), 16);
    req.image_ids = vec![7].into();
    let e = worker_of(&h.route(&mut r, Stage::Encode, &req));
    assert_eq!(r.in_flight().count(e), 1);
    let p = worker_of(&h.route(&mut r, Stage::Prefill, &req));
    assert_eq!(r.in_flight().count(e), 0, "encoding is over once prefill is routed");
    assert_eq!(r.in_flight().count(p), 1);
    h.event(&mut r, RouterEvent::PrefillDone { request: req.id, worker: p });
    assert_eq!(r.in_flight().count(p), 0);
    let d = worker_of(&h.route(&mut r, Stage::Decode, &req));
    assert_eq!(r.in_flight().count(d), 1);
    h.event(&mut r, RouterEvent::Finished { request: req.id, output_tokens: 3 });
    assert!(r.in_flight().ledger().is_idle());
}

#[test]
fn p2c_never_picks_the_most_loaded_and_reports_exact_probabilities() {
    let h = Harness::new(aggregated(3));
    let mut r = crate::policies::p2c::P2c::new(9);
    h.init(&mut r);
    // Load: route requests, finishing the ones we do not need, until w0
    // has 2 in flight, w1 has 1 and w2 none.
    let mut left = [2usize, 1, 0];
    for i in 0..200u64 {
        if left == [0, 0, 0] {
            break;
        }
        let q = request(i, &tokens(i, 50), 16);
        let w = worker_of(&h.route(&mut r, Stage::Prefill, &q));
        if left[w.index()] > 0 {
            left[w.index()] -= 1;
        } else {
            h.event(&mut r, RouterEvent::Finished { request: q.id, output_tokens: 1 });
        }
    }
    assert_eq!(left, [0, 0, 0]);
    assert_eq!((0..3).map(|w| r.in_flight().count(WorkerId(w))).collect::<Vec<_>>(), vec![2, 1, 0]);
    let mut counts = [0; 3];
    let req = request(500, &tokens(500, 50), 16);
    for _ in 0..3000 {
        // Route and immediately finish, so the loads stay 2/1/0.
        let d = h.route(&mut r, Stage::Prefill, &req);
        counts[worker_of(&d).index()] += 1;
        let p: Vec<f64> = explain_of(&d).candidates.iter().map(|c| c.probability.unwrap()).collect();
        // Pairs {0,1}->1, {0,2}->2, {1,2}->2: P = [0, 1/3, 2/3].
        assert!((p[0] - 0.0).abs() < 1e-12 && (p[1] - 1.0 / 3.0).abs() < 1e-12 && (p[2] - 2.0 / 3.0).abs() < 1e-12);
        h.event(&mut r, RouterEvent::Finished { request: req.id, output_tokens: 1 });
    }
    assert_eq!(counts[0], 0);
    assert!((900..1100).contains(&counts[1]), "{counts:?}");
}

#[test]
fn p2c_probabilities_handle_ties_and_sum_to_one() {
    use crate::policies::p2c::p2c_probabilities;
    let p = p2c_probabilities(&[1.0, 1.0, 3.0, 0.0]);
    assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    assert!((p[0] - p[1]).abs() < 1e-12);
    assert_eq!(p[2], 0.0);
    assert_eq!(p2c_probabilities(&[4.0]), vec![1.0]);
}

#[test]
fn session_affinity_sticks_falls_back_and_forgets() {
    let mut h = Harness::new(aggregated(3));
    let mut r = crate::policies::session_affinity::SessionAffinity::new(2);
    h.init(&mut r);
    let turn = |i: u64, session: u64| {
        let mut q = request(i, &tokens(session, 40 + 10 * i as usize), 16);
        q.session = SessionId(session);
        q
    };
    // Three sessions spread over three workers (least loaded first turns).
    let homes: Vec<WorkerId> = (0..3).map(|s| worker_of(&h.route(&mut r, Stage::Prefill, &turn(s, s)))).collect();
    let mut sorted = homes.clone();
    sorted.sort();
    assert_eq!(sorted, vec![WorkerId(0), WorkerId(1), WorkerId(2)]);
    // Later turns stick, even though the home is now the busiest worker.
    for i in 10..15 {
        let d = h.route(&mut r, Stage::Prefill, &turn(i, 0));
        assert_eq!(worker_of(&d), homes[0]);
        assert_eq!(term(row(&d, homes[0]), "not_session_worker"), 0.0);
    }
    // Home dies: re-pinned to the least loaded, and stays there.
    h.set_alive(&mut r, homes[0], false);
    let new_home = worker_of(&h.route(&mut r, Stage::Prefill, &turn(20, 0)));
    assert_ne!(new_home, homes[0]);
    h.set_alive(&mut r, homes[0], true);
    assert_eq!(worker_of(&h.route(&mut r, Stage::Prefill, &turn(21, 0))), new_home);
    // Idle sessions are forgotten after the TTL.
    assert_eq!(r.sessions(), 3);
    h.advance_us(601 * US_PER_S);
    h.route(&mut r, Stage::Prefill, &turn(30, 9));
    assert_eq!(r.sessions(), 1);
}

#[test]
fn template_takes_the_first_eligible_worker() {
    let mut h = Harness::new(aggregated(3));
    let mut r = build("template", 0);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 30), 16);
    assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &req)), WorkerId(0));
    h.set_alive(r.as_mut(), WorkerId(0), false);
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert_eq!(worker_of(&d), WorkerId(1));
    assert_eq!(explain_of(&d).candidates.len(), 2);
}

/// For every policy and every decision of a long mixed run, a row's terms
/// add up to its cost (checked inside `drive`), and probabilities, when
/// given, sum to 1.
#[test]
fn explain_terms_account_for_the_cost() {
    for kind in ALL_KINDS {
        for cluster in [epd_cluster(), aggregated(4), star(16, &[Prefill, Aggregated, Decode], "rtx-4090")] {
            let mut r = build(kind, 4);
            let log = drive(r.as_mut(), &cluster, 11, 600, false);
            assert!(log.len() > 100, "{kind}: driver made {} decisions", log.len());
            for l in &log {
                let p: Vec<f64> = l.costs.iter().filter_map(|c| c.3).collect();
                if !p.is_empty() {
                    assert_eq!(p.len(), l.costs.len());
                    assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-9, "{kind}: {l:?}");
                }
            }
        }
    }
}
