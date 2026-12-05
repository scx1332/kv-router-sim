// Hand-written TypeScript mirror of the wire contract in `crates/lab-types`
// (wire.rs, cluster.rs, scenario.rs, router.rs, ids.rs).
//
// serde conventions reproduced here:
//  * field names are snake_case exactly as in Rust;
//  * newtype ids (`#[serde(transparent)]`) are plain JSON numbers;
//  * `BlockHash` is a 16-char lowercase hex string;
//  * `Option<T>` is `T | null` (fields marked `#[serde(default)]` may also be
//    absent on input, hence `?:` where the Rust side tolerates omission);
//  * unit-variant enums are snake_case strings; data enums are internally
//    tagged objects (`"type"`, or `"action"` for ControlRequest, `"dist"` for
//    Dist, `"kind"` for Arrival).
//  * every `*_us` value is microseconds of SIMULATED time.
//
// Keep this file a pure mirror: no helpers, no UI concerns.

// ----------------------------------------------------------------- ids.rs

/** Simulated time in microseconds since the start of the run. */
export type SimTime = number;
export type NodeId = number;
export type LinkId = number;
export type WorkerId = number;
/** u64 on the Rust side; safe as a JS number below 2^53. */
export type RequestId = number;
export type SessionId = number;
/** 16-char hex string (u64 does not fit a JSON number). */
export type BlockHash = string;

// ----------------------------------------------------------- scenario.rs

export interface GpuSpec {
  name: string;
  vram_gb: number;
  prefill_tps: number;
  decode_tps: number;
  decode_batch_slope: number;
  encode_ips: number;
}

export interface VisionSpec {
  tokens_per_image: number;
  embed_bytes_per_token: number;
  image_bytes: number;
}

export interface ModelSpec {
  name: string;
  weights_gb: number;
  kv_bytes_per_token: number;
  /** serde default 1.0 */
  compute_scale: number;
  max_context_tokens: number;
  /** Present when the model is a VLM. */
  vision?: VisionSpec | null;
}

export type NodeKind = 'host' | 'switch';

export interface NodeConfig {
  name: string;
  kind?: NodeKind;
  gpus?: string[];
  pos?: [number, number] | null;
}

export interface LinkConfig {
  a: string;
  b: string;
  bandwidth_gbps: number;
  latency_us: number;
}

export type WorkerRole = 'encode' | 'prefill' | 'decode' | 'aggregated';

export interface WorkerConfig {
  name?: string | null;
  node: string;
  gpu?: number;
  role: WorkerRole;
}

export type Dist =
  | { dist: 'fixed'; value: number }
  | { dist: 'uniform'; min: number; max: number }
  | { dist: 'log_normal'; median: number; sigma: number; min?: number | null; max?: number | null }
  | { dist: 'exponential'; mean: number };

export interface RateStep {
  at_s: number;
  rate: number;
}

export type Arrival =
  | { kind: 'poisson'; rate: number }
  | { kind: 'constant'; rate: number }
  | { kind: 'ramp'; from: number; to: number; over_s: number }
  | { kind: 'bursty'; base: number; burst: number; period_s: number; duty: number }
  | { kind: 'steps'; steps: RateStep[] };

export interface Pool {
  count: number;
  zipf_s?: number;
  tokens?: Dist | null;
}

export interface DocsConfig {
  pool: Pool;
  per_turn: Dist;
}

export interface ImagesConfig {
  pool: Pool;
  per_session: Dist;
}

export interface TrafficClass {
  name: string;
  /** serde default 1.0 */
  weight?: number;
  system_prompts: Pool;
  turns: Dist;
  user_tokens: Dist;
  output_tokens: Dist;
  think_time_s: Dist;
  docs?: DocsConfig | null;
  images?: ImagesConfig | null;
}

export interface WorkloadConfig {
  arrival: Arrival;
  classes: TrafficClass[];
  max_sessions?: number | null;
}

export interface RouterConfig {
  kind: string;
  seed?: number;
  params?: Record<string, number>;
}

/** `#[serde(default)]` on the struct: every field may be omitted on input. */
export interface EngineConfig {
  kv_block_size: number;
  max_batch_size: number;
  max_prefill_tokens_per_step: number;
  step_overhead_us: number;
  gpu_memory_overhead_gb: number;
  load_report_interval_us: number;
  kv_event_delay_us: number;
  sample_interval_us: number;
  intra_node_bandwidth_gbps: number;
  intra_node_latency_us: number;
  embedding_cache_images: number;
}

export interface SlaConfig {
  ttft_ms: number;
  itl_ms: number;
}

export interface Scenario {
  name: string;
  description?: string;
  seed?: number;
  duration_s?: number | null;
  model: ModelSpec;
  gpus?: GpuSpec[];
  nodes: NodeConfig[];
  links: LinkConfig[];
  gateway: string;
  workers?: WorkerConfig[];
  workload: WorkloadConfig;
  router: RouterConfig;
  engine?: Partial<EngineConfig>;
  sla?: Partial<SlaConfig>;
}

// ------------------------------------------------------------ cluster.rs

export interface GpuSlot {
  index: number;
  /** Catalog name of the card. */
  gpu: string;
  worker: WorkerId | null;
}

export interface NodeInfo {
  id: NodeId;
  name: string;
  kind: NodeKind;
  gpus: GpuSlot[];
  pos: [number, number] | null;
}

export interface LinkInfo {
  id: LinkId;
  a: NodeId;
  b: NodeId;
  bandwidth_gbps: number;
  latency_us: number;
}

export interface WorkerInfo {
  id: WorkerId;
  name: string;
  role: WorkerRole;
  node: NodeId;
  gpu_index: number;
  gpu: GpuSpec;
  /** 0 for encode workers. */
  kv_capacity_blocks: number;
  max_batch_size: number;
  alive: boolean;
}

/** All-pairs paths, row-major n x n; entry [a][a] holds intra-node values. */
export interface PathMatrix {
  n: number;
  latency_us: number[];
  bandwidth_gbps: number[];
  links: LinkId[][];
}

export interface ClusterInfo {
  model: ModelSpec;
  kv_block_size: number;
  nodes: NodeInfo[];
  links: LinkInfo[];
  gateway: NodeId;
  /** Indexed by WorkerId. */
  workers: WorkerInfo[];
  paths: PathMatrix;
}

// ------------------------------------------------------------- router.rs

export type Stage = 'encode' | 'prefill' | 'decode';

export interface CostTerm {
  name: string;
  value: number;
}

export interface CandidateScore {
  worker: WorkerId;
  overlap_blocks: number;
  /** Lower is better. */
  cost: number;
  terms: CostTerm[];
  probability?: number | null;
}

export interface RouteExplain {
  policy: string;
  candidates: CandidateScore[];
  note?: string | null;
}

export interface ParamSpec {
  name: string;
  description: string;
  default: number;
  min: number;
  max: number;
  step: number;
}

export interface RouterDescriptor {
  kind: string;
  title: string;
  description: string;
  params: ParamSpec[];
}

// --------------------------------------------------------------- wire.rs

export type RequestPhase =
  | 'encode_queued'
  | 'encoding'
  | 'embedding_transfer'
  | 'prefill_queued'
  | 'prefilling'
  | 'decode_queued'
  | 'kv_transfer'
  | 'decoding';

export interface RequestBrief {
  id: RequestId;
  session: SessionId;
  class: string;
  turn: number;
  phase: RequestPhase;
  phase_since_us: SimTime;
  arrival_us: SimTime;
  encode_worker: WorkerId | null;
  prefill_worker: WorkerId | null;
  decode_worker: WorkerId | null;
  prompt_tokens: number;
  /** None until prefill is admitted. */
  cached_tokens: number | null;
  /** Prompt tokens prefilled so far (excluding cached ones). */
  prefilled_tokens: number;
  output_tokens: number;
  generated_tokens: number;
  first_token_us: SimTime | null;
}

export interface WorkerState {
  id: WorkerId;
  alive: boolean;
  queue_len: number;
  pending_prefill_tokens: number;
  prefilling: number;
  decoding: number;
  awaiting_kv: number;
  kv_active_blocks: number;
  kv_cached_blocks: number;
  kv_capacity_blocks: number;
  /** Fraction of the last sample interval the GPU was executing steps. */
  util: number;
  last_step_us: number;
  last_step_prefill_tokens: number;
  last_step_decode_seqs: number;
  output_tps: number;
  prefill_tps: number;
  completed: number;
  output_tokens_total: number;
  prefill_tokens_total: number;
  cached_tokens_total: number;
}

export interface LinkState {
  id: LinkId;
  bandwidth_gbps: number;
  latency_us: number;
  active_transfers: number;
  util: number;
  bytes_total: number;
}

export interface Totals {
  sessions_started: number;
  arrived: number;
  completed: number;
  failed: number;
  rejected: number;
  in_flight: number;
  prompt_tokens: number;
  cached_tokens: number;
  output_tokens: number;
  kv_transfer_bytes: number;
  sla_ok: number;
}

export interface RouterStatus {
  kind: string;
  params: Record<string, number>;
}

export interface Snapshot {
  now_us: SimTime;
  finished: boolean;
  router: RouterStatus;
  arrival_scale: number;
  /** Indexed by WorkerId. */
  workers: WorkerState[];
  /** Indexed by LinkId. */
  links: LinkState[];
  /** In flight, oldest first, truncated to a server-chosen cap. */
  requests: RequestBrief[];
  totals: Totals;
}

export interface Pcts {
  count: number;
  mean: number;
  p50: number;
  p95: number;
  p99: number;
  max: number;
}

export interface WorkerPoint {
  util: number;
  running: number;
  queue_len: number;
  kv_used_frac: number;
  output_tps: number;
}

/** Covers (t_us - sample_interval_us, t_us]. */
export interface MetricsPoint {
  seq: number;
  t_us: SimTime;
  arrivals: number;
  completions: number;
  failures: number;
  in_flight: number;
  queued: number;
  output_tps: number;
  prefill_tps: number;
  cache_hit_ratio: number | null;
  ttft_ms: Pcts;
  itl_ms: Pcts;
  e2e_ms: Pcts;
  sla_ok_ratio: number | null;
  kv_transfer_bytes: number;
  /** Indexed by WorkerId. */
  workers: WorkerPoint[];
}

export type RequestStatus = 'completed' | 'failed' | 'rejected';

export interface Timeline {
  arrival_us: SimTime;
  encode_start_us: SimTime | null;
  encode_end_us: SimTime | null;
  prefill_enqueue_us: SimTime | null;
  prefill_start_us: SimTime | null;
  prefill_end_us: SimTime | null;
  decode_enqueue_us: SimTime | null;
  transfer_start_us: SimTime | null;
  transfer_end_us: SimTime | null;
  first_token_us: SimTime | null;
  finish_us: SimTime | null;
}

export interface RequestRecord {
  id: RequestId;
  session: SessionId;
  class: string;
  turn: number;
  status: RequestStatus;
  error?: string | null;
  prompt_tokens: number;
  cached_tokens: number;
  output_tokens: number;
  images: number;
  encode_worker: WorkerId | null;
  prefill_worker: WorkerId | null;
  decode_worker: WorkerId | null;
  kv_transfer_bytes: number;
  timeline: Timeline;
  ttft_us: number | null;
  itl_mean_us: number | null;
  itl_max_us: number | null;
  e2e_us: number | null;
  sla_ok: boolean;
}

export interface WorkerSummary {
  worker: WorkerId;
  name: string;
  util: number;
  completed: number;
  output_tokens: number;
  prefill_tokens: number;
  cached_tokens: number;
}

export interface RunSummary {
  scenario: string;
  router: RouterStatus;
  sim_duration_s: number;
  totals: Totals;
  ttft_ms: Pcts;
  itl_ms: Pcts;
  e2e_ms: Pcts;
  output_tps: number;
  requests_per_s: number;
  goodput_rps: number;
  cache_hit_ratio: number;
  sla_ok_ratio: number;
  workers: WorkerSummary[];
}

export type TransferKind = 'image' | 'embedding' | 'kv';

export interface RoutedEvent {
  type: 'routed';
  at_us: SimTime;
  request: RequestId;
  stage: Stage;
  /** null = rejected. */
  worker: WorkerId | null;
  explain: RouteExplain | null;
}

export interface TransferEvent {
  type: 'transfer';
  at_us: SimTime;
  end_us: SimTime;
  request: RequestId;
  kind: TransferKind;
  from: NodeId;
  to: NodeId;
  links: LinkId[];
  bytes: number;
}

export interface DoneEvent {
  type: 'done';
  at_us: SimTime;
  record: RequestRecord;
}

export interface WorkerStatusEvent {
  type: 'worker_status';
  at_us: SimTime;
  worker: WorkerId;
  alive: boolean;
}

export interface NoteEvent {
  type: 'note';
  at_us: SimTime;
  text: string;
}

export type LogEvent = RoutedEvent | TransferEvent | DoneEvent | WorkerStatusEvent | NoteEvent;

export type RunState = 'running' | 'paused' | 'finished';

export interface RunStatus {
  state: RunState;
  /** Target simulated seconds per wall-clock second. 0 = as fast as possible. */
  speed: number;
  achieved_speed: number;
  run_id: number;
}

export type WsMessage =
  | { type: 'hello'; run: RunStatus; scenario: Scenario; cluster: ClusterInfo; history: MetricsPoint[] }
  | { type: 'idle' }
  | { type: 'snapshot'; run: RunStatus; sim: Snapshot }
  | { type: 'metrics'; points: MetricsPoint[] }
  | { type: 'events'; events: LogEvent[]; dropped: number };

export interface StartRequest {
  scenario_id?: string | null;
  scenario?: Scenario | null;
  router?: RouterConfig | null;
  seed?: number | null;
  speed?: number | null;
  paused?: boolean;
}

export type ControlRequest =
  | { action: 'pause' }
  | { action: 'resume' }
  | { action: 'step'; sim_ms: number }
  | { action: 'set_speed'; speed: number }
  | { action: 'stop' };

export type SimCommand =
  | { type: 'set_arrival_scale'; scale: number }
  | { type: 'set_router'; config: RouterConfig }
  | { type: 'set_router_param'; name: string; value: number }
  | { type: 'set_worker_alive'; worker: WorkerId; alive: boolean }
  | { type: 'set_link'; link: LinkId; bandwidth_gbps?: number | null; latency_us?: number | null };

export interface ScenarioMeta {
  id: string;
  name: string;
  description: string;
}

export interface Meta {
  scenarios: ScenarioMeta[];
  routers: RouterDescriptor[];
  gpu_catalog: GpuSpec[];
}

export interface CompareRequest {
  scenario_id?: string | null;
  scenario?: Scenario | null;
  routers: RouterConfig[];
  duration_s?: number | null;
  seed?: number | null;
}

export interface CompareResponse {
  runs: RunSummary[];
}

export interface ApiError {
  error: string;
}
