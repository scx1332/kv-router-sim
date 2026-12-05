//! Plain-text reports for the CLI: one run, a router comparison, the router
//! catalogue and the preset list. Pure functions from data to `String`, so
//! they are easy to test and the CLI stays a thin shell.

use crate::headless::router_label;
use crate::presets::Presets;
use lab_types::*;
use std::fmt::Write as _;

/// Milliseconds with a precision that suits their size.
fn ms(x: f64) -> String {
    if x < 10.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.0}")
    }
}

fn pct(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

/// `routerlab run`: everything in a `RunSummary`, readably.
pub fn summary_text(s: &RunSummary, arrivals_s: f64) -> String {
    let t = &s.totals;
    let mut o = String::new();
    let _ = writeln!(o, "scenario   {}", s.scenario);
    let _ = writeln!(o, "router     {}", router_label(&s.router.kind, &s.router.params));
    let _ = writeln!(
        o,
        "simulated  {:.0} s (arrivals for {:.0} s, then drained){}",
        s.sim_duration_s,
        arrivals_s,
        if t.in_flight > 0 { format!(" -- {} requests still in flight at the drain limit", t.in_flight) } else { String::new() }
    );
    let _ = writeln!(
        o,
        "requests   {} arrived in {} sessions: {} completed, {} failed, {} rejected",
        t.arrived, t.sessions_started, t.completed, t.failed, t.rejected
    );
    let _ = writeln!(
        o,
        "throughput {:.2} req/s, {:.0} output tok/s; goodput {:.2} req/s (SLA ok {})",
        s.requests_per_s,
        s.output_tps,
        s.goodput_rps,
        pct(s.sla_ok_ratio)
    );
    let _ = writeln!(
        o,
        "KV cache   hit ratio {} ({} of {} prompt tokens cached); {:.2} GB KV transferred",
        pct(s.cache_hit_ratio),
        t.cached_tokens,
        t.prompt_tokens,
        t.kv_transfer_bytes as f64 / 1e9
    );
    let _ = writeln!(o);
    let _ = writeln!(o, "{:<14}{:>8}{:>9}{:>9}{:>9}{:>9}{:>9}", "latency (ms)", "count", "mean", "p50", "p95", "p99", "max");
    for (name, p) in [("TTFT", &s.ttft_ms), ("ITL", &s.itl_ms), ("E2E", &s.e2e_ms)] {
        let _ = writeln!(
            o,
            "{:<14}{:>8}{:>9}{:>9}{:>9}{:>9}{:>9}",
            name,
            p.count,
            ms(p.mean),
            ms(p.p50),
            ms(p.p95),
            ms(p.p99),
            ms(p.max)
        );
    }
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "{:<22}{:>7}{:>11}{:>13}{:>14}{:>13}{:>8}",
        "worker", "util", "completed", "output tok", "prefill tok", "cached tok", "hit"
    );
    for w in &s.workers {
        let seen = w.prefill_tokens + w.cached_tokens;
        let hit = if seen > 0 { pct(w.cached_tokens as f64 / seen as f64) } else { "-".into() };
        let _ = writeln!(
            o,
            "{:<22}{:>7}{:>11}{:>13}{:>14}{:>13}{:>8}",
            w.name,
            pct(w.util),
            w.completed,
            w.output_tokens,
            w.prefill_tokens,
            w.cached_tokens,
            hit
        );
    }
    o
}

/// `routerlab compare`: one row per router, the headline metrics side by
/// side.
pub fn compare_table(runs: &[RunSummary], arrivals_s: f64, seed: u64) -> String {
    let mut o = String::new();
    if let Some(first) = runs.first() {
        let _ = writeln!(o, "{}  --  arrivals for {:.0} s, seed {}, then drained", first.scenario, arrivals_s, seed);
    }
    let labels: Vec<String> = runs.iter().map(|r| router_label(&r.router.kind, &r.router.params)).collect();
    let lw = labels.iter().map(|l| l.len()).max().unwrap_or(6).max(6) + 2;
    let _ = writeln!(
        o,
        "{:<lw$}{:^23}  {:^20}  {:>8}{:>7}{:>8}{:>7}{:>7}{:>7}{:>7}",
        "",
        "TTFT ms",
        "ITL ms",
        "out",
        "req/s",
        "goodput",
        "SLA",
        "cache",
        "done",
        "fail"
    );
    let _ = writeln!(
        o,
        "{:<lw$}{:>7}{:>8}{:>8}  {:>6}{:>7}{:>7}  {:>8}{:>7}{:>8}{:>7}{:>7}{:>7}{:>7}",
        "router", "p50", "p95", "p99", "p50", "p95", "p99", "tok/s", "", "req/s", "ok", "hit", "", ""
    );
    for (r, label) in runs.iter().zip(&labels) {
        let t = &r.totals;
        let _ = writeln!(
            o,
            "{:<lw$}{:>7}{:>8}{:>8}  {:>6}{:>7}{:>7}  {:>8.0}{:>7.2}{:>8.2}{:>7}{:>7}{:>7}{:>7}",
            label,
            ms(r.ttft_ms.p50),
            ms(r.ttft_ms.p95),
            ms(r.ttft_ms.p99),
            ms(r.itl_ms.p50),
            ms(r.itl_ms.p95),
            ms(r.itl_ms.p99),
            r.output_tps,
            r.requests_per_s,
            r.goodput_rps,
            format!("{:.0}%", r.sla_ok_ratio * 100.0),
            format!("{:.0}%", r.cache_hit_ratio * 100.0),
            t.completed,
            t.failed + t.rejected + t.in_flight,
        );
    }
    if runs.iter().any(|r| r.totals.in_flight > 0) {
        let _ = writeln!(o, "(fail includes requests still in flight at the drain limit)");
    }
    o
}

/// `routerlab run --series S`: the metrics time series aggregated into
/// `bucket_s`-second rows -- how load, latency and queues evolve.
///
/// Per row: rates and `out_tps` are bucket averages; `in_flight` and
/// `queued` are the values at the end of the bucket; `ttft_p50` is the
/// median of the per-sample medians, `ttft_p95` / `itl_p95` the worst
/// per-sample value; `running per worker` is the bucket mean.
pub fn series_text(points: &[MetricsPoint], sample_interval_us: u64, bucket_s: f64) -> String {
    let per = ((bucket_s * 1e6 / sample_interval_us.max(1) as f64).round() as usize).max(1);
    let mut o = String::new();
    let _ = writeln!(
        o,
        "{:>7}{:>8}{:>8}{:>10}{:>8}{:>9}{:>10}{:>10}{:>9}{:>7}{:>7}  running per worker",
        "t[s]", "arr/s", "done/s", "in_flight", "queued", "out_tps", "ttft_p50", "ttft_p95", "itl_p95", "sla%", "hit%"
    );
    for chunk in points.chunks(per) {
        let n = chunk.len() as f64;
        let last = chunk.last().expect("chunks are non-empty");
        let dt_s = n * sample_interval_us as f64 / 1e6;
        let arr: u32 = chunk.iter().map(|p| p.arrivals).sum();
        let done: u32 = chunk.iter().map(|p| p.completions).sum();
        let ok: f64 = chunk.iter().map(|p| p.sla_ok_ratio.unwrap_or(0.0) * p.completions as f64).sum();
        let out = chunk.iter().map(|p| p.output_tps).sum::<f64>() / n;
        // Percentiles cannot be merged exactly; the median and worst of the
        // per-interval values are a fair picture of a bucket.
        let mut p50s: Vec<f64> = chunk.iter().filter(|p| p.ttft_ms.count > 0).map(|p| p.ttft_ms.p50).collect();
        p50s.sort_by(f64::total_cmp);
        let p50 = p50s.get(p50s.len() / 2).copied().unwrap_or(0.0);
        let max_of = |f: &dyn Fn(&MetricsPoint) -> f64| chunk.iter().map(f).fold(0.0, f64::max);
        let hits: Vec<f64> = chunk.iter().filter_map(|p| p.cache_hit_ratio).collect();
        let hit = if hits.is_empty() { 0.0 } else { hits.iter().sum::<f64>() / hits.len() as f64 };
        let running: Vec<String> = (0..last.workers.len())
            .map(|w| format!("{:.0}", chunk.iter().map(|p| p.workers[w].running as f64).sum::<f64>() / n))
            .collect();
        let _ = writeln!(
            o,
            "{:>7.0}{:>8.2}{:>8.2}{:>10}{:>8}{:>9.0}{:>10}{:>10}{:>9}{:>7.1}{:>7.1}  {}",
            last.t_us as f64 / 1e6,
            arr as f64 / dt_s,
            done as f64 / dt_s,
            last.in_flight,
            last.queued,
            out,
            ms(p50),
            ms(max_of(&|p| p.ttft_ms.p95)),
            ms(max_of(&|p| p.itl_ms.p95)),
            if done > 0 { ok / done as f64 * 100.0 } else { 0.0 },
            hit * 100.0,
            running.join(" ")
        );
    }
    o
}

/// Wrap `text` at `width` columns, every line prefixed with `indent`.
fn wrap(text: &str, width: usize, indent: &str) -> String {
    let mut out = String::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            out.push_str(indent);
            out.push_str(&line);
            out.push('\n');
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push_str(indent);
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// `routerlab routers`: every policy, its knobs and their defaults.
pub fn routers_text(descriptors: &[RouterDescriptor]) -> String {
    let mut o = String::new();
    for d in descriptors {
        let _ = writeln!(o, "{} -- {}", d.kind, d.title);
        o.push_str(&wrap(&d.description, 76, "    "));
        if d.params.is_empty() {
            let _ = writeln!(o, "    (no parameters)");
        }
        for p in &d.params {
            let _ = writeln!(o, "    {:<38} default {:<7} range [{}, {}]", p.name, p.default, p.min, p.max);
            o.push_str(&wrap(&p.description, 70, "        "));
        }
        let _ = writeln!(o);
    }
    o
}

/// `routerlab scenarios`: the presets of a directory.
pub fn scenarios_text(presets: &Presets) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "presets in {}:", presets.dir.display());
    for p in &presets.list {
        let sc = &p.scenario;
        let workers = lab_sim::build_cluster(sc).map(|c| c.workers.len()).unwrap_or(0);
        let _ = writeln!(o);
        let _ = writeln!(o, "{} -- {}", p.id, sc.name);
        let _ = writeln!(
            o,
            "    {} workers, default router {}, arrivals for {}",
            workers,
            router_label(&sc.router.kind, &sc.router.params),
            sc.duration_s.map_or("ever (until stopped)".to_string(), |d| format!("{d:.0} s")),
        );
        o.push_str(&wrap(&sc.description, 76, "    "));
    }
    for (path, e) in &presets.errors {
        let _ = writeln!(o, "\nFAILED to load {}:\n    {}", path.display(), e.replace('\n', "\n    "));
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping() {
        assert_eq!(wrap("a bb ccc dddd", 6, "> "), "> a bb\n> ccc\n> dddd\n");
        assert_eq!(wrap("", 6, "> "), "");
    }

    #[test]
    fn routers_listing_mentions_every_knob() {
        let d = lab_router::descriptors();
        let text = routers_text(&d);
        for desc in &d {
            assert!(text.contains(&desc.kind));
            for p in &desc.params {
                assert!(text.contains(&p.name), "{}", p.name);
            }
        }
    }
}
