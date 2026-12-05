# routerlab — architecture

routerlab is a **simulated GPU cluster for developing LLM request routers**,
modelled on the router of [NVIDIA Dynamo](https://docs.nvidia.com/dynamo/latest/)
(v1.7). Nothing here runs a real model: PCs, GPU cards, the network and the
inference engines are artificial, driven by a deterministic discrete-event
simulator. What *is* real is the routing problem — where to send each request
so that it starts fast (TTFT), streams smoothly (ITL) and reuses KV cache — and
the `Router` trait you implement to solve it.

```
            scenario.toml
                 │
┌────────────────▼─────────────────┐    Router trait    ┌──────────────────┐
│ lab-sim  (engine)                │◄──────────────────►│ lab-router       │
│ workload ─► gateway ─► workers   │  route() / events  │ rr, random, kv … │
│ network, KV pools, mock inference│                    └──────────────────┘
└────────────────┬─────────────────┘
                 │ snapshots, metrics, log events
┌────────────────▼─────────────────┐   REST + WebSocket  ┌─────────────────┐
│ lab-server (axum, CLI `routerlab`)│◄──────────────────►│ dashboard (React)│
└──────────────────────────────────┘                     └─────────────────┘
```

## 1. Layout and ownership

| Path | What | Depends on |
|---|---|---|
| `crates/lab-types` | **The contract**: scenario format, `Router` trait, wire JSON. Logic-free. | — |
| `crates/lab-sim` | Discrete-event engine: workload, network, workers, KV pools, mock inference, metrics. | lab-types |
| `crates/lab-router` | Routing policies. | lab-types |
| `crates/lab-server` | Binary `routerlab`: HTTP/WS backend + headless CLI. | all three |
| `dashboard/` | React + Vite + TypeScript UI. | wire JSON only |
| `scenarios/*.toml` | Preset scenarios. | — |

`lab-sim` and `lab-router` never depend on each other; they meet only through
the `Router` trait. `lab-types` changes must stay additive and be reported,
because the dashboard mirrors `lab_types::wire` by hand in TypeScript.

## 2. Vocabulary (Dynamo ↔ routerlab)

* **Worker** — one inference engine on one GPU card. Roles: `encode` (vision
  encoder), `prefill`, `decode`, `aggregated` (prefill + decode on one card).
* **Prefill** — processing the whole prompt in one parallel pass to build its
  **KV cache**. Cost grows with the number of *new* prompt tokens. Determines
  **TTFT** (time to first token).
* **Decode** — generating output tokens one per engine step, for all sequences
  in the batch at once (continuous batching). Determines **ITL** (inter-token
  latency).
* **KV block** — `kv_block_size` tokens of KV cache. A block's **sequence
  hash** covers its tokens and everything before them, so two prompts share
  their first *k* hashes iff they share their first *k* blocks of tokens.
* **KV-aware routing** — send a request to the worker that already caches the
  longest prefix of it (less prefill), balanced against that worker's load.
* **Disaggregated serving** — separate prefill and decode workers; the KV
  cache is copied prefill → decode over the network (Dynamo: NIXL).
* **E/P/D** — encode → prefill → decode pipeline for VLM requests.

## 3. Request lifecycle

All requests enter and leave through the **gateway** node (frontend + router).

```
arrive ─► [route Encode ─► image upload ─► encode ─►] route Prefill
       ─► [embedding transfer ─►] prefill queue ─► prefill
       ─► (prefill worker can decode?) ── yes ─► decode on the same worker
                                       └─ no ──► route Decode ─► decode queue
                                                 ─► KV transfer ─► decode
       ─► tokens stream to the gateway ─► finish
```

1. **Arrival** at the gateway. The engine builds a `RouteRequest` (block
   hashes of the prompt, image ids — never the output).
2. **Encode** (only if the request has images *and* the cluster has encode
   workers): `route(Encode)`; images upload gateway → encode node
   (`n_images * image_bytes`); the encode worker runs jobs FIFO, one at a time,
   taking `uncached_images / encode_ips` seconds (images in its LRU embedding
   cache are free). If there are images but no encode worker, the prefill
   worker encodes inline: the encode time is added to the request's first
   prefill step.
3. **Prefill**: `route(Prefill)` is called at arrival, or when encoding ends.
   The target may be any worker that `can_prefill()`. Embeddings (if encoded
   remotely) transfer encode node → prefill node
   (`n_images * tokens_per_image * embed_bytes_per_token`). The request then
   joins the worker's queue after the gateway → worker path latency.
4. **Hand-off**: if the prefill worker `can_decode()`, it simply keeps the
   request. Otherwise, when prefill ends the router gets `PrefillDone` and
   `route(Decode)`; the request joins the decode worker's queue; once admitted
   there, the KV blocks the decode worker lacks are transferred prefill node →
   decode node (`missing_tokens * kv_bytes_per_token`) while the sequence holds
   its batch slot (`awaiting_kv`). The prefill worker keeps the blocks pinned
   until the transfer ends, then keeps them as cache.
5. **Decode** until `output_tokens` are generated. A token emitted by a worker
   reaches the gateway after the worker → gateway path latency; TTFT, ITL and
   end-to-end latency are measured at the gateway. The router gets
   `FirstToken` and `Finished`.
6. **Next turn**: the session sends its next turn `think_time` after the
   previous answer finished. A failed/rejected turn ends the session.

An invalid routing decision (dead worker, wrong role) fails the request.

## 4. Engine model (`lab-sim`)

### 4.1 Discrete-event core
A binary heap of `(time, seq)` events and a virtual clock in microseconds.
All randomness comes from RNGs seeded by `Scenario::seed`: the same scenario,
seed and router give a bit-identical run. No wall clock, threads or I/O.

### 4.2 Mock inference (`PerfModel`)
The "GPU" is a set of timing functions behind a swappable trait:

```rust
pub trait PerfModel: Send {
    /// Vision-encode `images` images.
    fn encode_us(&self, gpu: &GpuSpec, model: &ModelSpec, images: u32) -> u64;
    /// One engine step that prefills `prefill_tokens` prompt tokens and
    /// decodes one token for each of `decode_seqs` sequences.
    fn step_us(&self, gpu: &GpuSpec, model: &ModelSpec, engine: &EngineConfig,
               prefill_tokens: u32, decode_seqs: u32) -> u64;
}
```

Default `LinearPerfModel`, with `s = model.compute_scale`:

```
encode_us  = images * 1e6 / gpu.encode_ips
prefill_us = prefill_tokens * 1e6 * s / gpu.prefill_tps
decode_us  = 0                                                     if decode_seqs == 0
           = 1e6 * s / gpu.decode_tps * (1 + gpu.decode_batch_slope * (decode_seqs - 1))
step_us    = engine.step_overhead_us + prefill_us + decode_us
```

### 4.3 Worker engine loop (prefill / decode / aggregated)
A worker alternates *steps*; everything changes only at step boundaries.

* **Queue** (FIFO) of requests waiting for admission.
* **Batch** of at most `max_batch_size` running sequences, each `prefilling`
  (N prompt tokens left), `awaiting_kv` (transfer in flight) or `decoding`.
* **At a step boundary**: (1) finish bookkeeping of the step that just ended;
  (2) admit from the queue head while there is a batch slot and KV memory
  (head-of-line blocking otherwise); (3) build the next step: every `decoding`
  sequence gets one token; `prefilling` sequences share
  `max_prefill_tokens_per_step` tokens in admission order (chunked prefill);
  (4) if the step is empty the worker idles until something arrives, else
  schedule its end `step_us` later.
* A sequence whose prefill completes in a step **emits its first token at the
  end of that same step** (local prefill). A sequence that received its KV by
  transfer emits its first token at the end of its first decode step.
* Because prefill tokens and decode tokens share a step, a long prefill on an
  aggregated worker stretches the step and every decoding sequence's ITL —
  the interference that motivates disaggregation.

### 4.4 KV pool (per worker)
Capacity in blocks:

```
kv_capacity_blocks = floor((vram_gb - weights_gb - gpu_memory_overhead_gb) * 1e9
                           / (kv_bytes_per_token * kv_block_size))
```

(must be > 0 or the scenario is invalid). Blocks are keyed by sequence hash,
reference-counted while pinned by running sequences, and otherwise kept as
**cached** blocks, evicted LRU when space is needed. A freed sequence releases
its blocks tail-first so that prefixes outlive suffixes.

Admission of a request with `P` prompt tokens and `O` output tokens:
* `hit` = longest prefix of its block hashes present in the pool → those
  blocks are pinned and their tokens are **cached tokens** (no prefill work).
  At least one token is always computed.
* It needs `ceil((P + O) / block_size) - hit` new blocks (only
  `ceil(P / block_size) - hit` on a prefill-only worker), taken from free
  space, then by evicting cached blocks. Not enough → it waits in the queue.
  Can never fit → the request fails.
* A block becomes shareable (visible to later lookups and announced with
  `KvEvent::Stored`) only once computed: prompt blocks when prefill (or the KV
  transfer) completes, output blocks at the latest when the request finishes.
  Evictions are announced with `KvEvent::Removed`. Events reach the router
  `kv_event_delay_us` later.

### 4.5 Network
Nodes (hosts and switches) joined by undirected links with a bandwidth and a
latency. Paths are shortest-by-latency, precomputed into
`ClusterInfo::paths`. Two kinds of traffic:

* **Control / token messages**: path latency only.
* **Bulk transfers** (images, embeddings, KV):
  `duration = path latency + bytes * 8 / effective_bandwidth`, where
  `effective_bandwidth = min over path links of bandwidth / (1 + transfers
  already active on that link)` evaluated when the transfer starts. Transfers
  inside one host use `intra_node_bandwidth_gbps` / `intra_node_latency_us`.
  Each transfer is logged as `LogEvent::Transfer`.

### 4.6 Workload
`Arrival` creates **sessions**; a session picks a `TrafficClass` by weight and
plays its turns (see `TrafficClass` docs for prompt construction). Tokens are
synthetic `u32`s; pool items (system prompts, documents, images) are generated
deterministically so the same item always produces the same tokens. An image
contributes `tokens_per_image` tokens derived from its id. A session ends when
its turns are done or the next prompt would exceed `max_context_tokens`. After
`duration_s`, no new sessions or turns start; the run is finished when nothing
is in flight.

### 4.7 Load reports, faults, live changes
* Every `load_report_interval_us` each worker publishes a `WorkerLoad`; the
  router sees only the last published values (`RouteContext::loads`).
* Killing a worker fails every request it holds (and transfers to/from it),
  clears its KV pool (`KvEvent::Cleared`) and notifies the router. Reviving
  brings it back empty.
* Links can be re-parameterised live (affects transfers that start later).
* The arrival rate can be scaled live; the router can be hot-swapped (the new
  router gets `init` plus `Stored` events describing every worker's cache) or
  have a parameter changed.

### 4.8 Metrics
* **TTFT** = first token at gateway − arrival at gateway.
* **ITL** = gap between consecutive tokens of one request at the gateway.
* **E2E** = last token at gateway − arrival.
* **cache hit ratio** = cached prompt tokens / prompt tokens.
* **SLA ok** = `ttft <= sla.ttft_ms` and mean ITL `<= sla.itl_ms`;
  **goodput** = SLA-ok completions per second.
* A `MetricsPoint` every `sample_interval_us`; a `RequestRecord` per finished
  request; a `RunSummary` for the whole run.

### 4.9 Public API

```rust
pub struct Simulation { /* ... */ }

impl Simulation {
    pub fn new(scenario: Scenario, router: Box<dyn Router>) -> Result<Self, SimError>;
    pub fn with_perf_model(scenario: Scenario, router: Box<dyn Router>,
                           perf: Box<dyn PerfModel>) -> Result<Self, SimError>;

    pub fn scenario(&self) -> &Scenario;
    pub fn cluster(&self) -> &ClusterInfo;
    pub fn now(&self) -> SimTime;
    pub fn next_event_time(&self) -> Option<SimTime>;
    /// Process every event with time <= t; afterwards now() == t.
    pub fn run_until(&mut self, t: SimTime);
    /// Workload exhausted and nothing in flight.
    pub fn is_finished(&self) -> bool;

    pub fn snapshot(&self, max_requests: usize) -> Snapshot;
    /// Log events since the last drain (bounded buffer; oldest dropped).
    pub fn drain_events(&mut self) -> Vec<LogEvent>;
    pub fn set_event_log(&mut self, enabled: bool);
    /// All metrics points so far; `points[i].seq == i`.
    pub fn metrics(&self) -> &[MetricsPoint];
    /// Most recent finished requests (bounded).
    pub fn recent_records(&self) -> impl Iterator<Item = &RequestRecord>;
    pub fn summary(&self) -> RunSummary;

    pub fn set_arrival_scale(&mut self, scale: f64);
    pub fn set_router(&mut self, router: Box<dyn Router>);
    pub fn set_router_param(&mut self, name: &str, value: f64) -> Result<(), String>;
    pub fn set_worker_alive(&mut self, worker: WorkerId, alive: bool) -> Result<(), SimError>;
    pub fn set_link(&mut self, link: LinkId, bandwidth_gbps: Option<f64>,
                    latency_us: Option<u64>) -> Result<(), SimError>;
}

pub fn parse_scenario_toml(text: &str) -> Result<Scenario, SimError>;
/// Validate a scenario and resolve it into a ClusterInfo without running it.
pub fn build_cluster(scenario: &Scenario) -> Result<ClusterInfo, SimError>;
```

## 5. Routers (`lab-router`)

```rust
pub fn descriptors() -> Vec<RouterDescriptor>;
pub fn build_router(config: &RouterConfig) -> Result<Box<dyn Router>, String>;
```

| kind | Idea |
|---|---|
| `round-robin` | Rotate through eligible workers (Dynamo's default). |
| `random` | Uniform random eligible worker. |
| `least-loaded` | Fewest requests the router currently has in flight on the worker. |
| `p2c` | Power of two choices: sample two, keep the less loaded. |
| `session-affinity` | Stick a session to its first worker. |
| `kv` | Dynamo's KV-aware cost function (below). |
| `kv-plus` | `kv` + extensions Dynamo lacks: costs in estimated seconds of waiting on each card (card speed, batch-slot queueing, prefill/decode interference) and network-aware decode placement. A starting point for your own ideas. |
| `template` | Minimal commented skeleton to copy when writing your own policy. |

### Dynamo's KV cost function (`kv`)
Building blocks, mirroring Dynamo:

* **KV indexer** — a prefix (radix) tree over block hashes fed by `KvEvent`s;
  `find_matches(hashes)` returns, per worker, how many leading blocks of the
  prompt it caches (**overlap**). With `use_kv_events = 0` the router instead
  *predicts* cache contents from its own routing decisions, expiring them
  after `ttl_secs` (Dynamo's `--no-router-kv-events`).
* **Active sequences** — the router's own ledger of what it has sent where:
  prefill blocks still owed (charged from routing until `FirstToken`), decode
  blocks pinned (until `Finished`), and request counts.
* **Cost** (lower wins), per candidate worker:

```
raw_prefill_blocks      = active_prefill_blocks + incoming_prompt_blocks
adjusted_prefill_blocks = max(0, raw_prefill_blocks - overlap_score_credit * overlap_blocks)
potential_decode_blocks = active_decode_blocks + incoming_active_blocks
active_request_blocks   = decode_active_request_weight * active_requests
cost = prefill_load_scale * adjusted_prefill_blocks
     + potential_decode_blocks + active_request_blocks
```

* **Selection** — minimum cost; with `router_temperature > 0`, softmax
  sampling over normalised costs.
* **Disaggregated** — the prefill stage scores prefill workers with the
  prefill term only; the decode stage scores decode workers with
  `overlap_score_credit = 0` and no prefill term.

Defaults (Dynamo): `overlap_score_credit = 1.0`, `prefill_load_scale = 1.0`,
`decode_active_request_weight = 0.0`, `router_temperature = 0.0`.

Every policy fills `RouteExplain` so the dashboard can show why a worker won.

## 6. Backend (`lab-server`, binary `routerlab`)

CLI:

```
routerlab serve   [--host 127.0.0.1] [--port 7900] [--scenarios ./scenarios] [--static ./dashboard/dist]
                  [--autostart <scenario.toml|id> [--autostart-router KIND[:k=v...]]
                   [--autostart-speed 1] [--autostart-linger 30]]
routerlab run     <scenario.toml|id> [--router KIND] [--param k=v]... [--duration S] [--seed N] [--json]
routerlab compare <scenario.toml|id> --routers rr,kv,... [--duration S] [--json]
routerlab scenarios | routers
```

The server holds at most one live simulation, owned by a dedicated thread that
paces `run_until` against the wall clock (`speed` = simulated seconds per real
second; 0 = flat out) and publishes to all WebSocket clients.

**Autostart** (always-on mode). Without `--autostart` a run exists only after
`POST /api/sim/start`. With it, the simulation thread starts the scenario
itself, before the first request is served, and again once the server has
*rested* for `linger` of wall time. Resting means the run is `finished` or no
run is loaded (after a stop, or a crash that unloaded it). A user's run is
treated like any other, so the server always returns to the default traffic.
If what it rests on changes (a finished run is stopped), the linger starts
over. A `running` or `paused` run is never touched. The n-th automatic start
(n = 0, 1, …) uses seed `scenario.seed + n` and passes the configured speed
explicitly. A failed start is logged and retried a linger later (at least
1 s). The scenario must have a `duration_s`: restarting a bounded run,
rather than running one forever, is what bounds the engine's memory. Bad
flags stop `serve` at startup. The wire format is unchanged: clients just see
a new `hello`.

| Method | Path | Body → Response |
|---|---|---|
| GET | `/api/meta` | → `Meta` |
| GET | `/api/scenarios/{id}` | → `Scenario` |
| POST | `/api/sim/start` | `StartRequest` → `RunStatus` |
| POST | `/api/sim/control` | `ControlRequest` → `RunStatus` |
| POST | `/api/sim/command` | `SimCommand` → `{}` |
| GET | `/api/sim/state` | → `Snapshot` (404 if idle) |
| GET | `/api/sim/summary` | → `RunSummary` |
| GET | `/api/sim/records?limit=N` | → `RequestRecord[]` (most recent first) |
| POST | `/api/compare` | `CompareRequest` → `CompareResponse` |
| GET | `/api/ws` | WebSocket, server → client `WsMessage` |

Errors are non-2xx with an `ApiError` body. WebSocket flow: `hello` (or
`idle`) on connect and on every new run; then `snapshot` ~10×/s of wall time,
`metrics` when new points exist, `events` in bounded batches.

Dev ports: backend `7900`; Vite dev server `5173` proxying `/api` → `7900`.
In production the backend serves `dashboard/dist` itself.

## 7. Dashboard

Single-page React app; all state arrives over the WebSocket. Views: cluster
topology with live card state and animated transfers; KPI strip and time-series
charts; in-flight and finished requests with a per-request stage timeline;
router decision feed with the cost breakdown per candidate; router comparison;
controls (scenario, router + knobs, play/pause/step/speed, arrival scale, kill
worker, degrade link); and a glossary so every number on screen is explained.
`?mock=1` runs against an in-browser fake of the WebSocket protocol.

Every `hello` with a new run id resets the view: charts, lists, summary,
selection, frozen feeds. That includes a run the server started by itself.
A POST refused with 401/403 says "controls are locked". routerlab never sends
those statuses, but a proxy guarding the controls of a public deployment
does.
