//! Scenario = everything needed to reproduce a run: hardware, network,
//! workers, workload, router and engine knobs. Scenarios are authored as TOML
//! (see `scenarios/`) and travel over the API as JSON.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------------------------------------------------------------- hardware

/// An artificial GPU card. Throughput numbers are for the *reference model*
/// (`ModelSpec::compute_scale == 1.0`, think "8B-class LLM"); the engine
/// divides them by the served model's `compute_scale`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuSpec {
    /// Catalog key, e.g. `"rtx-4090"`.
    pub name: String,
    pub vram_gb: f64,
    /// Prompt tokens per second the card can prefill (prefill is one big
    /// parallel forward pass, so this is high).
    pub prefill_tps: f64,
    /// Decode tokens per second for a *single* sequence (batch of 1).
    pub decode_tps: f64,
    /// How much one decode step slows down per extra sequence in the batch:
    /// `step = (1/decode_tps) * (1 + slope * (batch - 1))`.
    /// Small slope = batching is nearly free = high aggregate throughput.
    pub decode_batch_slope: f64,
    /// Images per second through the vision encoder (VLM only).
    pub encode_ips: f64,
}

/// Built-in catalog of artificial cards. Scenarios may add or override
/// entries through `Scenario::gpus`.
pub fn builtin_gpu_catalog() -> Vec<GpuSpec> {
    let g = |name: &str, vram_gb, prefill_tps, decode_tps, decode_batch_slope, encode_ips| GpuSpec {
        name: name.to_string(),
        vram_gb,
        prefill_tps,
        decode_tps,
        decode_batch_slope,
        encode_ips,
    };
    vec![
        g("rtx-3060", 12.0, 2_500.0, 45.0, 0.060, 20.0),
        g("rtx-4070-ti", 16.0, 5_500.0, 80.0, 0.040, 45.0),
        g("rtx-3090", 24.0, 6_000.0, 75.0, 0.035, 45.0),
        g("rtx-4090", 24.0, 10_000.0, 110.0, 0.030, 80.0),
        g("rtx-5090", 32.0, 15_000.0, 150.0, 0.025, 110.0),
        g("l40s", 48.0, 11_000.0, 100.0, 0.025, 90.0),
        g("a100-80", 80.0, 14_000.0, 110.0, 0.020, 100.0),
        g("h100-80", 80.0, 25_000.0, 160.0, 0.015, 180.0),
    ]
}

/// The model every worker in the scenario serves (v1: one model per run).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub name: String,
    /// VRAM taken by the weights.
    pub weights_gb: f64,
    /// Size of the KV cache for ONE token:
    /// `layers * 2 (K and V) * kv_heads * head_dim * bytes_per_value`.
    /// Example, Llama-3-8B fp16: 32 * 2 * 8 * 128 * 2 = 131072 bytes.
    pub kv_bytes_per_token: u64,
    /// Compute cost relative to the reference model (2.0 = twice as slow).
    #[serde(default = "one")]
    pub compute_scale: f64,
    pub max_context_tokens: u32,
    /// Present when the model is a VLM (accepts images).
    #[serde(default)]
    pub vision: Option<VisionSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisionSpec {
    /// How many prompt tokens one image becomes after the vision encoder.
    pub tokens_per_image: u32,
    /// Bytes of embedding per image token (hidden_size * bytes_per_value);
    /// this is what an encode worker ships to the prefill worker.
    pub embed_bytes_per_token: u64,
    /// Size of the raw image the gateway uploads to the encoder.
    pub image_bytes: u64,
}

fn one() -> f64 {
    1.0
}

// ---------------------------------------------------------------- topology

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// A PC / server that can hold GPU cards.
    #[default]
    Host,
    /// A network switch (no GPUs, only forwards traffic).
    Switch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    #[serde(default)]
    pub kind: NodeKind,
    /// GPU cards installed in this host, by catalog name.
    #[serde(default)]
    pub gpus: Vec<String>,
    /// Optional layout hint for the dashboard (arbitrary units, x right, y down).
    #[serde(default)]
    pub pos: Option<[f64; 2]>,
}

/// Undirected link between two nodes (by name).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkConfig {
    pub a: String,
    pub b: String,
    pub bandwidth_gbps: f64,
    /// One-way propagation + switching latency.
    pub latency_us: u64,
}

// ----------------------------------------------------------------- workers

/// What a worker (one engine on one GPU) is allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRole {
    /// Vision encoder only: image -> embeddings.
    Encode,
    /// Prefill only: computes the prompt's KV cache, then hands it off.
    Prefill,
    /// Decode worker of a disaggregated deployment. It normally receives KV
    /// from a prefill worker, but it is a full engine and *can* prefill
    /// locally (Dynamo calls routing a short prompt straight here
    /// "conditional disaggregation").
    Decode,
    /// Classic single engine: prefill + decode on the same card.
    Aggregated,
}

impl WorkerRole {
    pub fn can_prefill(self) -> bool {
        matches!(self, WorkerRole::Prefill | WorkerRole::Decode | WorkerRole::Aggregated)
    }
    pub fn can_decode(self) -> bool {
        matches!(self, WorkerRole::Decode | WorkerRole::Aggregated)
    }
    pub fn can_encode(self) -> bool {
        matches!(self, WorkerRole::Encode)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerConfig {
    /// Defaults to `"<node>/gpu<index>"`.
    #[serde(default)]
    pub name: Option<String>,
    pub node: String,
    /// Index into the node's `gpus` list.
    #[serde(default)]
    pub gpu: u32,
    pub role: WorkerRole,
}

// ---------------------------------------------------------------- workload

/// A scalar distribution, sampled with the scenario's seeded RNG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "dist", rename_all = "snake_case")]
pub enum Dist {
    Fixed { value: f64 },
    Uniform { min: f64, max: f64 },
    /// Log-normal given by its median and sigma (of the underlying normal),
    /// optionally clamped.
    LogNormal {
        median: f64,
        sigma: f64,
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        max: Option<f64>,
    },
    Exponential { mean: f64 },
}

/// How new *sessions* (conversations) arrive. Rates are sessions per second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Arrival {
    /// Memoryless arrivals (the usual model for independent users).
    Poisson { rate: f64 },
    /// Perfectly regular arrivals.
    Constant { rate: f64 },
    /// Poisson whose rate moves linearly `from` -> `to` over `over_s`, then stays.
    Ramp { from: f64, to: f64, over_s: f64 },
    /// Poisson alternating between `burst` (for `duty` fraction of each
    /// period) and `base`.
    Bursty { base: f64, burst: f64, period_s: f64, duty: f64 },
    /// Piecewise-constant Poisson rate.
    Steps { steps: Vec<RateStep> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateStep {
    pub at_s: f64,
    pub rate: f64,
}

/// A pool of reusable items (system prompts, documents, images). Item `k`
/// (0-based popularity rank) is drawn with probability proportional to
/// `1 / (k+1)^zipf_s`; `zipf_s = 0` is uniform. Items are generated
/// deterministically from the scenario seed, so the same item always yields
/// the same tokens -- which is what makes prefixes shareable across sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub count: u32,
    #[serde(default)]
    pub zipf_s: f64,
    /// Token length of each item (sampled once per item). Ignored for images
    /// (their length is `VisionSpec::tokens_per_image`).
    #[serde(default)]
    pub tokens: Option<Dist>,
}

/// One kind of traffic. A session of this class looks like:
///
/// ```text
/// turn 1 prompt = [system prompt][image tokens...][docs...][user msg 1]
/// turn k prompt = [turn k-1 prompt][turn k-1 output][docs...][user msg k]
/// ```
///
/// so every turn re-sends the whole history: a growing shared prefix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrafficClass {
    pub name: String,
    /// Relative share of new sessions.
    #[serde(default = "one")]
    pub weight: f64,
    /// Shared system prompts. Few + skewed = lots of cross-session reuse.
    pub system_prompts: Pool,
    /// Number of turns in a session.
    pub turns: Dist,
    /// Tokens in each user message.
    pub user_tokens: Dist,
    /// Tokens the model generates per turn.
    pub output_tokens: Dist,
    /// Pause between receiving a full answer and sending the next turn.
    pub think_time_s: Dist,
    /// RAG: documents pasted into the prompt.
    #[serde(default)]
    pub docs: Option<DocsConfig>,
    /// VLM: images attached at the start of the session.
    #[serde(default)]
    pub images: Option<ImagesConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocsConfig {
    pub pool: Pool,
    /// Documents added in each turn.
    pub per_turn: Dist,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImagesConfig {
    pub pool: Pool,
    /// Images attached in turn 1.
    pub per_session: Dist,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadConfig {
    pub arrival: Arrival,
    pub classes: Vec<TrafficClass>,
    /// Stop creating sessions after this many (None = unlimited).
    #[serde(default)]
    pub max_sessions: Option<u64>,
}

// ------------------------------------------------------------------ router

/// Which routing policy to run and its numeric knobs. Knob names and ranges
/// are published by the router crate as `RouterDescriptor`s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterConfig {
    /// e.g. `"round-robin"`, `"random"`, `"least-loaded"`, `"kv"`.
    pub kind: String,
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub params: BTreeMap<String, f64>,
}

// ------------------------------------------------------------------ engine

/// Engine-wide knobs (what a real deployment would set per engine).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// Tokens per KV block. Routers hash prompts in units of this size.
    pub kv_block_size: u32,
    /// Max sequences a worker runs concurrently (its continuous batch).
    pub max_batch_size: u32,
    /// Chunked prefill: max prompt tokens processed in one engine step.
    pub max_prefill_tokens_per_step: u32,
    /// Fixed scheduling overhead added to every engine step.
    pub step_overhead_us: u64,
    /// VRAM not usable for weights or KV (runtime, activations, ...).
    pub gpu_memory_overhead_gb: f64,
    /// How often each worker publishes its load to the router.
    pub load_report_interval_us: u64,
    /// Delay between a worker changing its KV cache and the router hearing it.
    pub kv_event_delay_us: u64,
    /// Period of the metrics time series.
    pub sample_interval_us: u64,
    /// GPU-to-GPU copy speed inside one host.
    pub intra_node_bandwidth_gbps: f64,
    pub intra_node_latency_us: u64,
    /// Images whose embeddings an encode worker keeps cached (LRU).
    pub embedding_cache_images: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            kv_block_size: 32,
            max_batch_size: 32,
            max_prefill_tokens_per_step: 2048,
            step_overhead_us: 500,
            gpu_memory_overhead_gb: 1.0,
            load_report_interval_us: 100_000,
            kv_event_delay_us: 2_000,
            sample_interval_us: 1_000_000,
            intra_node_bandwidth_gbps: 64.0,
            intra_node_latency_us: 20,
            embedding_cache_images: 256,
        }
    }
}

/// Service-level targets used to compute "goodput" (requests that met both).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlaConfig {
    pub ttft_ms: f64,
    pub itl_ms: f64,
}

impl Default for SlaConfig {
    fn default() -> Self {
        Self { ttft_ms: 500.0, itl_ms: 50.0 }
    }
}

// ---------------------------------------------------------------- scenario

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Seed for every random choice in the run. Same scenario + same seed +
    /// same router = identical run.
    #[serde(default)]
    pub seed: u64,
    /// Stop generating new sessions after this much simulated time
    /// (None = run until stopped).
    #[serde(default)]
    pub duration_s: Option<f64>,
    pub model: ModelSpec,
    /// Extra / overriding GPU catalog entries.
    #[serde(default)]
    pub gpus: Vec<GpuSpec>,
    pub nodes: Vec<NodeConfig>,
    pub links: Vec<LinkConfig>,
    /// Name of the node hosting the frontend + router. All requests enter
    /// and all tokens leave through it.
    pub gateway: String,
    /// If empty, one `Aggregated` worker is created per GPU.
    #[serde(default)]
    pub workers: Vec<WorkerConfig>,
    pub workload: WorkloadConfig,
    pub router: RouterConfig,
    #[serde(default)]
    pub engine: EngineConfig,
    #[serde(default)]
    pub sla: SlaConfig,
}
