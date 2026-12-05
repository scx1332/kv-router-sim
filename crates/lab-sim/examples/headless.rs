//! Run a scenario headless with a trivial round-robin router and print the
//! run summary.
//!
//! ```text
//! cargo run --release -p lab-sim --example headless -- scenarios/homelab-3pc.toml [sim_seconds] [seed] [--series]
//! ```
//!
//! `--series` also prints the metrics time series in 30 s buckets.
//! `--log` keeps the event log on and drains it (plus a snapshot) every
//! simulated second, like the dashboard server does -- to measure that cost.
//! `sim_seconds` defaults to the scenario's `duration_s` (or 300). The run
//! continues past `duration_s` until in-flight requests drain (at most 10
//! more minutes). Prints the wall-clock time and the speed-up
//! (simulated seconds per wall-clock second).

use lab_sim::{parse_scenario_toml, Simulation};
use lab_types::*;
use std::time::Instant;

/// Rotates through the alive workers eligible for each stage. Uses only what
/// a real router sees (the cluster view), like Dynamo's default policy.
struct RoundRobin {
    next: [usize; 3],
}

impl Router for RoundRobin {
    fn kind(&self) -> &str {
        "round-robin (example)"
    }
    fn init(&mut self, _cluster: &ClusterInfo) {}
    fn route(&mut self, stage: Stage, _req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        let ok = |w: &WorkerInfo| match stage {
            Stage::Encode => w.role.can_encode(),
            // Send prefill to dedicated prefill workers when there are any.
            Stage::Prefill => {
                let has_prefill = ctx.cluster.workers_where(|w| w.role == WorkerRole::Prefill).next().is_some();
                if has_prefill {
                    w.role == WorkerRole::Prefill
                } else {
                    w.role.can_prefill()
                }
            }
            Stage::Decode => w.role.can_decode(),
        };
        let eligible: Vec<WorkerId> = ctx.cluster.workers_where(ok).map(|w| w.id).collect();
        if eligible.is_empty() {
            return RouteDecision::reject("no eligible worker");
        }
        let slot = &mut self.next[stage as usize];
        let w = eligible[*slot % eligible.len()];
        *slot = slot.wrapping_add(1);
        RouteDecision::assign(w)
    }
    fn on_event(&mut self, _now: SimTime, _event: &RouterEvent) {}
}

fn main() {
    let mut args: Vec<String> = std::env::args().collect();
    let series = args.iter().any(|a| a == "--series");
    let log = args.iter().any(|a| a == "--log");
    args.retain(|a| a != "--series" && a != "--log");
    let Some(path) = args.get(1) else {
        eprintln!("usage: headless <scenario.toml> [sim_seconds] [seed]");
        std::process::exit(2);
    };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("cannot read {path}: {e}");
        std::process::exit(1)
    });
    let mut scenario = parse_scenario_toml(&text).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    if let Some(secs) = args.get(2).and_then(|s| s.parse::<f64>().ok()) {
        scenario.duration_s = Some(secs);
    }
    if let Some(seed) = args.get(3).and_then(|s| s.parse::<u64>().ok()) {
        scenario.seed = seed;
    }
    let duration_s = scenario.duration_s.unwrap_or(300.0);
    scenario.duration_s = Some(duration_s);

    let mut sim = Simulation::new(scenario, Box::new(RoundRobin { next: [0; 3] })).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    sim.set_event_log(log);

    let start = Instant::now();
    let end = (duration_s * 1e6) as u64;
    let drain_limit = end + 600 * US_PER_S;
    let mut t = 0;
    let mut logged = 0usize;
    while !sim.is_finished() && t < drain_limit {
        t += US_PER_S;
        sim.run_until(t);
        if log {
            logged += sim.drain_events().len();
            std::hint::black_box(sim.snapshot(200));
        }
    }
    let wall = start.elapsed().as_secs_f64();
    if series {
        print_series(sim.metrics(), 30);
    }
    print_summary(&sim.summary());
    let sim_s = sim.now() as f64 / 1e6;
    if log {
        println!("\nevent log: {logged} events drained");
    }
    println!(
        "\nwall clock {:.3} s for {:.0} simulated s  ->  speed-up {:.0}x real time{}",
        wall,
        sim_s,
        sim_s / wall.max(1e-9),
        if sim.is_finished() { "" } else { "  (did not drain)" }
    );
}

fn pcts(name: &str, p: &Pcts) {
    println!(
        "  {name:<5} n={:<7} mean {:>8.1}  p50 {:>8.1}  p95 {:>8.1}  p99 {:>8.1}  max {:>8.1}  (ms)",
        p.count, p.mean, p.p50, p.p95, p.p99, p.max
    );
}

fn print_summary(s: &RunSummary) {
    let t = &s.totals;
    println!("scenario {}  router {}  simulated {:.0} s", s.scenario, s.router.kind, s.sim_duration_s);
    println!(
        "  sessions {}  arrived {}  completed {}  failed {}  rejected {}  in flight {}",
        t.sessions_started, t.arrived, t.completed, t.failed, t.rejected, t.in_flight
    );
    println!(
        "  throughput {:.2} req/s  {:.0} output tok/s  goodput {:.2} req/s  SLA ok {:.1}%  cache hit {:.1}%",
        s.requests_per_s,
        s.output_tps,
        s.goodput_rps,
        s.sla_ok_ratio * 100.0,
        s.cache_hit_ratio * 100.0
    );
    println!(
        "  prompt tokens {}  cached {}  output tokens {}  KV transferred {:.2} GB",
        t.prompt_tokens,
        t.cached_tokens,
        t.output_tokens,
        t.kv_transfer_bytes as f64 / 1e9
    );
    pcts("TTFT", &s.ttft_ms);
    pcts("ITL", &s.itl_ms);
    pcts("E2E", &s.e2e_ms);
    println!("  workers:");
    for w in &s.workers {
        println!(
            "    {:<22} util {:>5.1}%  completed {:>6}  out tok {:>9}  prefill tok {:>10}  cached tok {:>10}",
            w.name,
            w.util * 100.0,
            w.completed,
            w.output_tokens,
            w.prefill_tokens,
            w.cached_tokens
        );
    }
}

/// Aggregate the 1-second metrics points into `bucket`-point rows.
fn print_series(points: &[MetricsPoint], bucket: usize) {
    println!(
        "{:>6} {:>7} {:>7} {:>9} {:>7} {:>8} {:>9} {:>9} {:>8} {:>6}  worker util %",
        "t[s]", "arr/s", "done/s", "in_flight", "queued", "out_tps", "ttft_p95", "ttft_max", "itl_p95", "sla%"
    );
    for chunk in points.chunks(bucket) {
        let n = chunk.len() as f64;
        let last = chunk.last().unwrap();
        let arr: u32 = chunk.iter().map(|p| p.arrivals).sum();
        let done: u32 = chunk.iter().map(|p| p.completions).sum();
        let out: f64 = chunk.iter().map(|p| p.output_tps).sum::<f64>() / n;
        let max_of = |f: &dyn Fn(&MetricsPoint) -> f64| chunk.iter().map(f).fold(0.0, f64::max);
        let ok: f64 = chunk.iter().map(|p| p.sla_ok_ratio.unwrap_or(0.0) * p.completions as f64).sum();
        let utils: Vec<String> = (0..last.workers.len())
            .map(|w| format!("{:.0}", chunk.iter().map(|p| p.workers[w].util).sum::<f64>() / n * 100.0))
            .collect();
        println!(
            "{:>6.0} {:>7.2} {:>7.2} {:>9} {:>7} {:>8.0} {:>9.0} {:>9.0} {:>8.1} {:>6.1}  {}",
            last.t_us as f64 / 1e6,
            arr as f64 / n,
            done as f64 / n,
            last.in_flight,
            last.queued,
            out,
            max_of(&|p| p.ttft_ms.p95),
            max_of(&|p| p.ttft_ms.max),
            max_of(&|p| p.itl_ms.p95),
            if done > 0 { ok / done as f64 * 100.0 } else { 0.0 },
            utils.join(" ")
        );
    }
}
