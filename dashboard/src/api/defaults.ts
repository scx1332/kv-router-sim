// Mirrors of the Rust `Default` impls in scenario.rs. Used to fill fields that
// a `Scenario` may omit (`#[serde(default)]`).

import type { EngineConfig, Scenario, SlaConfig } from './types';

export const DEFAULT_ENGINE: EngineConfig = {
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
};

export const DEFAULT_SLA: SlaConfig = { ttft_ms: 500, itl_ms: 50 };

export function engineOf(s: Scenario): EngineConfig {
  return { ...DEFAULT_ENGINE, ...(s.engine ?? {}) };
}

export function slaOf(s: Scenario): SlaConfig {
  return { ...DEFAULT_SLA, ...(s.sla ?? {}) };
}
