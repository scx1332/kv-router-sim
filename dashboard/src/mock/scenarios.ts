// Scenarios of the demo mode. MOCK_SCENARIOS are the real presets
// (scenarios/*.toml) exactly as the server returns them from
// GET /api/scenarios/<id>, snapshotted into presets.json, so demo mode offers
// the same ids, names, hardware and workloads (refresh presets.json when the
// presets change). EXTRA_SCENARIOS are hand-built shapes the tests use, e.g.
// a 40-GPU rack to stress the topology layout.

import type { Scenario, TrafficClass } from '../api/types';
import presets from './presets.json';

const llama8bQ4 = {
  name: 'llama-3-8b-q4',
  weights_gb: 5.5,
  kv_bytes_per_token: 131072,
  compute_scale: 1.0,
  max_context_tokens: 16384,
  vision: null,
};

const chat: TrafficClass = {
  name: 'chat',
  weight: 3,
  system_prompts: { count: 4, zipf_s: 1.1, tokens: { dist: 'uniform', min: 300, max: 900 } },
  turns: { dist: 'uniform', min: 3, max: 10 },
  user_tokens: { dist: 'log_normal', median: 220, sigma: 0.8, min: 8, max: 1500 },
  output_tokens: { dist: 'log_normal', median: 200, sigma: 0.6, min: 8, max: 900 },
  think_time_s: { dist: 'exponential', mean: 3 },
};

const rag: TrafficClass = {
  name: 'rag',
  weight: 1,
  system_prompts: { count: 2, zipf_s: 0, tokens: { dist: 'fixed', value: 400 } },
  turns: { dist: 'uniform', min: 1, max: 3 },
  user_tokens: { dist: 'log_normal', median: 50, sigma: 0.5, min: 8, max: 300 },
  output_tokens: { dist: 'log_normal', median: 220, sigma: 0.5, min: 16, max: 900 },
  think_time_s: { dist: 'exponential', mean: 6 },
  docs: { pool: { count: 40, zipf_s: 1.0, tokens: { dist: 'uniform', min: 500, max: 2000 } }, per_turn: { dist: 'uniform', min: 1, max: 3 } },
};

export interface MockScenarioEntry {
  id: string;
  scenario: Scenario;
}

const homelab: Scenario = {
  name: 'Home lab — 3 PCs, aggregated',
  description:
    'Three desktop PCs with mixed consumer cards behind one switch. Every card runs an aggregated engine (prefill + decode). Multi-turn chat with shared system prompts: a good first look at KV-aware routing.',
  seed: 42,
  duration_s: null,
  model: llama8bQ4,
  nodes: [
    { name: 'gateway', kind: 'host', gpus: [] },
    { name: 'switch', kind: 'switch' },
    { name: 'pc-1', gpus: ['rtx-4090', 'rtx-4090'] },
    { name: 'pc-2', gpus: ['rtx-3090', 'rtx-3060'] },
    { name: 'pc-3', gpus: ['rtx-5090'] },
  ],
  links: [
    { a: 'gateway', b: 'switch', bandwidth_gbps: 10, latency_us: 60 },
    { a: 'switch', b: 'pc-1', bandwidth_gbps: 10, latency_us: 80 },
    { a: 'switch', b: 'pc-2', bandwidth_gbps: 2.5, latency_us: 120 },
    { a: 'switch', b: 'pc-3', bandwidth_gbps: 1, latency_us: 150 },
  ],
  gateway: 'gateway',
  workers: [],
  workload: { arrival: { kind: 'poisson', rate: 0.55 }, classes: [chat, rag], max_sessions: null },
  router: { kind: 'kv', seed: 1, params: {} },
  engine: { max_batch_size: 24, max_prefill_tokens_per_step: 1024 },
  sla: { ttft_ms: 800, itl_ms: 60 },
};

const disagg: Scenario = {
  name: 'Disaggregated prefill / decode',
  description:
    'Two prefill PCs (RTX 4090, RTX 3090) and two decode servers (A100 80 GB, L40S). Prompts are long (RAG), so prefill and decode are split: the KV cache travels prefill → decode over a 25 Gb/s core. Try degrading a link.',
  seed: 7,
  duration_s: null,
  model: { ...llama8bQ4, name: 'llama-3-8b-fp16', weights_gb: 16 },
  nodes: [
    { name: 'gateway', kind: 'host', gpus: [], pos: [400, 0] },
    { name: 'core', kind: 'switch', pos: [400, 110] },
    { name: 'prefill-1', gpus: ['rtx-4090'], pos: [100, 260] },
    { name: 'prefill-2', gpus: ['rtx-3090'], pos: [300, 260] },
    { name: 'decode-1', gpus: ['a100-80'], pos: [500, 260] },
    { name: 'decode-2', gpus: ['l40s'], pos: [700, 260] },
  ],
  links: [
    { a: 'gateway', b: 'core', bandwidth_gbps: 25, latency_us: 40 },
    { a: 'core', b: 'prefill-1', bandwidth_gbps: 25, latency_us: 60 },
    { a: 'core', b: 'prefill-2', bandwidth_gbps: 25, latency_us: 60 },
    { a: 'core', b: 'decode-1', bandwidth_gbps: 25, latency_us: 60 },
    { a: 'core', b: 'decode-2', bandwidth_gbps: 10, latency_us: 90 },
  ],
  gateway: 'gateway',
  workers: [
    { node: 'prefill-1', gpu: 0, role: 'prefill' },
    { node: 'prefill-2', gpu: 0, role: 'prefill' },
    { node: 'decode-1', gpu: 0, role: 'decode' },
    { node: 'decode-2', gpu: 0, role: 'decode' },
  ],
  workload: {
    arrival: { kind: 'poisson', rate: 1.1 },
    classes: [
      { ...rag, weight: 2 },
      { ...chat, weight: 1 },
    ],
    max_sessions: null,
  },
  router: { kind: 'kv', seed: 1, params: {} },
  engine: { max_batch_size: 48, max_prefill_tokens_per_step: 2048 },
  sla: { ttft_ms: 1200, itl_ms: 40 },
};

const vlm: Scenario = {
  name: 'VLM — encode → prefill → decode',
  description:
    'A vision-language model served as an E/P/D pipeline: images go to dedicated encode GPUs, embeddings to a prefill GPU, KV to decode GPUs. Popular images hit the encoder\'s embedding cache.',
  seed: 11,
  duration_s: null,
  model: {
    name: 'qwen2-vl-7b',
    weights_gb: 9,
    kv_bytes_per_token: 57344,
    compute_scale: 1.0,
    max_context_tokens: 16384,
    vision: { tokens_per_image: 576, embed_bytes_per_token: 7168, image_bytes: 450_000 },
  },
  nodes: [
    { name: 'gateway', kind: 'host', gpus: [] },
    { name: 'switch', kind: 'switch' },
    { name: 'enc-pc', gpus: ['rtx-3060', 'rtx-3060'] },
    { name: 'prefill-pc', gpus: ['rtx-4090'] },
    { name: 'decode-pc', gpus: ['l40s', 'l40s'] },
  ],
  links: [
    { a: 'gateway', b: 'switch', bandwidth_gbps: 10, latency_us: 50 },
    { a: 'switch', b: 'enc-pc', bandwidth_gbps: 2.5, latency_us: 100 },
    { a: 'switch', b: 'prefill-pc', bandwidth_gbps: 10, latency_us: 80 },
    { a: 'switch', b: 'decode-pc', bandwidth_gbps: 10, latency_us: 80 },
  ],
  gateway: 'gateway',
  workers: [
    { node: 'enc-pc', gpu: 0, role: 'encode' },
    { node: 'enc-pc', gpu: 1, role: 'encode' },
    { node: 'prefill-pc', gpu: 0, role: 'prefill' },
    { node: 'decode-pc', gpu: 0, role: 'decode' },
    { node: 'decode-pc', gpu: 1, role: 'decode' },
  ],
  workload: {
    arrival: { kind: 'poisson', rate: 0.9 },
    classes: [
      {
        name: 'vision-chat',
        weight: 2,
        system_prompts: { count: 3, zipf_s: 1.0, tokens: { dist: 'uniform', min: 200, max: 600 } },
        turns: { dist: 'uniform', min: 1, max: 4 },
        user_tokens: { dist: 'log_normal', median: 40, sigma: 0.5, min: 4, max: 200 },
        output_tokens: { dist: 'log_normal', median: 140, sigma: 0.5, min: 8, max: 600 },
        think_time_s: { dist: 'exponential', mean: 5 },
        images: { pool: { count: 60, zipf_s: 0.9 }, per_session: { dist: 'uniform', min: 1, max: 5 } },
      },
      { ...chat, weight: 1 },
    ],
    max_sessions: null,
  },
  router: { kind: 'kv', seed: 1, params: {} },
  engine: { max_batch_size: 32, max_prefill_tokens_per_step: 2048 },
  sla: { ttft_ms: 1500, itl_ms: 50 },
};

function rack(): Scenario {
  const cards = ['l40s', 'rtx-4090', 'a100-80', 'rtx-5090', 'rtx-3090'];
  const nodes: Scenario['nodes'] = [
    { name: 'gateway', kind: 'host', gpus: [] },
    { name: 'spine', kind: 'switch' },
    { name: 'leaf-a', kind: 'switch' },
    { name: 'leaf-b', kind: 'switch' },
  ];
  const links: Scenario['links'] = [
    { a: 'gateway', b: 'spine', bandwidth_gbps: 100, latency_us: 20 },
    { a: 'spine', b: 'leaf-a', bandwidth_gbps: 100, latency_us: 30 },
    { a: 'spine', b: 'leaf-b', bandwidth_gbps: 100, latency_us: 30 },
  ];
  for (let i = 0; i < 10; i++) {
    const name = `node-${String(i + 1).padStart(2, '0')}`;
    nodes.push({ name, gpus: Array(4).fill(cards[i % cards.length]) });
    links.push({ a: i < 5 ? 'leaf-a' : 'leaf-b', b: name, bandwidth_gbps: i === 7 ? 10 : 25, latency_us: 50 });
  }
  return {
    name: 'Rack — 40 GPUs, 10 hosts',
    description:
      'Ten 4-GPU servers with five different card models under a two-leaf fabric. Every card is an aggregated worker. Shows how routing behaves at scale and why card speed matters.',
    seed: 3,
    duration_s: null,
    model: llama8bQ4,
    nodes,
    links,
    gateway: 'gateway',
    workers: [],
    workload: { arrival: { kind: 'poisson', rate: 6 }, classes: [chat, rag], max_sessions: null },
    router: { kind: 'kv', seed: 1, params: {} },
    engine: { max_batch_size: 32, max_prefill_tokens_per_step: 1024 },
    sla: { ttft_ms: 800, itl_ms: 60 },
  };
}

export const MOCK_SCENARIOS: MockScenarioEntry[] = presets as unknown as MockScenarioEntry[];

export const EXTRA_SCENARIOS: MockScenarioEntry[] = [
  { id: 'homelab-agg', scenario: homelab },
  { id: 'disagg-pd', scenario: disagg },
  { id: 'vlm-mini', scenario: vlm },
  { id: 'rack-40', scenario: rack() },
];

/** Every scenario shape, for tests. */
export const TEST_SCENARIOS: MockScenarioEntry[] = [...MOCK_SCENARIOS, ...EXTRA_SCENARIOS];
