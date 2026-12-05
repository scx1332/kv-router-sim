//! Headless runs: a scenario under one router, as fast as the engine goes,
//! to completion. Used by `routerlab run`, `routerlab compare` and
//! `POST /api/compare`.
//!
//! "To completion" means: arrivals stop at the scenario's `duration_s`, then
//! the requests still in flight are allowed to finish (bounded by
//! [`DRAIN_LIMIT_S`], so an overloaded run cannot go on forever). The
//! summary therefore covers the whole life of every request that arrived.

use lab_sim::Simulation;
use lab_types::*;
use std::time::{Duration, Instant};

/// Arrival window used when the scenario has no `duration_s` ("run until
/// stopped") and none was given.
pub const DEFAULT_DURATION_S: f64 = 300.0;
/// After arrivals stop, wait at most this much simulated time for the
/// requests in flight to finish.
pub const DRAIN_LIMIT_S: f64 = 600.0;

/// Why a headless run did not produce a summary.
#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    /// Bad scenario, options or router configuration.
    Invalid(String),
    /// The run exceeded its wall-clock budget.
    TooSlow(String),
    /// The engine or a router panicked.
    Panicked(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Invalid(m) | RunError::TooSlow(m) | RunError::Panicked(m) => f.write_str(m),
        }
    }
}

impl From<RunError> for String {
    fn from(e: RunError) -> String {
        e.to_string()
    }
}

/// Options shared by every run of a comparison.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Overrides `Scenario::duration_s`.
    pub duration_s: Option<f64>,
    /// Overrides `Scenario::seed`.
    pub seed: Option<u64>,
    /// Abort a run that takes longer than this in wall-clock time.
    pub wall_budget: Option<Duration>,
}

/// Apply the overrides; the result always has a `duration_s`.
pub fn prepare(scenario: &Scenario, opts: &RunOptions) -> Result<Scenario, RunError> {
    let mut sc = scenario.clone();
    if let Some(d) = opts.duration_s {
        if !(d.is_finite() && d > 0.0) {
            return Err(RunError::Invalid(format!("duration must be a positive number of seconds (got {d})")));
        }
        sc.duration_s = Some(d);
    }
    if sc.duration_s.is_none() {
        sc.duration_s = Some(DEFAULT_DURATION_S);
    }
    if let Some(seed) = opts.seed {
        sc.seed = seed;
    }
    Ok(sc)
}

/// Run `scenario` (already [`prepare`]d) under `router` to completion.
pub fn run(scenario: Scenario, router: &RouterConfig, wall_budget: Option<Duration>) -> Result<RunSummary, RunError> {
    run_sim(scenario, router, wall_budget).map(|sim| sim.summary())
}

/// Like [`run`], but returns the finished simulation (for its metrics
/// series, records, ...).
pub fn run_sim(scenario: Scenario, router: &RouterConfig, wall_budget: Option<Duration>) -> Result<Simulation, RunError> {
    let r = lab_router::build_router(router).map_err(RunError::Invalid)?;
    let duration_s = scenario.duration_s.unwrap_or(DEFAULT_DURATION_S);
    let mut sim = Simulation::new(scenario, r).map_err(|e| RunError::Invalid(e.to_string()))?;
    // Nobody reads the event log here; skip the cost of filling it.
    sim.set_event_log(false);
    let started = Instant::now();
    let limit = ((duration_s + DRAIN_LIMIT_S) * 1e6) as SimTime;
    while !sim.is_finished() && sim.now() < limit {
        sim.run_until((sim.now() + US_PER_S).min(limit));
        if wall_budget.is_some_and(|b| started.elapsed() > b) {
            return Err(RunError::TooSlow(format!(
                "router `{}`: run exceeded the wall-clock budget of {:.0} s at {:.0} simulated s; \
                 use a shorter duration",
                router.kind,
                wall_budget.unwrap_or_default().as_secs_f64(),
                sim.now() as f64 / 1e6
            )));
        }
    }
    Ok(sim)
}

/// Run the same scenario under every router, one OS thread per router
/// (runs are independent and deterministic, so parallelism changes nothing
/// but the wall-clock time). Results are in the order of `routers`.
pub fn compare(scenario: &Scenario, routers: &[RouterConfig], opts: &RunOptions) -> Result<Vec<RunSummary>, RunError> {
    if routers.is_empty() {
        return Err(RunError::Invalid("no routers to compare".into()));
    }
    let sc = prepare(scenario, opts)?;
    // Fail fast on a bad scenario or router config, before starting threads.
    lab_sim::build_cluster(&sc).map_err(|e| RunError::Invalid(e.to_string()))?;
    for r in routers {
        lab_router::build_router(r).map_err(RunError::Invalid)?;
    }
    std::thread::scope(|s| {
        let handles: Vec<_> = routers
            .iter()
            .map(|r| {
                let sc = sc.clone();
                s.spawn(move || run(sc, r, opts.wall_budget))
            })
            .collect();
        handles
            .into_iter()
            .zip(routers)
            .map(|(h, r)| match h.join() {
                Ok(res) => res,
                Err(panic) => Err(RunError::Panicked(format!("router `{}` panicked: {}", r.kind, panic_message(&*panic)))),
            })
            .collect()
    })
}

/// Best-effort text of a panic payload.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "(non-string panic payload)".to_string()
    }
}

/// `kind[:name=value[:name=value...]]` -> `RouterConfig`, with short
/// aliases (`rr`, `ll`, `sa`, `kvp`, ...). `all` expands to every policy
/// except `template`.
pub fn parse_router_list(spec: &str) -> Result<Vec<RouterConfig>, String> {
    let mut out = Vec::new();
    for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if item == "all" {
            out.extend(
                lab_router::descriptors()
                    .into_iter()
                    .filter(|d| d.kind != "template")
                    .map(|d| RouterConfig { kind: d.kind, seed: 0, params: Default::default() }),
            );
            continue;
        }
        let mut parts = item.split(':');
        let kind = expand_alias(parts.next().unwrap_or_default());
        let mut cfg = RouterConfig { kind, seed: 0, params: Default::default() };
        for kv in parts {
            let (k, v) = parse_param(kv)?;
            cfg.params.insert(k, v);
        }
        out.push(cfg);
    }
    if out.is_empty() {
        return Err("empty router list".into());
    }
    Ok(out)
}

/// Exactly one `kind[:name=value...]` (as in [`parse_router_list`], but a
/// list or `all` is an error).
pub fn parse_router(spec: &str) -> Result<RouterConfig, String> {
    let mut list = parse_router_list(spec)?;
    if list.len() != 1 {
        return Err(format!("expected one router, got {} from `{spec}`", list.len()));
    }
    Ok(list.remove(0))
}

/// Short names accepted on the command line.
pub fn expand_alias(kind: &str) -> String {
    match kind {
        "rr" => "round-robin",
        "rand" => "random",
        "ll" => "least-loaded",
        "sa" | "affinity" => "session-affinity",
        "kvp" | "kv+" => "kv-plus",
        other => other,
    }
    .to_string()
}

/// `name=value`.
pub fn parse_param(s: &str) -> Result<(String, f64), String> {
    let (k, v) = s.split_once('=').ok_or_else(|| format!("expected name=value, got `{s}`"))?;
    let v: f64 = v.trim().parse().map_err(|_| format!("`{k}`: `{v}` is not a number"))?;
    Ok((k.trim().to_string(), v))
}

/// A short label for a router config: its kind, plus the params that differ
/// from the policy's defaults (`kv overlap_score_credit=0.5`).
pub fn router_label(kind: &str, params: &std::collections::BTreeMap<String, f64>) -> String {
    let defaults = lab_router::descriptors().into_iter().find(|d| d.kind == kind).map(|d| d.params).unwrap_or_default();
    let changed: Vec<String> = params
        .iter()
        .filter(|(k, v)| defaults.iter().find(|p| &p.name == *k).is_none_or(|p| p.default != **v))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if changed.is_empty() {
        kind.to_string()
    } else {
        format!("{kind} {}", changed.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_lists() {
        let l = parse_router_list("rr, kv:overlap_score_credit=0.5:router_temperature=0.1,kvp").unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].kind, "round-robin");
        assert_eq!(l[1].params["overlap_score_credit"], 0.5);
        assert_eq!(l[1].params.len(), 2);
        assert_eq!(l[2].kind, "kv-plus");
        assert_eq!(parse_router_list("all").unwrap().len(), lab_router::descriptors().len() - 1);
        assert!(parse_router_list("kv:x").is_err());
        assert!(parse_router_list("").is_err());
        let p = l[1].params.clone();
        assert_eq!(router_label("kv", &p), "kv overlap_score_credit=0.5 router_temperature=0.1");
        let one = parse_router("kvp:queue_wait=0").unwrap();
        assert_eq!((one.kind.as_str(), one.params["queue_wait"]), ("kv-plus", 0.0));
        assert!(parse_router("rr,kv").is_err());
        assert!(parse_router("all").is_err());
    }

    #[test]
    fn prepare_overrides() {
        let sc = crate::presets::resolve("homelab-3pc", &crate::presets::default_dir("scenarios")).unwrap();
        let p = prepare(&sc, &RunOptions { duration_s: Some(5.0), seed: Some(9), wall_budget: None }).unwrap();
        assert_eq!((p.duration_s, p.seed), (Some(5.0), 9));
        assert!(prepare(&sc, &RunOptions { duration_s: Some(-1.0), ..Default::default() }).is_err());
        let mut open = sc.clone();
        open.duration_s = None;
        assert_eq!(prepare(&open, &RunOptions::default()).unwrap().duration_s, Some(DEFAULT_DURATION_S));
    }
}
