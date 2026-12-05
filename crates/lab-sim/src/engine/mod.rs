//! The discrete-event engine (ARCHITECTURE §4.1) and the public
//! [`Simulation`] API (§4.9).
//!
//! Layout:
//! * this file -- the event queue, the main loop, metrics sampling, load
//!   reports, snapshots and summaries;
//! * [`flow`] -- a request's journey: arrival, routing, transfers, encode,
//!   hand-off, completion and failure;
//! * [`stepping`] -- the engine loop of prefill/decode/aggregated workers
//!   (admission, chunked prefill, decode, token emission);
//! * [`control`] -- live changes: kill/revive, links, arrival rate, router.

mod control;
mod flow;
mod stepping;

use crate::kv_pool::StoredRun;
use crate::metrics::{Hist, IntervalAcc, IntervalHists};
use crate::mock_inference::{LinearPerfModel, PerfModel};
use crate::network::Network;
use crate::request::RequestSlab;
use crate::sampling::FastMap;
use crate::setup::build_cluster;
use crate::worker::{QueueKind, Worker};
use crate::workload::{Session, Workload};
use crate::SimError;
use lab_types::*;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};

/// Capacity of the event log between two `drain_events` calls.
const LOG_CAPACITY: usize = 20_000;
/// Finished requests kept for `recent_records`.
const RECORDS_CAPACITY: usize = 2_000;
/// Upper bound for `set_arrival_scale` (keeps a slider typo from turning
/// the run into an endless stream of same-microsecond arrivals).
pub const MAX_ARRIVAL_SCALE: f64 = 1000.0;

/// Messages that travel worker -> gateway (path latency only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayMsg {
    /// The encode worker finished; the gateway routes the prefill stage.
    EncodeDone,
    /// A prefill-only worker finished; the gateway routes the decode stage.
    PrefillDone,
    FirstToken,
    /// The last token reached the gateway.
    Finished,
}

#[derive(Debug, Clone, Copy)]
enum Ev {
    SessionArrival { epoch: u32 },
    TurnStart { session: SessionId },
    /// A control message carrying the request reaches a worker's queue.
    ReachWorker { req: RequestId, worker: WorkerId, kind: QueueKind },
    WorkerWake { worker: WorkerId },
    StepEnd { worker: WorkerId, epoch: u32 },
    EncodeDone { worker: WorkerId, epoch: u32 },
    TransferDone { id: u64 },
    AtGateway { req: RequestId, msg: GatewayMsg },
    /// Deliver the oldest KV event of the outbox to the router.
    DeliverKv { epoch: u32 },
    LoadReport,
}

struct Scheduled {
    t: SimTime,
    seq: u64,
    ev: Ev,
}

impl PartialEq for Scheduled {
    fn eq(&self, o: &Self) -> bool {
        (self.t, self.seq) == (o.t, o.seq)
    }
}
impl Eq for Scheduled {}
impl PartialOrd for Scheduled {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Scheduled {
    /// Reversed so the max-heap pops the *earliest* event; ties go to the
    /// event scheduled first (insertion sequence number), which makes runs
    /// deterministic.
    fn cmp(&self, o: &Self) -> Ordering {
        (o.t, o.seq).cmp(&(self.t, self.seq))
    }
}

#[derive(Default)]
struct EventQueue {
    heap: BinaryHeap<Scheduled>,
    seq: u64,
}

impl EventQueue {
    /// Callers compute `t` with saturating arithmetic, so absurd durations
    /// (a custom `PerfModel`, a near-zero bandwidth) park an event at the
    /// end of time instead of overflowing.
    fn push(&mut self, t: SimTime, ev: Ev) {
        self.seq += 1;
        self.heap.push(Scheduled { t, seq: self.seq, ev });
    }
    fn peek_time(&self) -> Option<SimTime> {
        self.heap.peek().map(|s| s.t)
    }
    fn pop(&mut self) -> Option<Scheduled> {
        self.heap.pop()
    }
}

/// A running simulated cluster.
///
/// Drive it with [`run_until`](Self::run_until); observe it with
/// [`snapshot`](Self::snapshot), [`metrics`](Self::metrics),
/// [`drain_events`](Self::drain_events) and [`summary`](Self::summary);
/// change it live with the `set_*` methods. Nothing here panics on router
/// behaviour or live commands.
pub struct Simulation {
    scenario: Scenario,
    cluster: ClusterInfo,
    router: Box<dyn Router>,
    perf: Box<dyn PerfModel>,
    now: SimTime,
    events: EventQueue,

    workload: Workload,
    sessions: FastMap<u64, Session>,
    requests: RequestSlab,
    workers: Vec<Worker>,
    net: Network,
    has_encoders: bool,

    /// What the router sees: last published load per worker.
    loads: Vec<WorkerLoad>,
    /// KV events published by workers, not yet delivered to the router.
    kv_outbox: VecDeque<KvEvent>,
    kv_epoch: u32,

    arrival_scale: f64,
    arrival_epoch: u32,
    duration_us: Option<SimTime>,
    sessions_started: u64,
    open_sessions: u64,

    totals: Totals,
    acc: IntervalAcc,
    itl_intervals: IntervalHists,
    ttft_all: Hist,
    itl_all: Hist,
    e2e_all: Hist,
    points: Vec<MetricsPoint>,
    next_sample_at: SimTime,

    log: VecDeque<LogEvent>,
    log_enabled: bool,
    records: VecDeque<RequestRecord>,

    scratch_runs: Vec<StoredRun>,
    scratch_outcomes: Vec<(usize, stepping::Outcome)>,
}

impl Simulation {
    pub fn new(scenario: Scenario, router: Box<dyn Router>) -> Result<Self, SimError> {
        Self::with_perf_model(scenario, router, Box::new(LinearPerfModel))
    }

    pub fn with_perf_model(
        scenario: Scenario,
        mut router: Box<dyn Router>,
        perf: Box<dyn PerfModel>,
    ) -> Result<Self, SimError> {
        let cluster = build_cluster(&scenario)?;
        router.init(&cluster);
        let workers: Vec<Worker> = cluster.workers.iter().map(|w| Worker::new(w, &scenario.engine)).collect();
        let loads = workers.iter().map(|w| w.load(0)).collect();
        let has_encoders = workers.iter().any(|w| w.role == WorkerRole::Encode);
        let sample = scenario.engine.sample_interval_us;
        let report = scenario.engine.load_report_interval_us;
        let mut sim = Self {
            net: Network::new(&cluster, &scenario.engine),
            workload: Workload::new(&scenario),
            duration_us: scenario.duration_s.map(|d| (d * 1e6).round() as u64),
            scenario,
            cluster,
            router,
            perf,
            now: 0,
            events: EventQueue::default(),
            sessions: FastMap::default(),
            requests: RequestSlab::default(),
            workers,
            has_encoders,
            loads,
            kv_outbox: VecDeque::new(),
            kv_epoch: 0,
            arrival_scale: 1.0,
            arrival_epoch: 0,
            sessions_started: 0,
            open_sessions: 0,
            totals: Totals::default(),
            acc: IntervalAcc::default(),
            itl_intervals: IntervalHists::default(),
            ttft_all: Hist::default(),
            itl_all: Hist::default(),
            e2e_all: Hist::default(),
            points: Vec::new(),
            next_sample_at: sample,
            log: VecDeque::new(),
            log_enabled: true,
            records: VecDeque::new(),
            scratch_runs: Vec::new(),
            scratch_outcomes: Vec::new(),
        };
        sim.schedule_next_arrival();
        sim.events.push(report, Ev::LoadReport);
        Ok(sim)
    }

    // ------------------------------------------------------------ getters

    pub fn scenario(&self) -> &Scenario {
        &self.scenario
    }

    /// The resolved cluster, including live changes (worker `alive` flags,
    /// re-parameterised links and the resulting paths).
    pub fn cluster(&self) -> &ClusterInfo {
        &self.cluster
    }

    pub fn now(&self) -> SimTime {
        self.now
    }

    /// Time of the next thing the engine will do (an event or a metrics
    /// sample). Never None while the simulation exists, because metrics
    /// sampling and load reports tick forever.
    pub fn next_event_time(&self) -> Option<SimTime> {
        Some(match self.events.peek_time() {
            Some(t) => t.min(self.next_sample_at),
            None => self.next_sample_at,
        })
    }

    /// Process every event with time <= `t`; afterwards `now() == t`.
    /// Metrics points are produced for every sample boundary crossed, also
    /// while the cluster is idle. A `t` in the past is ignored.
    pub fn run_until(&mut self, t: SimTime) {
        if t < self.now {
            return;
        }
        loop {
            match self.events.peek_time() {
                // Events at exactly the sample time belong to the interval
                // that the sample closes, so they go first.
                Some(te) if te <= t && te <= self.next_sample_at => {
                    let s = self.events.pop().expect("peeked");
                    self.now = s.t;
                    self.dispatch(s.ev);
                }
                _ if self.next_sample_at <= t => {
                    self.now = self.next_sample_at;
                    self.take_sample();
                    self.next_sample_at += self.scenario.engine.sample_interval_us;
                }
                _ => break,
            }
        }
        self.now = t;
    }

    /// Workload exhausted and nothing in flight.
    pub fn is_finished(&self) -> bool {
        self.requests.len() == 0 && self.workload_exhausted()
    }

    /// Engine state at this instant. `requests` holds the `max_requests`
    /// oldest in-flight requests; `totals.in_flight` is the true count.
    pub fn snapshot(&self, max_requests: usize) -> Snapshot {
        Snapshot {
            now_us: self.now,
            finished: self.is_finished(),
            router: self.router_status(),
            arrival_scale: self.arrival_scale,
            workers: self.workers.iter().map(|w| w.state()).collect(),
            links: self
                .net
                .links
                .iter()
                .enumerate()
                .map(|(i, l)| LinkState {
                    id: LinkId(i as u32),
                    bandwidth_gbps: l.bandwidth_gbps,
                    latency_us: l.latency_us,
                    active_transfers: l.active,
                    util: l.util,
                    bytes_total: l.bytes_total,
                })
                .collect(),
            requests: self
                .requests
                .iter()
                .take(max_requests)
                .map(|r| r.brief(self.workload.class_name(r.class)))
                .collect(),
            totals: self.totals(),
        }
    }

    /// Log events since the last drain (bounded buffer; oldest dropped).
    pub fn drain_events(&mut self) -> Vec<LogEvent> {
        self.log.drain(..).collect()
    }

    /// Turn the event log on or off (on by default). Headless runs and
    /// comparisons should turn it off: it saves cloning every routing
    /// explanation and request record.
    pub fn set_event_log(&mut self, enabled: bool) {
        self.log_enabled = enabled;
        if !enabled {
            self.log.clear();
        }
    }

    /// All metrics points so far; `points[i].seq == i`.
    pub fn metrics(&self) -> &[MetricsPoint] {
        &self.points
    }

    /// Most recent finished requests (bounded), **newest first**.
    pub fn recent_records(&self) -> impl Iterator<Item = &RequestRecord> {
        self.records.iter().rev()
    }

    pub fn summary(&self) -> RunSummary {
        let t = self.totals();
        let dur_s = self.now as f64 / 1e6;
        let per_s = |x: u64| if dur_s > 0.0 { x as f64 / dur_s } else { 0.0 };
        RunSummary {
            scenario: self.scenario.name.clone(),
            router: self.router_status(),
            sim_duration_s: dur_s,
            ttft_ms: self.ttft_all.pcts_ms(),
            itl_ms: self.itl_all.pcts_ms(),
            e2e_ms: self.e2e_all.pcts_ms(),
            output_tps: per_s(t.output_tokens),
            requests_per_s: per_s(t.completed),
            goodput_rps: per_s(t.sla_ok),
            cache_hit_ratio: if t.prompt_tokens > 0 { t.cached_tokens as f64 / t.prompt_tokens as f64 } else { 0.0 },
            sla_ok_ratio: if t.completed > 0 { t.sla_ok as f64 / t.completed as f64 } else { 0.0 },
            workers: self
                .workers
                .iter()
                .map(|w| WorkerSummary {
                    worker: w.id,
                    name: w.name.clone(),
                    util: if self.now > 0 {
                        (w.busy_total_us.saturating_sub(w.busy_after(self.now)) as f64 / self.now as f64).min(1.0)
                    } else {
                        0.0
                    },
                    completed: w.completed,
                    output_tokens: w.output_tokens_total,
                    prefill_tokens: w.prefill_tokens_total,
                    cached_tokens: w.cached_tokens_total,
                })
                .collect(),
            totals: t,
        }
    }

    // ------------------------------------------------- extra (inspection)

    /// The loads the router currently sees (last published values).
    pub fn published_loads(&self) -> &[WorkerLoad] {
        &self.loads
    }

    /// Ground truth: hashes of every computed KV block (pinned or cached)
    /// on `worker`, sorted. Empty for unknown workers. For tests/debugging.
    pub fn worker_kv_blocks(&self, worker: WorkerId) -> Vec<BlockHash> {
        self.workers.get(worker.index()).map(|w| w.pool.computed_hashes()).unwrap_or_default()
    }

    /// Check the engine's internal accounting (KV pools, batch sizes,
    /// request conservation). For tests/debugging; cheap enough to call
    /// every simulated second.
    pub fn check_invariants(&self) -> Result<(), String> {
        let t = &self.totals;
        if t.arrived != t.completed + t.failed + t.rejected + self.requests.len() as u64 {
            return Err(format!(
                "conservation: arrived {} != completed {} + failed {} + rejected {} + in flight {}",
                t.arrived,
                t.completed,
                t.failed,
                t.rejected,
                self.requests.len()
            ));
        }
        let with_transfer = self.requests.iter().filter(|r| r.transfer.is_some()).count();
        if with_transfer != self.net.active_transfers() {
            return Err(format!(
                "{} transfers in flight but {with_transfer} requests waiting for one",
                self.net.active_transfers()
            ));
        }
        for w in &self.workers {
            w.pool.check_invariants().map_err(|e| format!("{}: {e}", w.name))?;
            if w.batch.len() > self.scenario.engine.max_batch_size as usize {
                return Err(format!("{}: batch {} > max", w.name, w.batch.len()));
            }
            if !w.alive && (!w.batch.is_empty() || !w.queue.is_empty() || w.pool.active_blocks() > 0) {
                return Err(format!("{}: dead worker still holds work", w.name));
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------- internals

    fn totals(&self) -> Totals {
        Totals { in_flight: self.requests.len() as u64, ..self.totals.clone() }
    }

    fn router_status(&self) -> RouterStatus {
        RouterStatus { kind: self.router.kind().to_string(), params: self.router.params() }
    }

    fn max_sessions_reached(&self) -> bool {
        self.scenario.workload.max_sessions.is_some_and(|m| self.sessions_started >= m)
    }

    fn past_duration(&self) -> bool {
        self.duration_us.is_some_and(|d| self.now >= d)
    }

    /// No new session will ever start.
    fn arrivals_closed(&self) -> bool {
        self.past_duration() || self.max_sessions_reached()
    }

    fn workload_exhausted(&self) -> bool {
        self.past_duration() || (self.max_sessions_reached() && self.open_sessions == 0)
    }

    fn schedule_next_arrival(&mut self) {
        if self.arrivals_closed() {
            return;
        }
        if let Some(t) = self.workload.next_arrival(self.now, self.arrival_scale, self.duration_us) {
            self.events.push(t, Ev::SessionArrival { epoch: self.arrival_epoch });
        }
    }

    fn push_log(&mut self, ev: LogEvent) {
        if !self.log_enabled {
            return;
        }
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(ev);
    }

    fn push_record(&mut self, rec: RequestRecord) {
        if self.records.len() >= RECORDS_CAPACITY {
            self.records.pop_front();
        }
        if self.log_enabled {
            self.push_log(LogEvent::Done { at_us: self.now, record: rec.clone() });
        }
        self.records.push_back(rec);
    }

    /// Publish a KV event; the router hears it `kv_event_delay_us` later.
    fn publish_kv(&mut self, ev: KvEvent) {
        self.kv_outbox.push_back(ev);
        let at = self.now.saturating_add(self.scenario.engine.kv_event_delay_us);
        self.events.push(at, Ev::DeliverKv { epoch: self.kv_epoch });
    }

    fn dispatch(&mut self, ev: Ev) {
        match ev {
            Ev::SessionArrival { epoch } => {
                if epoch == self.arrival_epoch {
                    self.on_session_arrival();
                }
            }
            Ev::TurnStart { session } => self.start_turn(session),
            Ev::ReachWorker { req, worker, kind } => self.on_reach_worker(req, worker, kind),
            Ev::WorkerWake { worker } => self.on_wake(worker),
            Ev::StepEnd { worker, epoch } => self.on_step_end(worker, epoch),
            Ev::EncodeDone { worker, epoch } => self.on_encode_done(worker, epoch),
            Ev::TransferDone { id } => self.on_transfer_done(id),
            Ev::AtGateway { req, msg } => self.on_gateway(req, msg),
            Ev::DeliverKv { epoch } => {
                if epoch == self.kv_epoch {
                    if let Some(e) = self.kv_outbox.pop_front() {
                        self.router.on_event(self.now, &RouterEvent::Kv(e));
                    }
                }
            }
            Ev::LoadReport => {
                // Every worker publishes its load (Dynamo: ForwardPassMetrics).
                for (i, w) in self.workers.iter().enumerate() {
                    self.loads[i] = w.load(self.now);
                }
                self.events.push(self.now + self.scenario.engine.load_report_interval_us, Ev::LoadReport);
            }
        }
    }

    /// Close the metrics interval ending now.
    fn take_sample(&mut self) {
        let now = self.now;
        let dt = self.scenario.engine.sample_interval_us;
        let dt_s = dt as f64 / 1e6;
        self.net.sample(now, dt);
        let mut queued = 0u32;
        for w in &mut self.workers {
            let excess = w.busy_after(now);
            w.util = (w.busy_interval_us.saturating_sub(excess) as f64 / dt as f64).clamp(0.0, 1.0);
            w.busy_interval_us = excess;
            w.output_tps = w.output_tokens_interval as f64 / dt_s;
            w.prefill_tps = w.prefill_tokens_interval as f64 / dt_s;
            w.output_tokens_interval = 0;
            w.prefill_tokens_interval = 0;
            queued += w.queue_len();
        }
        let a = &self.acc;
        let point = MetricsPoint {
            seq: self.points.len() as u64,
            t_us: now,
            arrivals: a.arrivals,
            completions: a.completions,
            failures: a.failures,
            in_flight: self.requests.len() as u32,
            queued,
            output_tps: a.output_tokens as f64 / dt_s,
            prefill_tps: a.prefill_tokens as f64 / dt_s,
            cache_hit_ratio: (a.admitted_prompt_tokens > 0)
                .then(|| a.admitted_cached_tokens as f64 / a.admitted_prompt_tokens as f64),
            ttft_ms: a.ttft.pcts_ms(),
            itl_ms: self.itl_intervals.close(),
            e2e_ms: a.e2e.pcts_ms(),
            sla_ok_ratio: (a.completions > 0).then(|| a.sla_ok as f64 / a.completions as f64),
            kv_transfer_bytes: a.kv_transfer_bytes,
            workers: self.workers.iter().map(|w| w.point()).collect(),
        };
        self.points.push(point);
        self.acc.reset();
    }
}
