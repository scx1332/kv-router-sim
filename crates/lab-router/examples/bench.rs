//! Timing check for the hot paths. Run with
//!
//! ```text
//! cargo run --release -p lab-router --example bench
//! ```
//!
//! Scenario: 32 aggregated workers, block size 16, an indexer holding
//! about two million (worker, block) entries, and 500-block (8 000-token)
//! prompts that share a 100-block system prompt with many cached sessions.

use lab_router::indexer::RadixIndexer;
use lab_router::testkit::*;
use lab_types::kv::{compute_block_hashes, extend_block_hashes};
use lab_types::*;
use std::time::Instant;

const WORKERS: usize = 32;
const BS: usize = 16;

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p) as usize]
}

/// A session's prompt: one of 50 system prompts (100 blocks) + private blocks.
fn session_tokens(session: u64, blocks: usize) -> Vec<u32> {
    concat(&[tokens(10_000 + session % 50, 100 * BS), tokens(session, (blocks - 100) * BS)])
}

fn main() {
    // ------------------------------------------------ indexer at scale
    let mut idx = RadixIndexer::new(WORKERS);
    let sessions = 8_000u64;
    let chains: Vec<Vec<BlockHash>> =
        (0..sessions).map(|s| compute_block_hashes(&session_tokens(s, 250), BS)).collect();
    let t = Instant::now();
    let mut stored = 0u64;
    for (s, c) in chains.iter().enumerate() {
        // Each session cached on one worker, popular ones on a second too;
        // stored in chunks as an engine would announce them.
        let homes = if s % 4 == 0 { 2 } else { 1 };
        for k in 0..homes {
            let w = WorkerId(((s * 7 + k * 13) % WORKERS) as u32);
            for (i, chunk) in c.chunks(32).enumerate() {
                let parent = if i == 0 { None } else { Some(c[i * 32 - 1]) };
                idx.store(w, parent, chunk);
                stored += chunk.len() as u64;
            }
        }
    }
    let store_s = t.elapsed().as_secs_f64();
    println!(
        "indexer: stored {stored} (worker, block) entries -> {} distinct blocks in {:.0} ms ({:.1} M entries/s)",
        idx.num_nodes(),
        store_s * 1e3,
        stored as f64 / store_s / 1e6
    );

    // find_matches on 500-block prompts, cycling through 4 000 different
    // prompts so the tree is not hot in the CPU cache.
    let continue_with = |prefix: &[BlockHash], seed: u64| -> Vec<BlockHash> {
        let mut q = prefix.to_vec();
        q.extend(extend_block_hashes(q.last().copied(), &tokens(seed, (500 - prefix.len()) * BS), BS));
        q
    };
    let deep: Vec<Vec<BlockHash>> = (0..4_000).map(|s| continue_with(&chains[s * 2], 900_000 + s as u64)).collect();
    let shallow: Vec<Vec<BlockHash>> = (0..4_000).map(|s| continue_with(&chains[s * 2][..100], 800_000 + s as u64)).collect();
    let misses: Vec<Vec<BlockHash>> = (0..4_000).map(|s| compute_block_hashes(&tokens(700_000 + s, 500 * BS), BS)).collect();
    for (name, qs) in [
        ("session hit: 250 of 500 blocks on 1-2 workers, 100 on ~24", &deep),
        ("system-prompt hit: 100 of 500 blocks on ~24 workers", &shallow),
        ("miss", &misses),
    ] {
        let n = 40_000;
        let t = Instant::now();
        let mut sink = 0u64;
        for i in 0..n {
            sink += idx.find_matches(&qs[i % qs.len()]).0.iter().map(|&x| x as u64).sum::<u64>();
        }
        println!(
            "find_matches, 500-block prompt, {name}: {:.2} us (checksum {sink})",
            t.elapsed().as_secs_f64() * 1e6 / n as f64
        );
    }
    println!("indexer memory (estimate): {:.0} MB", idx.approx_bytes() as f64 / 1e6);

    // Worker death on the big tree.
    let mut idx2 = idx.clone();
    let t = Instant::now();
    idx2.clear_worker(WorkerId(3));
    println!(
        "clear_worker (Cleared / death) on a {}-node tree: {:.2} ms",
        idx.num_nodes(),
        t.elapsed().as_secs_f64() * 1e3
    );
    // Evicting everything, chain by chain, tail first.
    let t = Instant::now();
    let mut removed = 0u64;
    for (s, c) in chains.iter().enumerate() {
        let homes = if s % 4 == 0 { 2 } else { 1 };
        for k in 0..homes {
            let w = WorkerId(((s * 7 + k * 13) % WORKERS) as u32);
            let rev: Vec<BlockHash> = c.iter().rev().copied().collect();
            idx2.remove(w, &rev);
            removed += c.len() as u64;
        }
    }
    let rm_s = t.elapsed().as_secs_f64();
    println!(
        "remove: {removed} entries in {:.0} ms ({:.1} M/s), {} nodes left",
        rm_s * 1e3,
        removed as f64 / rm_s / 1e6,
        idx2.num_nodes()
    );

    // ------------------------------------------------ route() end to end
    let cluster = star(BS as u32, &[WorkerRole::Aggregated; WORKERS], "rtx-4090");
    // 500-block prompts continuing cached sessions (so overlaps are real).
    let reqs: Vec<RouteRequest> =
        (0..2_000u64).map(|i| request(i, &session_tokens(i * 3 % sessions, 500), BS as u32)).collect();
    for (kind, params) in [
        ("kv", vec![]),
        ("kv", vec![("router_temperature", 0.5)]),
        ("kv", vec![("use_kv_events", 0.0)]),
        ("kv-plus", vec![]),
        ("least-loaded", vec![]),
        ("round-robin", vec![]),
    ] {
        let cfg = RouterConfig {
            kind: kind.into(),
            seed: 1,
            params: params.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        };
        let mut r = lab_router::build_router(&cfg).unwrap();
        let mut h = Harness::new(cluster.clone());
        h.init(r.as_mut());
        // Prime the router's indexer with the same cache contents.
        for (s, c) in chains.iter().enumerate() {
            let homes = if s % 4 == 0 { 2 } else { 1 };
            for k in 0..homes {
                let w = WorkerId(((s * 7 + k * 13) % WORKERS) as u32);
                h.event(r.as_mut(), RouterEvent::Kv(KvEvent::Stored { worker: w, parent: None, blocks: c.clone() }));
            }
        }
        // Steady state: ~4 requests in flight per worker.
        let in_flight = 4 * WORKERS;
        let mut lat = Vec::with_capacity(20_000);
        for i in 0..20_000usize {
            let mut q = reqs[i % reqs.len()].clone();
            q.id = RequestId(i as u64);
            h.advance_us(1_000);
            let t = Instant::now();
            let d = h.route(r.as_mut(), Stage::Prefill, &q);
            lat.push(t.elapsed().as_secs_f64() * 1e6);
            std::hint::black_box(&d);
            h.event(r.as_mut(), RouterEvent::FirstToken { request: q.id, worker: WorkerId(0) });
            if i >= in_flight {
                h.event(r.as_mut(), RouterEvent::Finished { request: RequestId((i - in_flight) as u64), output_tokens: 1 });
            }
        }
        let mean = lat.iter().sum::<f64>() / lat.len() as f64;
        let label = format!("{kind} {params:?}");
        println!(
            "route(), 500-block prompt, 32 workers, {label:<42} mean {mean:6.2} us  p50 {:6.2}  p99 {:6.2}",
            pct(&mut lat, 0.5),
            pct(&mut lat, 0.99)
        );
    }
}
