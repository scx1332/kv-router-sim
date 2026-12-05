//! Cross-policy tests: behaviour of each policy, the KV router end to end,
//! robustness under any call order, determinism, and the registry.
//! (Each module also has unit tests of its own pieces.)

mod basic;
mod kv;
mod registry;
mod robustness;

use crate::rng::DetRng;
use crate::testkit::*;
use lab_types::*;
use std::collections::BTreeMap;

pub const ALL_KINDS: [&str; 8] =
    ["round-robin", "random", "least-loaded", "p2c", "session-affinity", "kv", "kv-plus", "template"];

pub fn build(kind: &str, seed: u64) -> Box<dyn Router> {
    crate::build_router(&RouterConfig { kind: kind.into(), seed, params: BTreeMap::new() }).unwrap()
}

pub fn build_with(kind: &str, seed: u64, params: &[(&str, f64)]) -> Box<dyn Router> {
    let params = params.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    crate::build_router(&RouterConfig { kind: kind.into(), seed, params }).unwrap()
}

/// Assert the decision assigned a worker, and return it.
pub fn worker_of(d: &RouteDecision) -> WorkerId {
    assigned(d).unwrap_or_else(|| panic!("expected an assignment, got {:?}", d.outcome))
}

pub fn explain_of(d: &RouteDecision) -> &RouteExplain {
    d.explain.as_ref().expect("every decision carries an explanation")
}

pub fn row(d: &RouteDecision, w: WorkerId) -> &CandidateScore {
    explain_of(d).candidates.iter().find(|c| c.worker == w).expect("worker is a candidate")
}

pub fn term(c: &CandidateScore, name: &str) -> f64 {
    c.terms.iter().find(|t| t.name == name).map(|t| t.value).unwrap_or_else(|| panic!("no term {name}"))
}

/// A cluster with every role: 2 encode, 2 prefill, 2 decode workers.
pub fn epd_cluster() -> ClusterInfo {
    use WorkerRole::*;
    star(16, &[Encode, Encode, Prefill, Prefill, Decode, Decode], "rtx-4090")
}

/// What the mini engine recorded for one decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Logged {
    pub request: RequestId,
    pub stage: Stage,
    pub worker: Option<WorkerId>,
    pub costs: Vec<(WorkerId, u32, f64, Option<f64>)>,
}

#[derive(Debug, Clone)]
struct Flight {
    req: RouteRequest,
    /// 0 = needs encode, 1 = needs prefill, 2 = prefilling, 3 = needs decode, 4 = decoding
    state: u8,
    prefill_worker: Option<WorkerId>,
}

/// A miniature engine: plays plausible request lifecycles in a random but
/// seeded interleaving -- sessions with shared system prompts, images,
/// disaggregated hand-offs, KV events (stores, evictions), failures, and
/// worker deaths -- and logs every decision. With `chaos`, it also injects
/// the abnormal orders a hot-swapped router can see (unknown requests and
/// workers, duplicate and out-of-order events, Stored chains with unknown
/// parents, `init` mid-run, live parameter changes).
pub fn drive(router: &mut dyn Router, cluster: &ClusterInfo, seed: u64, steps: usize, chaos: bool) -> Vec<Logged> {
    let mut rng = DetRng::new(seed);
    let mut h = Harness::new(cluster.clone());
    let bs = h.block_size();
    h.init(router);
    let has_encoders = cluster.workers.iter().any(|w| w.role == WorkerRole::Encode);
    let systems: Vec<Vec<u32>> = (0..4).map(|i| tokens(500 + i, 16 * (4 + 6 * i as usize) + 3)).collect();
    let mut flights: Vec<Flight> = Vec::new();
    let mut log = Vec::new();
    let mut next_id = 1u64;
    let params = router.params();

    for _ in 0..steps {
        h.advance_us(rng.below(20_000));
        match rng.below(20) {
            // Start a request.
            0..=5 => {
                let sys = &systems[rng.below(systems.len() as u64) as usize];
                let msg = tokens(next_id * 7, rng.below(120) as usize);
                let mut req = request(next_id, &concat(&[sys.clone(), msg]), bs);
                req.session = SessionId(rng.below(6));
                req.arrival_us = h.now;
                if rng.below(4) == 0 {
                    req.image_ids = (0..1 + rng.below(3)).map(|_| rng.below(10)).collect::<Vec<_>>().into();
                }
                if rng.below(3) == 0 {
                    req.expected_output_tokens = Some(1 + rng.below(400) as u32);
                }
                next_id += 1;
                let state = if !req.image_ids.is_empty() && has_encoders { 0 } else { 1 };
                flights.push(Flight { req, state, prefill_worker: None });
            }
            // Advance a request one step.
            6..=14 if !flights.is_empty() => {
                let i = rng.below(flights.len() as u64) as usize;
                let f = &mut flights[i];
                let stage = match f.state {
                    0 => Some(Stage::Encode),
                    1 => Some(Stage::Prefill),
                    3 => Some(Stage::Decode),
                    _ => None,
                };
                if let Some(stage) = stage {
                    let d = h.route(router, stage, &f.req);
                    for c in d.explain.iter().flat_map(|e| &e.candidates) {
                        if !c.terms.is_empty() {
                            let sum: f64 = c.terms.iter().map(|t| t.value).sum();
                            let tol = 1e-9 * c.cost.abs().max(1.0);
                            assert!((sum - c.cost).abs() < tol, "{}: terms do not add up: {c:?}", router.kind());
                        }
                        assert!(c.cost.is_finite(), "{}: non-finite cost {c:?}", router.kind());
                    }
                    log.push(Logged {
                        request: f.req.id,
                        stage,
                        worker: assigned(&d),
                        costs: d.explain.as_ref().map_or(Vec::new(), |e| {
                            e.candidates.iter().map(|c| (c.worker, c.overlap_blocks, c.cost, c.probability)).collect()
                        }),
                    });
                    match assigned(&d) {
                        None => {
                            flights.swap_remove(i);
                        }
                        Some(w) => {
                            let role = cluster.workers[w.index()].role;
                            assert!(h.cluster.workers[w.index()].alive, "routed to a dead worker");
                            let ok = match stage {
                                Stage::Encode => role.can_encode(),
                                Stage::Prefill => role.can_prefill(),
                                Stage::Decode => role.can_decode(),
                            };
                            assert!(ok, "{stage:?} routed to a {role:?} worker");
                            match stage {
                                Stage::Encode => {
                                    f.req.encode_worker = Some(w);
                                    f.state = 1;
                                }
                                Stage::Prefill => {
                                    f.req.prefill_worker = Some(w);
                                    f.prefill_worker = Some(w);
                                    f.state = 2;
                                }
                                Stage::Decode => f.state = 4,
                            }
                        }
                    }
                } else if f.state == 2 {
                    // Prefill finishes: the KV is stored on the prefill worker.
                    let w = f.prefill_worker.unwrap();
                    let blocks = f.req.block_hashes.to_vec();
                    h.event(router, RouterEvent::Kv(KvEvent::Stored { worker: w, parent: None, blocks }));
                    if cluster.workers[w.index()].role.can_decode() {
                        h.event(router, RouterEvent::FirstToken { request: f.req.id, worker: w });
                        f.state = 4;
                    } else {
                        h.event(router, RouterEvent::PrefillDone { request: f.req.id, worker: w });
                        f.state = 3;
                    }
                } else {
                    // Decoding: first token (again, harmlessly) then finish.
                    let id = f.req.id;
                    h.event(router, RouterEvent::FirstToken { request: id, worker: WorkerId(0) });
                    h.event(router, RouterEvent::Finished { request: id, output_tokens: 10 });
                    flights.swap_remove(i);
                }
            }
            // A request fails at whatever point it is.
            15 if !flights.is_empty() => {
                let i = rng.below(flights.len() as u64) as usize;
                let id = flights.swap_remove(i).req.id;
                h.event(router, RouterEvent::Failed { request: id });
            }
            // Evictions (some of blocks never stored there).
            16 => {
                let w = WorkerId(rng.below(cluster.workers.len() as u64) as u32);
                let sys = &systems[rng.below(systems.len() as u64) as usize];
                let hashes = lab_types::kv::compute_block_hashes(sys, bs as usize);
                let k = rng.below(hashes.len() as u64 + 1) as usize;
                let blocks = hashes[hashes.len() - k..].to_vec();
                h.event(router, RouterEvent::Kv(KvEvent::Removed { worker: w, blocks }));
            }
            // Kill or revive a worker; the engine fails its requests.
            17 if rng.below(4) == 0 => {
                let w = WorkerId(rng.below(cluster.workers.len() as u64) as u32);
                let alive = !h.cluster.workers[w.index()].alive;
                h.set_alive(router, w, alive);
                if !alive {
                    flights.retain(|f| {
                        let on_it = f.req.encode_worker == Some(w) || f.prefill_worker == Some(w);
                        if on_it {
                            router.on_event(h.now, &RouterEvent::Failed { request: f.req.id });
                        }
                        !on_it
                    });
                }
            }
            18 | 19 if chaos => chaos_step(router, &mut h, &mut rng, &params, bs),
            _ => {}
        }
    }
    // Wind down: everything still in flight finishes, workers come back.
    for f in flights.drain(..) {
        h.event(router, RouterEvent::Finished { request: f.req.id, output_tokens: 1 });
    }
    log
}

fn chaos_step(router: &mut dyn Router, h: &mut Harness, rng: &mut DetRng, params: &BTreeMap<String, f64>, bs: u32) {
    let n = h.cluster.workers.len() as u64;
    let ghost = RequestId(1_000_000 + rng.below(1000));
    let any_worker = WorkerId(rng.below(n + 3) as u32); // sometimes out of range
    match rng.below(9) {
        0 => h.event(router, RouterEvent::Finished { request: ghost, output_tokens: 3 }),
        1 => h.event(router, RouterEvent::FirstToken { request: ghost, worker: any_worker }),
        2 => h.event(router, RouterEvent::PrefillDone { request: ghost, worker: any_worker }),
        3 => h.event(router, RouterEvent::Failed { request: ghost }),
        4 => {
            // A chain whose parent the router has never heard of.
            let c = lab_types::kv::compute_block_hashes(&tokens(rng.below(50), 16 * 6), bs as usize);
            let blocks = c[3..].to_vec();
            h.event(router, RouterEvent::Kv(KvEvent::Stored { worker: any_worker, parent: Some(c[2]), blocks }));
        }
        5 => h.event(router, RouterEvent::Kv(KvEvent::Cleared { worker: any_worker })),
        6 => h.event(router, RouterEvent::WorkerStatus { worker: WorkerId(n as u32 + 5), alive: false }),
        7 => h.init(router),
        _ => {
            // Live-tune a random knob to a random in-range value.
            let descriptor = crate::descriptors().into_iter().find(|d| d.kind == router.kind()).unwrap();
            if !params.is_empty() {
                let p = &descriptor.params[rng.below(descriptor.params.len() as u64) as usize];
                let steps = ((p.max - p.min) / p.step).floor() as u64;
                let v = p.min + p.step * rng.below(steps + 1) as f64;
                // Keep the TTLs sane so expiry still happens within the run.
                let v = if p.name.contains("ttl") { v.min(600.0) } else { v };
                router.set_param(&p.name, v.clamp(p.min, p.max)).unwrap();
            }
        }
    }
}
