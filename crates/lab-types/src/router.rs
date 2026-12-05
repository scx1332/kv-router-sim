//! The router contract. This is the piece you will eventually replace with
//! your own implementation: a router is a *pure decision core* -- it is told
//! what happens (events), asked where a request should go (route), and never
//! touches the network or the clock itself. That keeps it usable both inside
//! this simulator and, later, inside a real async frontend.

use crate::cluster::ClusterInfo;
use crate::ids::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A request goes through up to three routed stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Pick an `Encode` worker (only asked when the request has images and
    /// the cluster has encode workers).
    Encode,
    /// Pick the worker that computes the prompt KV: any worker whose role
    /// `can_prefill()`. If it can also decode, it keeps the request and no
    /// `Decode` stage is routed.
    Prefill,
    /// Pick the worker that generates tokens: only asked when the prefill
    /// worker has role `Prefill`. Called when prefill has *finished*, so the
    /// router sees fresh load. The KV is then transferred prefill -> decode.
    Decode,
}

/// Everything the router may know about a request. Note what is missing:
/// the output (nobody knows how long the answer will be).
#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub id: RequestId,
    pub session: SessionId,
    pub arrival_us: SimTime,
    pub prompt_tokens: u32,
    /// Sequence hashes of the prompt's full KV blocks, in order
    /// (see `kv::compute_block_hashes`). `block_hashes.len() ==
    /// prompt_tokens / kv_block_size`.
    pub block_hashes: Arc<[BlockHash]>,
    /// Ids of attached images (empty for text-only requests).
    pub image_ids: Arc<[u64]>,
    /// Optional client hint of the output length (Dynamo: `agent_hints.osl`).
    pub expected_output_tokens: Option<u32>,
    /// Set once the earlier stages have been routed.
    pub encode_worker: Option<WorkerId>,
    pub prefill_worker: Option<WorkerId>,
}

/// Load a worker last *published* (so it is stale by up to
/// `EngineConfig::load_report_interval_us`). Modelled on Dynamo's
/// ForwardPassMetrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerLoad {
    pub worker: WorkerId,
    /// When the worker measured this.
    pub at_us: SimTime,
    pub alive: bool,
    /// Requests waiting for a batch slot / KV memory.
    pub queued_requests: u32,
    /// Prompt tokens still to prefill (queued + in progress).
    pub pending_prefill_tokens: u64,
    /// Sequences currently in the batch.
    pub running: u32,
    /// Of those, how many are generating tokens.
    pub decoding: u32,
    /// KV blocks pinned by running sequences.
    pub kv_active_blocks: u32,
    /// KV blocks kept only as reusable cache (evictable).
    pub kv_cached_blocks: u32,
    pub kv_capacity_blocks: u32,
    /// Wall time of the worker's most recent engine step.
    pub last_step_us: u64,
}

/// Read-only context for one routing decision.
pub struct RouteContext<'a> {
    pub now: SimTime,
    pub cluster: &'a ClusterInfo,
    /// Last published load per worker, indexed by `WorkerId`.
    pub loads: &'a [WorkerLoad],
}

#[derive(Debug, Clone, PartialEq)]
pub enum RouteOutcome {
    Assign(WorkerId),
    /// Shed the request (it is counted as rejected).
    Reject(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub outcome: RouteOutcome,
    /// Optional "show your work" for the dashboard.
    pub explain: Option<RouteExplain>,
}

impl RouteDecision {
    pub fn assign(worker: WorkerId) -> Self {
        Self { outcome: RouteOutcome::Assign(worker), explain: None }
    }
    pub fn reject(reason: impl Into<String>) -> Self {
        Self { outcome: RouteOutcome::Reject(reason.into()), explain: None }
    }
    pub fn with_explain(mut self, explain: RouteExplain) -> Self {
        self.explain = Some(explain);
        self
    }
}

/// Why the router chose what it chose: one row per candidate worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteExplain {
    pub policy: String,
    pub candidates: Vec<CandidateScore>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateScore {
    pub worker: WorkerId,
    /// Prompt blocks the router believes this worker already has cached.
    pub overlap_blocks: u32,
    /// Final cost (lower is better).
    pub cost: f64,
    /// Named terms that add up to (or explain) the cost.
    pub terms: Vec<CostTerm>,
    /// Selection probability when the policy samples (softmax).
    #[serde(default)]
    pub probability: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostTerm {
    pub name: String,
    pub value: f64,
}

/// Change in a worker's KV cache, published by the worker and delivered to
/// the router after `kv_event_delay_us`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KvEvent {
    /// `blocks` are now cached on `worker`. They form a chain: `blocks[0]`
    /// follows `parent` (None = start of a sequence), `blocks[i+1]` follows
    /// `blocks[i]`.
    Stored { worker: WorkerId, parent: Option<BlockHash>, blocks: Vec<BlockHash> },
    /// `blocks` were evicted from `worker`.
    Removed { worker: WorkerId, blocks: Vec<BlockHash> },
    /// `worker` lost its whole cache (restart).
    Cleared { worker: WorkerId },
}

/// Things the router observes because it sits in the request path.
#[derive(Debug, Clone, PartialEq)]
pub enum RouterEvent {
    Kv(KvEvent),
    /// The prefill-only worker finished computing the prompt KV.
    PrefillDone { request: RequestId, worker: WorkerId },
    /// The first output token passed through the frontend (prefill is
    /// certainly over; decode has started).
    FirstToken { request: RequestId, worker: WorkerId },
    /// The request completed; its blocks on the worker(s) are no longer
    /// pinned. (Dynamo's `Free`.)
    Finished { request: RequestId, output_tokens: u32 },
    /// The request died (worker failure, invalid routing, ...).
    Failed { request: RequestId },
    WorkerStatus { worker: WorkerId, alive: bool },
}

/// A routing policy.
///
/// Call order guaranteed by the engine: `init` once before anything else
/// (and again if the cluster changes); then any interleaving of `route` and
/// `on_event` in simulated-time order.
pub trait Router: Send {
    /// The policy's `RouterConfig::kind`.
    fn kind(&self) -> &str;

    fn init(&mut self, cluster: &ClusterInfo);

    /// Choose a worker for `stage` of `req`. The returned worker must be
    /// alive and have a role valid for the stage; otherwise the engine fails
    /// the request. After `Assign`, the router should account for the
    /// request itself (it will not get a separate "dispatched" event).
    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision;

    fn on_event(&mut self, now: SimTime, event: &RouterEvent);

    /// Current values of the tunable knobs.
    fn params(&self) -> BTreeMap<String, f64> {
        BTreeMap::new()
    }

    /// Live-tune a knob. Err = unknown name or out-of-range value.
    fn set_param(&mut self, name: &str, _value: f64) -> Result<(), String> {
        Err(format!("unknown parameter `{name}`"))
    }
}

/// Self-description of a policy, used by the dashboard to render controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterDescriptor {
    pub kind: String,
    pub title: String,
    pub description: String,
    pub params: Vec<ParamSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    pub description: String,
    pub default: f64,
    pub min: f64,
    pub max: f64,
    pub step: f64,
}
