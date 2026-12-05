//! The central claim of the project, checked end to end: on a prefix-heavy
//! workload, KV-aware routing reuses far more KV cache than cache-blind
//! policies, and that shows up as lower time to first token.

mod common;

use common::*;
use lab_server::headless::{compare, RunOptions};
use lab_types::*;

fn runs(id: &str, kinds: &[&str]) -> Vec<RunSummary> {
    let sc = preset(id);
    let routers: Vec<RouterConfig> = kinds.iter().map(|k| config(k)).collect();
    compare(&sc, &routers, &RunOptions::default()).unwrap()
}

#[test]
fn kv_beats_cache_blind_routing_on_rack_prefix_heavy() {
    let r = runs("rack-prefix-heavy", &["kv", "round-robin", "random"]);
    let (kv, blind) = (&r[0], &r[1..]);
    for b in blind {
        let what = format!("kv vs {}", b.router.kind);
        assert_eq!(b.totals.failed + b.totals.rejected + kv.totals.failed + kv.totals.rejected, 0, "{what}");
        assert!(
            kv.cache_hit_ratio >= b.cache_hit_ratio + 0.10,
            "{what}: cache hit {:.3} vs {:.3}",
            kv.cache_hit_ratio,
            b.cache_hit_ratio
        );
        assert!(kv.ttft_ms.p50 <= 0.8 * b.ttft_ms.p50, "{what}: TTFT p50 {:.0} vs {:.0} ms", kv.ttft_ms.p50, b.ttft_ms.p50);
        assert!(kv.ttft_ms.p95 <= 0.8 * b.ttft_ms.p95, "{what}: TTFT p95 {:.0} vs {:.0} ms", kv.ttft_ms.p95, b.ttft_ms.p95);
        assert!(kv.goodput_rps >= b.goodput_rps, "{what}: goodput {:.2} vs {:.2}", kv.goodput_rps, b.goodput_rps);
    }
}

/// The same holds, less dramatically, on the homelab preset (where the
/// description promises it).
#[test]
fn kv_beats_round_robin_on_homelab() {
    let r = runs("homelab-3pc", &["kv", "round-robin"]);
    assert!(r[0].cache_hit_ratio > r[1].cache_hit_ratio + 0.05, "{} vs {}", r[0].cache_hit_ratio, r[1].cache_hit_ratio);
    assert!(r[0].ttft_ms.p95 < r[1].ttft_ms.p95, "{} vs {}", r[0].ttft_ms.p95, r[1].ttft_ms.p95);
}

/// `steady-chat` is what the always-on demo runs, and its description makes
/// promises: comfortable under kv, visibly worse (but stable) under
/// round-robin, best under kv-plus. Checked on the first two hours the demo
/// plays (seeds 42 and 43, the full 3600 s each).
#[test]
fn steady_chat_keeps_its_promises() {
    let sc = preset("steady-chat");
    assert_eq!((sc.workload.classes.len(), sc.duration_s, sc.router.kind.as_str()), (1, Some(3600.0), "kv"));
    assert!(matches!(sc.workload.arrival, Arrival::Poisson { .. }), "constant-rate Poisson arrivals");
    let routers: Vec<RouterConfig> = ["kv", "round-robin", "kv-plus"].iter().map(|k| config(k)).collect();
    for seed in [sc.seed, sc.seed + 1] {
        let r = compare(&sc, &routers, &RunOptions { seed: Some(seed), ..Default::default() }).unwrap();
        let (kv, rr, kvp) = (&r[0], &r[1], &r[2]);
        let what = format!("seed {seed}");
        for s in &r {
            assert_eq!(s.totals.failed + s.totals.rejected, 0, "{what}: {}", s.router.kind);
        }
        assert!(kv.sla_ok_ratio >= 0.99, "{what}: kv SLA ok {:.3}", kv.sla_ok_ratio);
        // Stable: a round-robin whose queue ran away would be far below this.
        assert!((0.85..0.99).contains(&rr.sla_ok_ratio), "{what}: rr SLA ok {:.3}", rr.sla_ok_ratio);
        assert!(rr.ttft_ms.p99 > 1.5 * kv.ttft_ms.p99, "{what}: TTFT p99 rr {:.0} vs kv {:.0} ms", rr.ttft_ms.p99, kv.ttft_ms.p99);
        assert!(kv.ttft_ms.p99 > 2.0 * kvp.ttft_ms.p99, "{what}: TTFT p99 kv {:.0} vs kv-plus {:.0} ms", kv.ttft_ms.p99, kvp.ttft_ms.p99);
        assert!(
            rr.cache_hit_ratio + 0.05 < kv.cache_hit_ratio && kv.cache_hit_ratio + 0.05 < kvp.cache_hit_ratio,
            "{what}: cache hit rr {:.3} < kv {:.3} < kv-plus {:.3}",
            rr.cache_hit_ratio,
            kv.cache_hit_ratio,
            kvp.cache_hit_ratio
        );
    }
}
