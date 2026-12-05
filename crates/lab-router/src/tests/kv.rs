//! The KV-aware routers end to end: overlap vs load, the crossover point,
//! temperature, approximate mode, disaggregated stages, encode affinity,
//! failures, hot-swap priming, and `kv-plus`.

use super::*;
use crate::kv::KvRouter;
use WorkerRole::*;

const BS: u32 = 16;

/// Tell the router `worker` caches the first `n` blocks of `req`.
fn cache_prefix(h: &Harness, r: &mut dyn Router, worker: u32, req: &RouteRequest, n: usize) {
    let blocks = req.block_hashes[..n].to_vec();
    h.event(r, RouterEvent::Kv(KvEvent::Stored { worker: WorkerId(worker), parent: None, blocks }));
}

fn finish(h: &Harness, r: &mut dyn Router, req: &RouteRequest) {
    h.event(r, RouterEvent::Finished { request: req.id, output_tokens: 10 });
}

#[test]
fn equal_load_longest_overlap_wins() {
    let h = Harness::new(aggregated(4));
    let mut r = build("kv", 1);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 320), BS); // 20 blocks
    for (w, n) in [(0, 5), (1, 15), (2, 10)] {
        cache_prefix(&h, r.as_mut(), w, &req, n);
    }
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert_eq!(worker_of(&d), WorkerId(1));
    let overlaps: Vec<u32> = explain_of(&d).candidates.iter().map(|c| c.overlap_blocks).collect();
    assert_eq!(overlaps, vec![5, 15, 10, 0]);
    // cost = (20 - overlap) + 20 incoming active blocks.
    let costs: Vec<f64> = explain_of(&d).candidates.iter().map(|c| c.cost).collect();
    assert_eq!(costs, vec![35.0, 25.0, 30.0, 40.0]);
    let names: Vec<&str> = row(&d, WorkerId(0)).terms.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "active_prefill_blocks",
            "incoming_prompt_blocks",
            "overlap_credit",
            "prefill_clamp",
            "active_decode_blocks",
            "incoming_active_blocks",
            "active_request_blocks"
        ]
    );
}

#[test]
fn fractional_prompt_blocks_and_partial_block() {
    let h = Harness::new(aggregated(1));
    let mut r = build("kv", 1);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 100), BS); // 6 full blocks + 4 tokens
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    let c = row(&d, WorkerId(0));
    assert_eq!(term(c, "incoming_prompt_blocks"), 100.0 / 16.0);
    assert_eq!(term(c, "incoming_active_blocks"), 7.0);
    // The next identical request shares the 6 pinned blocks but not the partial one.
    let mut again = req.clone();
    again.id = RequestId(2);
    let d = h.route(r.as_mut(), Stage::Prefill, &again);
    let c = row(&d, WorkerId(0));
    assert_eq!(term(c, "active_prefill_blocks"), 100.0 / 16.0, "first request still owes its prompt");
    assert_eq!(term(c, "active_decode_blocks"), 7.0);
    assert_eq!(term(c, "incoming_active_blocks"), 1.0);
}

/// Two workers; w0 caches 40 of the prompt's 62.5 blocks. With extra load
/// L blocks on w0: cost(w0) = (62.5 - 40) + 63 + L = 85.5 + L, and
/// cost(w1) = 62.5 + 63 = 125.5. Crossover: L = 40 = overlap_score_credit
/// * overlap_blocks -- a cache hit is worth exactly the blocks it saves.
#[test]
fn enough_load_overcomes_the_overlap_and_the_crossover_is_the_overlap() {
    let req = request(1000, &tokens(1, 1000), BS); // 62 full blocks + 8 tokens
    for (load, prefill_outstanding, want, want_w0_cost) in [
        (39, false, Some(0), 124.5),
        (40, false, None, 125.5), // exact tie
        (41, false, Some(1), 126.5),
        // While the background request is still prefilling it counts twice:
        // L owed prefill blocks + L pinned blocks. Crossover at L = 20.
        (19, true, Some(0), 123.5),
        (21, true, Some(1), 127.5),
    ] {
        let mut h = Harness::new(aggregated(2));
        let mut r = build("kv", 7);
        h.init(r.as_mut());
        cache_prefix(&h, r.as_mut(), 0, &req, 40);
        // Put L blocks of unrelated work on w0 (w1 down meanwhile).
        h.set_alive(r.as_mut(), WorkerId(1), false);
        let bg = request(1, &tokens(77, 16 * load), BS);
        assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &bg)), WorkerId(0));
        if !prefill_outstanding {
            h.event(r.as_mut(), RouterEvent::FirstToken { request: bg.id, worker: WorkerId(0) });
        }
        h.set_alive(r.as_mut(), WorkerId(1), true);

        let d = h.route(r.as_mut(), Stage::Prefill, &req);
        assert_eq!(row(&d, WorkerId(0)).cost, want_w0_cost, "L = {load}");
        assert_eq!(row(&d, WorkerId(1)).cost, 125.5);
        match want {
            Some(w) => assert_eq!(worker_of(&d), WorkerId(w), "L = {load}"),
            None => assert!(explain_of(&d).note.as_ref().unwrap().contains("tie"), "L = {load}"),
        }
    }
}

#[test]
fn temperature_zero_is_deterministic_and_high_is_near_uniform() {
    let req = request(1, &tokens(1, 320), BS);
    let run = |t: f64| -> ([u32; 4], Vec<f64>) {
        let h = Harness::new(aggregated(4));
        let mut r = build_with("kv", 3, &[("router_temperature", t)]);
        h.init(r.as_mut());
        for (w, n) in [(1, 5), (2, 10), (3, 20)] {
            cache_prefix(&h, r.as_mut(), w, &req, n);
        }
        let mut counts = [0u32; 4];
        let mut probs = Vec::new();
        for _ in 0..4000 {
            let d = h.route(r.as_mut(), Stage::Prefill, &req);
            counts[worker_of(&d).index()] += 1;
            probs = explain_of(&d).candidates.iter().filter_map(|c| c.probability).collect();
            finish(&h, r.as_mut(), &req); // keep the load constant
        }
        (counts, probs)
    };
    let (cold, p) = run(0.0);
    assert_eq!(cold, [0, 0, 0, 4000]);
    assert!(p.is_empty(), "argmin reports no probabilities");
    let (warm, p) = run(0.1);
    assert!(warm[3] > 3900, "{warm:?}");
    assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    // costs 40, 35, 30, 20 -> normalised 1, .75, .5, 0; p ∝ exp(-norm / 0.1)
    let want = crate::selector::softmax_probabilities(&[40.0, 35.0, 30.0, 20.0], 0.1);
    assert_eq!(p, want);
    let (hot, p) = run(100.0);
    assert!(hot.iter().all(|&c| (900..1100).contains(&c)), "{hot:?}");
    assert!(p.iter().all(|&x| (x - 0.25).abs() < 0.01));
}

#[test]
fn approximate_mode_predicts_from_its_own_decisions_and_forgets_after_ttl() {
    let mut h = Harness::new(aggregated(3));
    let mut r = build_with("kv", 5, &[("use_kv_events", 0.0), ("ttl_secs", 120.0)]);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 320), BS);
    // KV events are ignored in this mode.
    cache_prefix(&h, r.as_mut(), 2, &req, 20);
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert!(explain_of(&d).candidates.iter().all(|c| c.overlap_blocks == 0));
    let first = worker_of(&d);
    h.event(r.as_mut(), RouterEvent::FirstToken { request: req.id, worker: first });
    finish(&h, r.as_mut(), &req);
    // The router now predicts `first` caches the prompt.
    h.advance_us(60 * US_PER_S);
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert_eq!(worker_of(&d), first);
    assert_eq!(row(&d, first).overlap_blocks, 20);
    finish(&h, r.as_mut(), &req);
    // ... until ttl_secs after the last time it sent the prompt there.
    h.advance_us(120 * US_PER_S - 1);
    let d = h.route(r.as_mut(), Stage::Prefill, &req); // refreshes again
    assert_eq!(row(&d, first).overlap_blocks, 20);
    finish(&h, r.as_mut(), &req);
    h.advance_us(120 * US_PER_S);
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert!(explain_of(&d).candidates.iter().all(|c| c.overlap_blocks == 0), "prediction expired");
}

#[test]
fn switching_kv_events_live_starts_from_scratch() {
    let h = Harness::new(aggregated(2));
    let mut r = build("kv", 5);
    h.init(r.as_mut());
    let req = request(1, &tokens(1, 160), BS);
    cache_prefix(&h, r.as_mut(), 1, &req, 10);
    r.set_param("use_kv_events", 0.0).unwrap();
    let d = h.route(r.as_mut(), Stage::Prefill, &req);
    assert!(explain_of(&d).candidates.iter().all(|c| c.overlap_blocks == 0));
    r.set_param("use_kv_events", 1.0).unwrap();
    cache_prefix(&h, r.as_mut(), 1, &req, 10);
    finish(&h, r.as_mut(), &req);
    assert_eq!(worker_of(&h.route(r.as_mut(), Stage::Prefill, &req)), WorkerId(1));
}

#[test]
fn disaggregated_stages_use_their_own_terms() {
    let h = Harness::new(disaggregated(2, 2));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    let mut req = request(1, &tokens(1, 320), BS);
    cache_prefix(&h, &mut r, 1, &req, 20);
    cache_prefix(&h, &mut r, 3, &req, 20);
    // Prefill: prefill workers only, prefill term only, overlap credited.
    let d = h.route(&mut r, Stage::Prefill, &req);
    assert_eq!(worker_of(&d), WorkerId(1));
    let c = row(&d, WorkerId(1));
    assert_eq!(c.terms.len(), 4);
    assert_eq!(c.cost, 0.0, "fully cached prompt: no prefill work");
    assert_eq!(row(&d, WorkerId(0)).cost, 20.0);
    assert_eq!(r.ledger().active_blocks(WorkerId(1)), 0, "prefill-only workers pin nothing in the ledger");
    h.event(&mut r, RouterEvent::PrefillDone { request: req.id, worker: WorkerId(1) });
    assert_eq!(r.ledger().active_requests(WorkerId(1)), 0);
    // Decode: decode workers, decode terms only, no overlap credit -- w3's
    // cache does not make it cheaper.
    req.prefill_worker = Some(WorkerId(1));
    let d = h.route(&mut r, Stage::Decode, &req);
    assert_eq!(row(&d, WorkerId(3)).overlap_blocks, 20);
    assert_eq!(row(&d, WorkerId(3)).cost, row(&d, WorkerId(2)).cost);
    let dw = worker_of(&d);
    assert_eq!(row(&d, dw).terms.len(), 3);
    assert_eq!(r.ledger().active_blocks(dw), 20);
    // A second request prefers the other, emptier decode worker.
    let mut req2 = request(2, &tokens(2, 320), BS);
    req2.prefill_worker = Some(WorkerId(0));
    let d2 = worker_of(&h.route(&mut r, Stage::Decode, &req2));
    assert_ne!(d2, dw);
    for q in [&req, &req2] {
        h.event(&mut r, RouterEvent::FirstToken { request: q.id, worker: dw });
        h.event(&mut r, RouterEvent::Finished { request: q.id, output_tokens: 3 });
    }
    assert!(r.ledger().is_idle());
}

#[test]
fn encode_stage_prefers_the_encoder_that_saw_the_images() {
    let h = Harness::new(epd_cluster());
    let mut r = KvRouter::new(false, 2);
    h.init(&mut r);
    let mut a = request(1, &tokens(1, 64), BS);
    a.image_ids = vec![10, 11].into();
    let e = worker_of(&h.route(&mut r, Stage::Encode, &a));
    assert_eq!(r.ledger().encode_images(e), 2);
    h.route(&mut r, Stage::Prefill, &a);
    assert_eq!(r.ledger().encode_images(e), 0, "encoding over once prefill is routed");
    // Two of b's three images were encoded on e: cost 0 + 3 - 2 = 1 there,
    // 0 + 3 - 0 = 3 on the other encoder.
    let mut b = request(2, &tokens(2, 64), BS);
    b.image_ids = vec![11, 10, 12].into();
    let d = h.route(&mut r, Stage::Encode, &b);
    assert_eq!(worker_of(&d), e);
    assert_eq!(term(row(&d, e), "cached_images"), -2.0);
    assert_eq!(row(&d, e).cost, 1.0);
    assert_eq!(r.ledger().encode_images(e), 1, "only the uncached image is owed");
    // A new image: e still owes one image, the other encoder is idle.
    let mut c = request(3, &tokens(3, 64), BS);
    c.image_ids = vec![99].into();
    assert_ne!(worker_of(&h.route(&mut r, Stage::Encode, &c)), e);
}

/// `embedding_cache_images` sizes the router's guess of each encoder's cache.
#[test]
fn embedding_cache_size_is_a_knob() {
    let h = Harness::new(epd_cluster());
    let mut r = build_with("kv", 2, &[("embedding_cache_images", 1.0)]);
    h.init(r.as_mut());
    let mut a = request(1, &tokens(1, 64), BS);
    a.image_ids = vec![10, 11].into();
    let e = worker_of(&h.route(r.as_mut(), Stage::Encode, &a));
    h.route(r.as_mut(), Stage::Prefill, &a);
    // Room for one image: 11 is remembered, 10 is not.
    let mut b = request(2, &tokens(2, 64), BS);
    b.image_ids = vec![10, 11].into();
    let d = h.route(r.as_mut(), Stage::Encode, &b);
    assert_eq!(term(row(&d, e), "cached_images"), -1.0);
    // 0 = no image affinity at all.
    r.set_param("embedding_cache_images", 0.0).unwrap();
    let d = h.route(r.as_mut(), Stage::Encode, &b);
    assert_eq!(term(row(&d, e), "cached_images"), 0.0);
}

#[test]
fn worker_death_and_revival_forget_its_cache_and_load() {
    let mut h = Harness::new(aggregated(2));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    let req = request(1, &tokens(1, 320), BS);
    cache_prefix(&h, &mut r, 0, &req, 20);
    assert_eq!(worker_of(&h.route(&mut r, Stage::Prefill, &req)), WorkerId(0));
    h.set_alive(&mut r, WorkerId(0), false);
    assert_eq!(r.ledger().active_requests(WorkerId(0)), 0);
    assert_eq!(r.indexer().tree().blocks_on(WorkerId(0)), 0);
    // A delayed Stored from before the death must not resurrect the cache.
    cache_prefix(&h, &mut r, 0, &req, 20);
    assert_eq!(r.indexer().tree().blocks_on(WorkerId(0)), 0);
    h.set_alive(&mut r, WorkerId(0), true);
    let d = h.route(&mut r, Stage::Prefill, &request(2, &tokens(1, 320), BS));
    assert_eq!(row(&d, WorkerId(0)).overlap_blocks, 0);
    // The engine's late Failed for the request on the dead worker is harmless.
    h.event(&mut r, RouterEvent::Failed { request: req.id });
}

#[test]
fn hot_swap_priming_in_any_order_rebuilds_the_index() {
    let h = Harness::new(aggregated(2));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    let req = request(1, &tokens(1, 320), BS);
    let b = req.block_hashes.to_vec();
    // The engine primes the new router chunk by chunk, tail first.
    for (from, to) in [(15, 20), (10, 15), (5, 10)] {
        let ev = KvEvent::Stored { worker: WorkerId(1), parent: Some(b[from - 1]), blocks: b[from..to].to_vec() };
        h.event(&mut r, RouterEvent::Kv(ev));
        let d = h.route(&mut r, Stage::Prefill, &request(50 + from as u64, &tokens(1, 320), BS));
        assert_eq!(row(&d, WorkerId(1)).overlap_blocks, 0, "no prefix yet");
    }
    cache_prefix(&h, &mut r, 1, &req, 5);
    let d = h.route(&mut r, Stage::Prefill, &req);
    assert_eq!(row(&d, WorkerId(1)).overlap_blocks, 20);
    assert_eq!(r.indexer().tree().num_nodes(), 20);
}

#[test]
fn init_again_mid_run_keeps_what_still_holds() {
    let h = Harness::new(aggregated(3));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    let req = request(1, &tokens(1, 320), BS);
    cache_prefix(&h, &mut r, 2, &req, 20);
    let w = worker_of(&h.route(&mut r, Stage::Prefill, &req));
    assert_eq!(w, WorkerId(2));
    h.init(&mut r); // same cluster
    assert_eq!(r.ledger().active_requests(WorkerId(2)), 1);
    assert_eq!(r.indexer().tree().blocks_on(WorkerId(2)), 20);
    // The cluster shrinks: worker 2's state goes.
    let small = aggregated(2);
    r.init(&small);
    assert_eq!(r.ledger().tracked_requests(), 0);
    assert_eq!(r.indexer().tree().num_nodes(), 0);
    finish(&h, &mut r, &req);
}

#[test]
fn requests_that_never_finish_expire() {
    let mut h = Harness::new(aggregated(2));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    for i in 0..10 {
        h.route(&mut r, Stage::Prefill, &request(i, &tokens(i, 100), BS));
    }
    assert_eq!(r.ledger().tracked_requests(), 10);
    h.advance_us(300 * US_PER_S);
    h.event(&mut r, RouterEvent::Failed { request: RequestId(12345) }); // any call runs the expiry
    assert!(r.ledger().is_idle());
}

// ------------------------------------------------------------------ kv-plus

/// w0 = RTX 3060 (2 500 prefill tok/s), w1 = RTX 4090 (10 000).
fn mixed_cards() -> ClusterInfo {
    let mut b = ClusterBuilder::new(BS);
    let sw = b.node("sw", NodeKind::Switch);
    b.link(NodeId(0), sw, 10.0, 100);
    for (i, g) in ["rtx-3060", "rtx-4090"].iter().enumerate() {
        let host = b.node(&format!("pc-{i}"), NodeKind::Host);
        b.link(host, sw, 10.0, 100);
        b.worker(host, Aggregated, gpu(g));
    }
    b.build()
}

#[test]
fn kv_plus_prefers_the_faster_card() {
    let req = request(1, &tokens(1, 2000), BS);
    // kv: both cards look identical.
    let h = Harness::new(mixed_cards());
    let mut kv = build("kv", 1);
    h.init(kv.as_mut());
    let d = h.route(kv.as_mut(), Stage::Prefill, &req);
    assert_eq!(row(&d, WorkerId(0)).cost, row(&d, WorkerId(1)).cost);
    // kv-plus: the 4090 prefills 4x faster.
    let mut plus = build_with("kv-plus", 1, &[("network_aware_decode", 0.0)]);
    h.init(plus.as_mut());
    let d = h.route(plus.as_mut(), Stage::Prefill, &req);
    assert_eq!(worker_of(&d), WorkerId(1));
    let (slow, fast) = (row(&d, WorkerId(0)), row(&d, WorkerId(1)));
    // 2000 tokens at 2500 vs 10 000 tok/s; idle cards: no wait, no stall.
    assert!((term(slow, "incoming_prompt_s") - 0.8).abs() < 1e-9);
    assert!((term(fast, "incoming_prompt_s") - 0.2).abs() < 1e-9);
    assert_eq!((term(fast, "queue_wait_s"), term(fast, "prefill_stall_s")), (0.0, 0.0));
    assert!((fast.cost - 0.2).abs() < 1e-9);
    // Under sustained load the fast card takes the larger share.
    let mut shares = [0; 2];
    for i in 2..60 {
        shares[worker_of(&h.route(plus.as_mut(), Stage::Prefill, &request(i, &tokens(i, 2000), BS))).index()] += 1;
    }
    assert!(shares[1] > 2 * shares[0], "{shares:?}");
}

/// `mixed_cards` with a batch cap of 4 sequences per worker.
fn mixed_cards_batch_4() -> ClusterInfo {
    let mut c = mixed_cards();
    for w in &mut c.workers {
        w.max_batch_size = 4;
    }
    c
}

/// Route a 160-token prompt and report its first token at once, so it is
/// decoding (it owes no prefill) until it finishes.
fn route_decoding(h: &Harness, r: &mut dyn Router, id: u64) -> RouteDecision {
    let req = request(id, &tokens(id, 160), BS);
    let d = h.route(r, Stage::Prefill, &req);
    h.event(r, RouterEvent::FirstToken { request: req.id, worker: worker_of(&d) });
    d
}

/// Below its batch cap the fast card is cheapest; once its batch is full the
/// next request would queue, and kv-plus sends it to the idle slow card
/// instead. Without `queue_wait` it keeps piling onto the fast card.
#[test]
fn kv_plus_does_not_queue_on_a_full_card_while_another_has_room() {
    let h = Harness::new(mixed_cards_batch_4());
    // interference off isolates the queue term.
    let mut r = build_with("kv-plus", 1, &[("interference", 0.0)]);
    h.init(r.as_mut());
    // 160 tokens: 0.016 s on the 4090 (w1) vs 0.064 s on the 3060 (w0).
    for i in 1..=4 {
        assert_eq!(worker_of(&route_decoding(&h, r.as_mut(), i)), WorkerId(1), "request {i}");
    }
    let d = route_decoding(&h, r.as_mut(), 5);
    assert_eq!(worker_of(&d), WorkerId(0), "the 4090's batch is full");
    // One request ahead of us on the 4090; a full batch of 4 frees a slot
    // every 256 tokens * (1/110 s) * (1 + 0.03 * 3) / 4.
    let slot = 256.0 / 110.0 * 1.09 / 4.0;
    assert!((term(row(&d, WorkerId(1)), "queue_wait_s") - slot).abs() < 1e-9);
    assert_eq!(term(row(&d, WorkerId(0)), "queue_wait_s"), 0.0);
    // The old end-to-end ranking: no queue term, the answer's decode time
    // counted in full. The 4090 still looks cheaper with a full batch.
    let mut e2e = build_with("kv-plus", 1, &[("interference", 0.0), ("queue_wait", 0.0), ("decode_time_weight", 1.0)]);
    h.init(e2e.as_mut());
    for i in 1..=6 {
        assert_eq!(worker_of(&route_decoding(&h, e2e.as_mut(), i)), WorkerId(1), "request {i}");
    }
}

/// The prefill stall: a cache miss avoids a card whose batch is busy (its
/// prefill would pause every sequence there), a cache hit stays.
#[test]
fn kv_plus_keeps_misses_off_busy_cards_and_hits_at_home() {
    let h = Harness::new(aggregated(2));
    let mut r = build("kv-plus", 1);
    h.init(r.as_mut());
    let home = request(100, &tokens(100, 320), BS);
    cache_prefix(&h, r.as_mut(), 0, &home, 20);
    // Six sequences decoding on w0 (their prompts were cached there).
    for i in 1..=6 {
        cache_prefix(&h, r.as_mut(), 0, &request(i, &tokens(i, 160), BS), 10);
        assert_eq!(worker_of(&route_decoding(&h, r.as_mut(), i)), WorkerId(0));
    }
    // A miss (160 tokens, 0.016 s): 6 sequences would wait on w0.
    let d = route_decoding(&h, r.as_mut(), 7);
    assert_eq!(worker_of(&d), WorkerId(1));
    assert!((term(row(&d, WorkerId(0)), "prefill_stall_s") - 6.0 * 0.016).abs() < 1e-9);
    assert_eq!(term(row(&d, WorkerId(1)), "prefill_stall_s"), 0.0);
    // A full hit on w0 computes nothing there: no stall, it stays home.
    let d = h.route(r.as_mut(), Stage::Prefill, &home);
    assert_eq!(worker_of(&d), WorkerId(0));
    assert_eq!(term(row(&d, WorkerId(0)), "prefill_stall_s"), 0.0);
}

/// At the decode stage, below the batch cap, the batch slowdown spreads
/// decodes: a busy fast card stops being cheaper than an idle slow one.
#[test]
fn kv_plus_spreads_decodes_by_batch_slowdown() {
    let mut b = ClusterBuilder::new(BS);
    let host = b.node("pc", NodeKind::Host);
    b.link(NodeId(0), host, 10.0, 100);
    b.worker(host, Prefill, gpu("rtx-4090"));
    b.worker(host, Decode, gpu("rtx-5090")); // 150 tok/s, slope 0.025
    b.worker(host, Decode, gpu("rtx-3090")); // 75 tok/s, slope 0.035
    let h = Harness::new(b.build());
    let mut r = build("kv-plus", 1);
    h.init(r.as_mut());
    let mut placed = [0; 3];
    for i in 0..12 {
        let mut req = request(i, &tokens(i, 160), BS);
        req.prefill_worker = Some(WorkerId(0));
        let d = h.route(r.as_mut(), Stage::Decode, &req);
        let w = worker_of(&d);
        // One step per sequence already there: 256 tok * slope / decode_tps.
        let per = if w == WorkerId(1) { 256.0 * 0.025 / 150.0 } else { 256.0 * 0.035 / 75.0 };
        assert!((term(row(&d, w), "batch_slowdown_s") - placed[w.index()] as f64 * per).abs() < 1e-9);
        placed[w.index()] += 1;
    }
    // Per extra sequence the 5090 costs 0.043 s, the 3090 0.119 s: about
    // 2.8 times as many go to the 5090, but both get work.
    assert!(placed[1] > 2 * placed[2] && placed[2] > 0, "{placed:?}");
}

/// pc-a holds the prefill worker w0 and decode worker w1; pc-b holds decode
/// worker w2, two 10 Gbit/s hops away.
fn split_hosts() -> ClusterInfo {
    let mut b = ClusterBuilder::new(BS);
    let sw = b.node("sw", NodeKind::Switch);
    b.link(NodeId(0), sw, 10.0, 100);
    let a = b.node("pc-a", NodeKind::Host);
    let bb = b.node("pc-b", NodeKind::Host);
    b.link(a, sw, 10.0, 100);
    b.link(bb, sw, 10.0, 100);
    b.worker(a, Prefill, gpu("rtx-4090"));
    b.worker(a, Decode, gpu("rtx-4090"));
    b.worker(bb, Decode, gpu("rtx-4090"));
    b.build()
}

#[test]
fn kv_plus_prefers_the_nearer_decode_worker_with_either_unit() {
    let mut req = request(1, &tokens(1, 1000), BS);
    req.prefill_worker = Some(WorkerId(0));
    for card_speed in [0.0, 1.0] {
        let h = Harness::new(split_hosts());
        let mut r = build_with("kv-plus", 1, &[("card_speed_normalisation", card_speed)]);
        h.init(r.as_mut());
        let d = h.route(r.as_mut(), Stage::Decode, &req);
        assert_eq!(worker_of(&d), WorkerId(1), "card_speed = {card_speed}");
        let name = if card_speed == 1.0 { "kv_transfer_s" } else { "kv_transfer_blocks" };
        assert!(term(row(&d, WorkerId(2)), name) > 5.0 * term(row(&d, WorkerId(1)), name));
        // If the remote decode worker already caches the prompt, nothing
        // needs to move there: it wins.
        let mut r = build_with("kv-plus", 1, &[("card_speed_normalisation", card_speed)]);
        h.init(r.as_mut());
        cache_prefix(&h, r.as_mut(), 2, &req, 62);
        let mut req = req.clone();
        req.prompt_tokens = 62 * BS; // exactly the cached blocks
        let d = h.route(r.as_mut(), Stage::Decode, &req);
        assert_eq!(term(row(&d, WorkerId(2)), name), 0.0);
        assert_eq!(worker_of(&d), WorkerId(2));
    }
    // kv (and kv-plus with the switch off) cannot tell the two apart.
    for mut r in [build("kv", 1), build_with("kv-plus", 1, &[("network_aware_decode", 0.0)])] {
        let h = Harness::new(split_hosts());
        h.init(r.as_mut());
        let d = h.route(r.as_mut(), Stage::Decode, &req);
        assert_eq!(row(&d, WorkerId(1)).cost, row(&d, WorkerId(2)).cost);
    }
}

/// With both extensions off, kv-plus makes exactly kv's decisions with
/// exactly kv's costs, over long mixed runs.
#[test]
fn kv_plus_with_switches_off_is_kv() {
    for cluster in [epd_cluster(), split_hosts(), mixed_cards(), star(16, &[Prefill, Aggregated, Decode], "l40s")] {
        for seed in 0..3 {
            let mut kv = build_with("kv", seed, &[("router_temperature", 0.3 * seed as f64)]);
            let mut plus = build_with(
                "kv-plus",
                seed,
                &[("card_speed_normalisation", 0.0), ("network_aware_decode", 0.0), ("router_temperature", 0.3 * seed as f64)],
            );
            let a = drive(kv.as_mut(), &cluster, 100 + seed, 800, false);
            let b = drive(plus.as_mut(), &cluster, 100 + seed, 800, false);
            assert!(a.len() > 100);
            assert_eq!(a, b);
        }
    }
}

/// The snippet in README.md, with `kv` standing in for "your router".
#[test]
fn readme_example_compiles_and_holds() {
    let h = Harness::new(aggregated(4));
    let mut r = KvRouter::new(false, 1);
    h.init(&mut r);
    let req = request(1, &tokens(1, 320), 16);
    h.store(&mut r, WorkerId(2), &req); // w2 caches the prompt
    assert_eq!(assigned(&h.route(&mut r, Stage::Prefill, &req)), Some(WorkerId(2)));
}
