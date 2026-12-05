//! Exact timing checks against the analytic model (ARCHITECTURE §4.2-4.5).

mod common;

use common::*;
use lab_sim::{LinearPerfModel, PerfModel, Simulation};
use lab_types::*;

fn gpu4090() -> GpuSpec {
    builtin_gpu_catalog().into_iter().find(|g| g.name == "rtx-4090").unwrap()
}

/// `step_us` for the tiny scenario's card/model/engine.
fn step(sc: &Scenario, prefill: u32, decode: u32) -> u64 {
    LinearPerfModel.step_us(&gpu4090(), &sc.model, &sc.engine, prefill, decode)
}

fn only_record(sim: &Simulation) -> RequestRecord {
    let recs = records(sim);
    assert_eq!(recs.len(), 1, "{recs:?}");
    recs.into_iter().next().unwrap()
}

/// One request on an idle aggregated worker: TTFT and E2E follow the
/// formula exactly (chunked prefill, local first token, path latency both
/// ways, then one decode step per token).
#[test]
fn single_request_matches_formula() {
    let sc = tiny(3000, 100, 50, 1.0, 1, 10.0);
    let path = 200; // gw -> sw -> a, 100 us per hop
    let prefill = step(&sc, 2048, 0) + step(&sc, 1052, 0); // 3100 tokens in 2 chunks
    let decode = step(&sc, 0, 1);
    assert_eq!((prefill, decode), (205_300 + 105_700, 9_591));
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 60);
    assert!(sim.is_finished());
    let r = only_record(&sim);
    assert_eq!(r.status, RequestStatus::Completed);
    assert_eq!(r.timeline.arrival_us, S, "constant 1/s: first arrival after one gap");
    let a = r.timeline.arrival_us;
    assert_eq!(r.timeline.prefill_enqueue_us, Some(a + path));
    assert_eq!(r.timeline.prefill_start_us, Some(a + path));
    assert_eq!(r.timeline.prefill_end_us, Some(a + path + prefill));
    assert_eq!(r.ttft_us, Some(path + prefill + path));
    assert_eq!(r.timeline.first_token_us, Some(a + path + prefill + path));
    assert_eq!(r.e2e_us, Some(path + prefill + path + 49 * decode));
    assert_eq!(r.itl_mean_us, Some(decode as f64));
    assert_eq!(r.itl_max_us, Some(decode));
    assert_eq!((r.prompt_tokens, r.cached_tokens, r.output_tokens), (3100, 0, 50));
    let s = sim.summary();
    assert_eq!(s.totals.completed, 1);
    assert_eq!(s.itl_ms.count, 49);
    assert!((s.ttft_ms.mean - 311.4).abs() < 1e-9);
}

/// A second session with the same system prompt reuses its KV blocks: only
/// the uncached tail is prefilled, so TTFT drops accordingly.
#[test]
fn repeated_prefix_hits_cache() {
    let sc = tiny(3000, 100, 50, 0.2, 2, 10.0); // sessions 5 s apart
    let cold = 200 + step(&sc, 2048, 0) + step(&sc, 1052, 0) + 200;
    // 93 full blocks (2976 tokens) are pure system prompt; block 93 mixes in
    // the (session-specific) user message.
    let warm = 200 + step(&sc, 3100 - 2976, 0) + 200;
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 60);
    let recs = records(&sim);
    assert_eq!(recs.len(), 2);
    assert_eq!((recs[0].cached_tokens, recs[0].ttft_us), (0, Some(cold)));
    assert_eq!((recs[1].cached_tokens, recs[1].ttft_us), (2976, Some(warm)));
    let s = sim.summary();
    assert!((s.cache_hit_ratio - 2976.0 / 6200.0).abs() < 1e-12);
}

/// Prompt blocks become shareable when the prefill completes -- not when
/// the request finishes: a second session arriving while the first is
/// still decoding hits the shared system prompt.
#[test]
fn prompt_blocks_shareable_right_after_prefill() {
    let sc = tiny(3000, 100, 500, 2.0, 2, 10.0); // 0.5 s apart; 500 tokens take ~5 s
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 60);
    let recs = records(&sim);
    assert!(recs[1].timeline.prefill_start_us < recs[0].timeline.finish_us, "overlap");
    assert_eq!(recs[1].cached_tokens, 2976);
}

/// Blocks are shareable only once computed: two prompts with the same
/// prefix arriving together both pay the full prefill.
#[test]
fn concurrent_prompts_both_pay_prefill() {
    let sc = tiny(3000, 100, 50, 1000.0, 2, 10.0); // 1 ms apart
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 60);
    let recs = records(&sim);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].cached_tokens, 0);
    assert_eq!(recs[1].cached_tokens, 0, "second prompt cannot hit blocks still being computed");
    // ...and both prompts' blocks were stored once (deduplicated).
    let s = sim.summary();
    assert_eq!(s.workers[0].prefill_tokens, 6200);
}

fn disagg(mut sc: Scenario) -> Scenario {
    sc.workers = vec![
        WorkerConfig { name: None, node: "a".into(), gpu: 0, role: WorkerRole::Prefill },
        WorkerConfig { name: None, node: "b".into(), gpu: 0, role: WorkerRole::Decode },
    ];
    sc
}

fn fixed_pd() -> Box<Fixed> {
    Box::new(Fixed { encode: WorkerId(9), prefill: WorkerId(0), decode: WorkerId(1) })
}

/// Disaggregated hand-off: KV transfer time = path latency + bytes * 8 /
/// bandwidth, and the whole TTFT adds up hop by hop.
#[test]
fn kv_transfer_time_scales_with_bandwidth() {
    let bytes = 3100u64 * 131072;
    let mut xfer = Vec::new();
    for bw in [1.0, 10.0] {
        let sc = disagg(tiny(3000, 100, 50, 1.0, 1, bw));
        let prefill = step(&sc, 2048, 0) + step(&sc, 1052, 0);
        let decode = step(&sc, 0, 1);
        let mut sim = Simulation::new(sc, fixed_pd()).unwrap();
        run_checked(&mut sim, 60);
        let r = only_record(&sim);
        assert_eq!(r.status, RequestStatus::Completed, "{:?}", r.error);
        assert_eq!(r.kv_transfer_bytes, bytes);
        assert_eq!((r.prefill_worker, r.decode_worker), (Some(WorkerId(0)), Some(WorkerId(1))));
        let t = r.timeline.transfer_end_us.unwrap() - r.timeline.transfer_start_us.unwrap();
        let expected = 200 + (bytes as f64 * 8.0 / (bw * 1e9) * 1e6).ceil() as u64; // a -> sw -> b
        assert_eq!(t, expected, "bw {bw}");
        // gw->a, prefill, a->gw (PrefillDone), gw->b, KV pull, 1st decode step, b->gw
        assert_eq!(r.ttft_us, Some(200 + prefill + 200 + 200 + expected + decode + 200));
        assert_eq!(r.e2e_us.unwrap() - r.ttft_us.unwrap(), 49 * decode);
        xfer.push(t);
    }
    let ratio = (xfer[0] - 200) as f64 / (xfer[1] - 200) as f64;
    assert!((ratio - 10.0).abs() < 1e-4, "{ratio}");
}

/// Concurrent transfers share links: two simultaneous KV pulls over the
/// same links each get half the bandwidth.
#[test]
fn concurrent_transfers_share_bandwidth() {
    // Two big prompts 1 ms apart over 1 Gb/s: the first pull (~32 s) is
    // still running when the second prefill finishes (~3 s later), so the
    // second pull gets half of each link for its whole life.
    let sc = disagg(tiny(30000, 100, 50, 1000.0, 2, 1.0));
    let mut sim = Simulation::new(sc, fixed_pd()).unwrap();
    run_checked(&mut sim, 300);
    let recs = records(&sim);
    assert_eq!(recs.len(), 2);
    let (a, b) = (&recs[0].timeline, &recs[1].timeline);
    assert!(b.transfer_start_us.unwrap() < a.transfer_end_us.unwrap(), "pulls overlap");
    let da = a.transfer_end_us.unwrap() - a.transfer_start_us.unwrap();
    let db = b.transfer_end_us.unwrap() - b.transfer_start_us.unwrap();
    let bits = 30100.0 * 131072.0 * 8.0;
    assert_eq!(da, 200 + (bits / 1e9 * 1e6f64).ceil() as u64);
    assert_eq!(db, 200 + (bits / 0.5e9 * 1e6f64).ceil() as u64);
}

/// Chunked-prefill interference: on an aggregated worker a long prefill
/// shares steps with ongoing decodes and stretches their ITL; with a
/// disaggregated pair the decode worker never prefills, so ITL stays flat.
#[test]
fn chunked_prefill_interference() {
    let mk = || {
        let mut sc = tiny(6000, 10, 200, 2.0, 20, 10.0);
        // Unique prompts: no cache hits soften the effect.
        sc.workload.classes[0].system_prompts.count = 10_000;
        sc
    };
    let decode_1 = step(&mk(), 0, 1);
    let chunk = step(&mk(), 2048, 0);

    let mut agg = Simulation::new(mk(), Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut agg, 300);
    let agg_itl = agg.summary().itl_ms;

    let mut dis = Simulation::new(disagg(mk()), fixed_pd()).unwrap();
    run_checked(&mut dis, 300);
    let dis_s = dis.summary();
    assert_eq!(dis_s.totals.completed, 20);
    let dis_itl = dis_s.itl_ms;

    // Aggregated: some token waited for a whole 2048-token prefill chunk.
    assert!(agg_itl.max * 1000.0 >= chunk as f64, "agg max ITL {} ms vs chunk {} us", agg_itl.max, chunk);
    // Disaggregated: ITL is a decode step (batch of a few), nothing more.
    assert!(dis_itl.max * 1000.0 < 1.5 * decode_1 as f64, "disagg max ITL {} ms", dis_itl.max);
    assert!(agg_itl.p99 > 5.0 * dis_itl.p99, "agg p99 {} vs disagg p99 {}", agg_itl.p99, dis_itl.p99);
}

/// The router's decode-side cache matters: a decode worker that already has
/// the prompt prefix pulls only the missing tokens.
#[test]
fn decode_side_cache_reduces_transfer() {
    let sc = disagg(tiny(3000, 100, 50, 0.2, 2, 10.0));
    let mut sim = Simulation::new(sc, fixed_pd()).unwrap();
    run_checked(&mut sim, 60);
    let recs = records(&sim);
    assert_eq!(recs[0].kv_transfer_bytes, 3100 * 131072);
    // 2976 tokens of system prompt are already on the decode worker.
    assert_eq!(recs[1].kv_transfer_bytes, (3100 - 2976) * 131072);
    // Prefill side hit too.
    assert_eq!(recs[1].cached_tokens, 2976);
}

/// Metrics points add up to the run totals, and every latency sample lands
/// in exactly one point.
#[test]
fn metrics_points_add_up() {
    let mut sc = load_preset("homelab-3pc");
    sc.duration_s = Some(60.0);
    let mut sim = Simulation::new(sc, Box::new(RoundRobin::default())).unwrap();
    run_checked(&mut sim, 600);
    let t = sim.now().div_ceil(S) * S + S;
    sim.run_until(t);
    let s = sim.summary();
    let pts = sim.metrics();
    assert_eq!(pts.len() as u64, t / S);
    for (i, p) in pts.iter().enumerate() {
        assert_eq!(p.seq, i as u64);
        assert_eq!(p.t_us, (i as u64 + 1) * S);
    }
    let sum = |f: &dyn Fn(&MetricsPoint) -> u64| pts.iter().map(f).sum::<u64>();
    assert_eq!(sum(&|p| p.arrivals as u64), s.totals.arrived);
    assert_eq!(sum(&|p| p.completions as u64), s.totals.completed);
    assert_eq!(sum(&|p| p.failures as u64), s.totals.failed + s.totals.rejected);
    assert_eq!(sum(&|p| p.ttft_ms.count as u64), s.ttft_ms.count as u64);
    assert_eq!(sum(&|p| p.itl_ms.count as u64), s.itl_ms.count as u64);
    assert_eq!(sum(&|p| p.e2e_ms.count as u64), s.e2e_ms.count as u64);
    let out: f64 = pts.iter().map(|p| p.output_tps).sum();
    assert!((out - s.totals.output_tokens as f64).abs() < 1e-6);
    // Every completion has exactly output_tokens - 1 gaps.
    let gaps: u64 = s.totals.output_tokens - s.totals.completed;
    assert_eq!(s.itl_ms.count as u64, gaps);
}
