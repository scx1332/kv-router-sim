//! `session-affinity` -- a conversation sticks to the worker of its first
//! turn (per stage), so every later turn finds its growing history already
//! cached there.
//!
//! The first turn of a session (and any turn whose worker is dead or no
//! longer eligible for the stage) goes to the least-loaded eligible worker,
//! which then becomes the session's worker. Sessions idle for longer than
//! `session_ttl_secs` are forgotten, so the table cannot grow without bound.
//!
//! What it teaches: affinity captures *within-session* reuse for free, with
//! no KV events at all -- but it is blind to *cross-session* reuse (two
//! sessions with the same system prompt land wherever they land), and a
//! few long, busy sessions can overload their worker because stickiness
//! never yields to load. The `kv` router gets both kinds of reuse and
//! weighs them against load.

use crate::eligibility::{self, stage_index, DisaggKnobs, Liveness};
use crate::explain;
use crate::params::{self, spec, Knobs};
use crate::policies::InFlight;
use crate::rng::DetRng;
use crate::selector;
use lab_types::*;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionKnobs {
    pub session_ttl_secs: f64,
    pub disagg: DisaggKnobs,
}

impl Default for SessionKnobs {
    fn default() -> Self {
        Self { session_ttl_secs: 600.0, disagg: DisaggKnobs::default() }
    }
}

impl Knobs for SessionKnobs {
    fn specs(&self) -> Vec<ParamSpec> {
        let mut s = vec![spec(
            "session_ttl_secs",
            "Forget a session's worker after this long without a new turn (bounds memory; a \
             returning session is then placed afresh).",
            600.0,
            1.0,
            86_400.0,
            1.0,
        )];
        s.extend(DisaggKnobs::specs());
        s
    }
    fn get(&self, name: &str) -> Option<f64> {
        match name {
            "session_ttl_secs" => Some(self.session_ttl_secs),
            other => self.disagg.get(other),
        }
    }
    fn store(&mut self, name: &str, value: f64) -> bool {
        match name {
            "session_ttl_secs" => self.session_ttl_secs = value,
            other => return self.disagg.store(other, value),
        }
        true
    }
}

pub fn descriptor() -> RouterDescriptor {
    RouterDescriptor {
        kind: "session-affinity".into(),
        title: "Session affinity".into(),
        description: "Each conversation sticks to the worker that served its first turn (per stage); \
                      new sessions, and sessions whose worker died, go to the least-loaded worker."
            .into(),
        params: SessionKnobs::default().specs(),
    }
}

#[derive(Debug, Clone, Copy)]
struct Sticky {
    workers: [Option<WorkerId>; 3],
    last_used: SimTime,
}

#[derive(Debug)]
pub struct SessionAffinity {
    knobs: SessionKnobs,
    liveness: Liveness,
    in_flight: InFlight,
    rng: DetRng,
    sessions: FxHashMap<SessionId, Sticky>,
    next_sweep: SimTime,
}

impl SessionAffinity {
    pub fn new(seed: u64) -> Self {
        Self {
            knobs: SessionKnobs::default(),
            liveness: Liveness::default(),
            in_flight: InFlight::default(),
            rng: DetRng::new(seed),
            sessions: FxHashMap::default(),
            next_sweep: 0,
        }
    }

    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }

    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }

    /// Drop idle sessions, at most every quarter TTL (an O(sessions) scan).
    fn sweep(&mut self, now: SimTime) {
        if now < self.next_sweep {
            return;
        }
        let ttl = (self.knobs.session_ttl_secs * 1e6) as u64;
        self.sessions.retain(|_, s| s.last_used.saturating_add(ttl) > now);
        self.next_sweep = now.saturating_add((ttl / 4).max(US_PER_S));
    }
}

impl Router for SessionAffinity {
    fn kind(&self) -> &str {
        "session-affinity"
    }

    fn init(&mut self, cluster: &ClusterInfo) {
        self.liveness.init(cluster);
        self.in_flight.init(cluster);
    }

    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        if self.liveness.len() != ctx.cluster.workers.len() {
            self.init(ctx.cluster);
        }
        self.sweep(ctx.now);
        self.in_flight.before_route(ctx.now, stage, req);
        let pool = eligibility::pool(stage, req, ctx.cluster, &self.liveness, &self.knobs.disagg, None);
        if pool.is_empty() {
            self.in_flight.rejected(req);
            return explain::reject_empty("session-affinity", stage, &pool);
        }
        let sticky = self.sessions.get(&req.session).and_then(|s| s.workers[stage_index(stage)]);
        let (chosen, rows, note) = match sticky.filter(|w| pool.workers.contains(w)) {
            Some(w) => {
                let rows = pool
                    .workers
                    .iter()
                    .map(|&c| {
                        let miss = (c != w) as u8 as f64;
                        explain::row(c, 0, miss, &[("not_session_worker", miss)])
                    })
                    .collect();
                (w, rows, format!("session {} sticks to {w}", req.session))
            }
            None => {
                let loads: Vec<f64> = pool.workers.iter().map(|&w| self.in_flight.count(w) as f64).collect();
                let sel = selector::argmin(&loads, &mut self.rng).map_or(0, |s| s.index);
                let chosen = pool.workers[sel];
                let rows = pool
                    .workers
                    .iter()
                    .zip(&loads)
                    .map(|(&w, &c)| explain::row(w, 0, c, &[("active_requests", c)]))
                    .collect();
                let why = match sticky {
                    Some(old) => format!("session {}'s worker {old} is not eligible", req.session),
                    None => format!("first {} for session {}", eligibility::stage_name(stage), req.session),
                };
                (chosen, rows, format!("{why} -> least loaded {chosen} becomes its worker"))
            }
        };
        let entry = self.sessions.entry(req.session).or_insert(Sticky { workers: [None; 3], last_used: ctx.now });
        entry.workers[stage_index(stage)] = Some(chosen);
        entry.last_used = entry.last_used.max(ctx.now);
        self.in_flight.assigned(ctx.now, stage, req, chosen);
        explain::assign("session-affinity", chosen, rows, format!("{} · {note}", pool.why))
    }

    fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        if let RouterEvent::WorkerStatus { worker, alive } = event {
            self.liveness.set(*worker, *alive);
        }
        self.in_flight.on_event(now, event);
    }

    fn params(&self) -> BTreeMap<String, f64> {
        params::to_map(&self.knobs)
    }

    fn set_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        params::set_checked(&mut self.knobs, name, value)?;
        if name == "session_ttl_secs" {
            self.next_sweep = 0; // re-sweep with the new TTL at the next call
        }
        Ok(())
    }
}
