//! Everything that crosses the backend <-> dashboard boundary as JSON:
//! live state, metrics, the event log, commands and REST bodies.
//!
//! Conventions: field names are snake_case; enums are either plain
//! snake_case strings or objects tagged with `"type"`; all times are
//! microseconds of simulated time unless the name says otherwise
//! (`*_ms`, `*_s`).

use crate::cluster::ClusterInfo;
use crate::ids::*;
use crate::router::{RouteExplain, RouterDescriptor, Stage};
use crate::scenario::{GpuSpec, RouterConfig, Scenario};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ------------------------------------------------------------- live state

/// Where a request currently is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPhase {
    /// Images travelling to / waiting at the encode worker.
    EncodeQueued,
    Encoding,
    /// Embeddings travelling encode worker -> prefill worker.
    EmbeddingTransfer,
    /// Waiting at the prefill worker for a batch slot / KV memory.
    PrefillQueued,
    Prefilling,
    /// Waiting at the decode worker for a batch slot / KV memory.
    DecodeQueued,
    /// KV cache travelling prefill worker -> decode worker.
    KvTransfer,
    Decoding,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestBrief {
    pub id: RequestId,
    pub session: SessionId,
    pub class: String,
    pub turn: u32,
    pub phase: RequestPhase,
    pub phase_since_us: SimTime,
    pub arrival_us: SimTime,
    pub encode_worker: Option<WorkerId>,
    pub prefill_worker: Option<WorkerId>,
    pub decode_worker: Option<WorkerId>,
    pub prompt_tokens: u32,
    /// Prompt tokens served from KV cache on the prefill worker
    /// (None until prefill is admitted).
    pub cached_tokens: Option<u32>,
    /// Prompt tokens prefilled so far (excluding cached ones).
    pub prefilled_tokens: u32,
    /// Tokens this request will generate.
    pub output_tokens: u32,
    pub generated_tokens: u32,
    pub first_token_us: Option<SimTime>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerState {
    pub id: WorkerId,
    pub alive: bool,
    /// Requests waiting for admission (batch slot / KV memory / encoder).
    pub queue_len: u32,
    /// Prompt tokens still to prefill (queued + in progress).
    pub pending_prefill_tokens: u64,
    /// Sequences in the batch, by phase.
    pub prefilling: u32,
    pub decoding: u32,
    pub awaiting_kv: u32,
    pub kv_active_blocks: u32,
    pub kv_cached_blocks: u32,
    pub kv_capacity_blocks: u32,
    /// Fraction of the last sample interval the GPU was executing steps.
    pub util: f64,
    /// Most recent engine step: duration and what it processed.
    pub last_step_us: u64,
    pub last_step_prefill_tokens: u32,
    pub last_step_decode_seqs: u32,
    /// Rates over the last sample interval.
    pub output_tps: f64,
    pub prefill_tps: f64,
    /// Lifetime counters.
    pub completed: u64,
    pub output_tokens_total: u64,
    pub prefill_tokens_total: u64,
    pub cached_tokens_total: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkState {
    pub id: LinkId,
    pub bandwidth_gbps: f64,
    pub latency_us: u64,
    /// Bulk transfers (images, embeddings, KV) currently crossing the link.
    pub active_transfers: u32,
    /// Fraction of capacity used over the last sample interval.
    pub util: f64,
    pub bytes_total: u64,
}

/// Lifetime counters for the run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub sessions_started: u64,
    pub arrived: u64,
    pub completed: u64,
    pub failed: u64,
    pub rejected: u64,
    pub in_flight: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub kv_transfer_bytes: u64,
    /// Completed requests that met both SLA targets.
    pub sla_ok: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterStatus {
    pub kind: String,
    pub params: BTreeMap<String, f64>,
}

/// Engine state at one instant. Produced by `Simulation::snapshot()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub now_us: SimTime,
    /// True once the workload is exhausted and nothing is in flight.
    pub finished: bool,
    pub router: RouterStatus,
    /// Multiplier currently applied to the scenario's arrival rate.
    pub arrival_scale: f64,
    /// Indexed by `WorkerId`.
    pub workers: Vec<WorkerState>,
    /// Indexed by `LinkId`.
    pub links: Vec<LinkState>,
    /// In-flight requests, oldest first, truncated to a server-chosen cap.
    pub requests: Vec<RequestBrief>,
    pub totals: Totals,
}

// ----------------------------------------------------------------- metrics

/// Summary of a set of latency samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Pcts {
    pub count: u32,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerPoint {
    pub util: f64,
    pub running: u32,
    pub queue_len: u32,
    /// (active + cached) / capacity.
    pub kv_used_frac: f64,
    pub output_tps: f64,
}

/// One point of the metrics time series, covering
/// `(t_us - sample_interval_us, t_us]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsPoint {
    /// 0-based index of the point in the run.
    pub seq: u64,
    pub t_us: SimTime,
    pub arrivals: u32,
    pub completions: u32,
    pub failures: u32,
    /// Gauges at `t_us`.
    pub in_flight: u32,
    pub queued: u32,
    /// Throughput over the interval.
    pub output_tps: f64,
    pub prefill_tps: f64,
    /// cached / total prompt tokens of requests whose prefill was admitted
    /// in the interval (None if there were none).
    pub cache_hit_ratio: Option<f64>,
    /// Time To First Token of requests whose first token arrived in the interval.
    pub ttft_ms: Pcts,
    /// Inter-Token Latency: every gap between consecutive tokens observed
    /// at the gateway in the interval.
    pub itl_ms: Pcts,
    /// End-to-end latency of requests completed in the interval.
    pub e2e_ms: Pcts,
    /// Share of completions in the interval that met the SLA (None if no completions).
    pub sla_ok_ratio: Option<f64>,
    pub kv_transfer_bytes: u64,
    /// Indexed by `WorkerId`.
    pub workers: Vec<WorkerPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    Completed,
    Failed,
    Rejected,
}

/// Timestamps of one request's journey (None = stage did not happen).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    pub arrival_us: SimTime,
    pub encode_start_us: Option<SimTime>,
    pub encode_end_us: Option<SimTime>,
    /// Arrived at the prefill worker's queue.
    pub prefill_enqueue_us: Option<SimTime>,
    /// Admitted into the batch (prefill begins).
    pub prefill_start_us: Option<SimTime>,
    pub prefill_end_us: Option<SimTime>,
    /// Arrived at the decode worker's queue (disaggregated only).
    pub decode_enqueue_us: Option<SimTime>,
    pub transfer_start_us: Option<SimTime>,
    pub transfer_end_us: Option<SimTime>,
    /// First token observed at the gateway.
    pub first_token_us: Option<SimTime>,
    /// Last token observed at the gateway (or time of failure).
    pub finish_us: Option<SimTime>,
}

/// Full record of a finished request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestRecord {
    pub id: RequestId,
    pub session: SessionId,
    pub class: String,
    pub turn: u32,
    pub status: RequestStatus,
    #[serde(default)]
    pub error: Option<String>,
    pub prompt_tokens: u32,
    pub cached_tokens: u32,
    pub output_tokens: u32,
    pub images: u32,
    pub encode_worker: Option<WorkerId>,
    pub prefill_worker: Option<WorkerId>,
    pub decode_worker: Option<WorkerId>,
    pub kv_transfer_bytes: u64,
    pub timeline: Timeline,
    pub ttft_us: Option<u64>,
    pub itl_mean_us: Option<f64>,
    pub itl_max_us: Option<u64>,
    pub e2e_us: Option<u64>,
    pub sla_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerSummary {
    pub worker: WorkerId,
    pub name: String,
    pub util: f64,
    pub completed: u64,
    pub output_tokens: u64,
    pub prefill_tokens: u64,
    pub cached_tokens: u64,
}

/// Result of a whole run; what router comparisons are made of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub scenario: String,
    pub router: RouterStatus,
    pub sim_duration_s: f64,
    pub totals: Totals,
    pub ttft_ms: Pcts,
    pub itl_ms: Pcts,
    pub e2e_ms: Pcts,
    pub output_tps: f64,
    pub requests_per_s: f64,
    /// SLA-meeting completions per second.
    pub goodput_rps: f64,
    pub cache_hit_ratio: f64,
    pub sla_ok_ratio: f64,
    pub workers: Vec<WorkerSummary>,
}

// ---------------------------------------------------------------- event log

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferKind {
    Image,
    Embedding,
    Kv,
}

/// Discrete things worth showing in the dashboard's feed / animations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LogEvent {
    /// The router made a decision.
    Routed {
        at_us: SimTime,
        request: RequestId,
        stage: Stage,
        /// None = rejected.
        worker: Option<WorkerId>,
        explain: Option<RouteExplain>,
    },
    /// A bulk transfer started (its end time is already known).
    Transfer {
        at_us: SimTime,
        end_us: SimTime,
        request: RequestId,
        kind: TransferKind,
        from: NodeId,
        to: NodeId,
        links: Vec<LinkId>,
        bytes: u64,
    },
    /// A request finished (completed, failed or rejected).
    Done { at_us: SimTime, record: RequestRecord },
    WorkerStatus { at_us: SimTime, worker: WorkerId, alive: bool },
    Note { at_us: SimTime, text: String },
}

// ---------------------------------------------------- server state & control

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Paused,
    Finished,
}

/// Pacing state owned by the server (the engine itself has no notion of
/// wall-clock time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStatus {
    pub state: RunState,
    /// Target simulated seconds per wall-clock second. 0 = as fast as possible.
    pub speed: f64,
    /// Speed actually achieved recently.
    pub achieved_speed: f64,
    /// Increments every time a new simulation is started.
    pub run_id: u64,
}

/// Server -> dashboard messages on the WebSocket (`/api/ws`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsMessage {
    /// Sent on connect and whenever a new simulation starts.
    Hello {
        run: RunStatus,
        scenario: Scenario,
        cluster: ClusterInfo,
        /// Metrics points produced so far.
        history: Vec<MetricsPoint>,
    },
    /// No simulation is loaded.
    Idle,
    /// Periodic state (about 10 per wall-clock second).
    Snapshot { run: RunStatus, sim: Snapshot },
    /// New metrics points since the previous message.
    Metrics { points: Vec<MetricsPoint> },
    /// Log events since the previous message; `dropped` counts events the
    /// server discarded to bound the message size.
    Events { events: Vec<LogEvent>, dropped: u32 },
}

/// `POST /api/sim/start`
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StartRequest {
    /// Use a preset from `GET /api/meta` ...
    #[serde(default)]
    pub scenario_id: Option<String>,
    /// ... or a full inline scenario (takes precedence).
    #[serde(default)]
    pub scenario: Option<Scenario>,
    /// Override the scenario's router.
    #[serde(default)]
    pub router: Option<RouterConfig>,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub speed: Option<f64>,
    #[serde(default)]
    pub paused: bool,
}

/// `POST /api/sim/control`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ControlRequest {
    Pause,
    Resume,
    /// Advance by `sim_ms` of simulated time, then pause.
    Step { sim_ms: f64 },
    SetSpeed { speed: f64 },
    /// Unload the simulation.
    Stop,
}

/// `POST /api/sim/command` -- change the running simulation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SimCommand {
    /// Multiply the scenario's arrival rate.
    SetArrivalScale { scale: f64 },
    /// Hot-swap the routing policy (the new router is primed with the
    /// current KV state of every worker).
    SetRouter { config: RouterConfig },
    SetRouterParam { name: String, value: f64 },
    /// Kill or revive a worker. Killing fails its in-flight requests and
    /// clears its KV cache.
    SetWorkerAlive { worker: WorkerId, alive: bool },
    /// Degrade / upgrade a link.
    SetLink {
        link: LinkId,
        #[serde(default)]
        bandwidth_gbps: Option<f64>,
        #[serde(default)]
        latency_us: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioMeta {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// `GET /api/meta`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub scenarios: Vec<ScenarioMeta>,
    pub routers: Vec<RouterDescriptor>,
    pub gpu_catalog: Vec<GpuSpec>,
}

/// `POST /api/compare` -- run the same scenario headless under several
/// routers and return one summary each.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareRequest {
    #[serde(default)]
    pub scenario_id: Option<String>,
    #[serde(default)]
    pub scenario: Option<Scenario>,
    pub routers: Vec<RouterConfig>,
    /// Simulated seconds to run (overrides the scenario's duration).
    #[serde(default)]
    pub duration_s: Option<f64>,
    #[serde(default)]
    pub seed: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareResponse {
    pub runs: Vec<RunSummary>,
}

/// Error body for any non-2xx API response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}
