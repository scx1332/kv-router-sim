// Resolve a Scenario into a ClusterInfo the way the engine does (§4.4/§4.5):
// node ids in declaration order, workers per GPU, KV capacity, all-pairs
// shortest-by-latency paths.

import { DEFAULT_ENGINE } from '../api/defaults';
import type { ClusterInfo, GpuSpec, LinkId, NodeInfo, Scenario, WorkerInfo } from '../api/types';

export const BUILTIN_GPUS: GpuSpec[] = [
  g('rtx-3060', 12.0, 2_500.0, 45.0, 0.06, 20.0),
  g('rtx-4070-ti', 16.0, 5_500.0, 80.0, 0.04, 45.0),
  g('rtx-3090', 24.0, 6_000.0, 75.0, 0.035, 45.0),
  g('rtx-4090', 24.0, 10_000.0, 110.0, 0.03, 80.0),
  g('rtx-5090', 32.0, 15_000.0, 150.0, 0.025, 110.0),
  g('l40s', 48.0, 11_000.0, 100.0, 0.025, 90.0),
  g('a100-80', 80.0, 14_000.0, 110.0, 0.02, 100.0),
  g('h100-80', 80.0, 25_000.0, 160.0, 0.015, 180.0),
];

function g(name: string, vram_gb: number, prefill_tps: number, decode_tps: number, decode_batch_slope: number, encode_ips: number): GpuSpec {
  return { name, vram_gb, prefill_tps, decode_tps, decode_batch_slope, encode_ips };
}

export function buildCluster(s: Scenario): ClusterInfo {
  const engine = { ...DEFAULT_ENGINE, ...(s.engine ?? {}) };
  const catalog = new Map<string, GpuSpec>();
  for (const c of BUILTIN_GPUS) catalog.set(c.name, c);
  for (const c of s.gpus ?? []) catalog.set(c.name, c);

  const nodeIdx = new Map<string, number>();
  const nodes: NodeInfo[] = s.nodes.map((n, i) => {
    nodeIdx.set(n.name, i);
    return {
      id: i,
      name: n.name,
      kind: n.kind ?? 'host',
      gpus: (n.gpus ?? []).map((gpu, index) => ({ index, gpu, worker: null })),
      pos: n.pos ?? null,
    };
  });
  const gateway = nodeIdx.get(s.gateway);
  if (gateway === undefined) throw new Error(`gateway ${s.gateway} is not a node`);

  const links = s.links.map((l, i) => {
    const a = nodeIdx.get(l.a);
    const b = nodeIdx.get(l.b);
    if (a === undefined || b === undefined) throw new Error(`link ${l.a}-${l.b}: unknown node`);
    return { id: i, a, b, bandwidth_gbps: l.bandwidth_gbps, latency_us: l.latency_us };
  });

  const workerCfgs =
    s.workers && s.workers.length
      ? s.workers
      : s.nodes.flatMap((n) => (n.gpus ?? []).map((_, gi) => ({ node: n.name, gpu: gi, role: 'aggregated' as const, name: null })));

  const block = s.model.kv_bytes_per_token * engine.kv_block_size;
  const workers: WorkerInfo[] = workerCfgs.map((wc, id) => {
    const ni = nodeIdx.get(wc.node);
    if (ni === undefined) throw new Error(`worker on unknown node ${wc.node}`);
    const gi = wc.gpu ?? 0;
    const slot = nodes[ni].gpus[gi];
    if (!slot) throw new Error(`worker ${wc.node}/gpu${gi}: no such card`);
    slot.worker = id;
    const gpu = catalog.get(slot.gpu);
    if (!gpu) throw new Error(`unknown card ${slot.gpu}`);
    const kvBytes = (gpu.vram_gb - s.model.weights_gb - engine.gpu_memory_overhead_gb) * 1e9;
    const cap = wc.role === 'encode' ? 0 : Math.floor(kvBytes / block);
    if (wc.role !== 'encode' && cap <= 0) throw new Error(`${wc.node}/gpu${gi}: model does not fit`);
    return {
      id,
      name: wc.name ?? `${wc.node}/gpu${gi}`,
      role: wc.role,
      node: ni,
      gpu_index: gi,
      gpu,
      kv_capacity_blocks: cap,
      max_batch_size: engine.max_batch_size,
      alive: true,
    };
  });

  // Floyd-Warshall on latency, remembering the first hop to rebuild link lists.
  const n = nodes.length;
  const INF = Number.POSITIVE_INFINITY;
  const dist = new Float64Array(n * n).fill(INF);
  const next = new Int32Array(n * n).fill(-1);
  const viaLink = new Int32Array(n * n).fill(-1);
  for (let i = 0; i < n; i++) {
    dist[i * n + i] = 0;
    next[i * n + i] = i;
  }
  for (const l of links) {
    for (const [a, b] of [
      [l.a, l.b],
      [l.b, l.a],
    ]) {
      if (l.latency_us < dist[a * n + b]) {
        dist[a * n + b] = l.latency_us;
        next[a * n + b] = b;
        viaLink[a * n + b] = l.id;
      }
    }
  }
  for (let k = 0; k < n; k++)
    for (let i = 0; i < n; i++)
      for (let j = 0; j < n; j++) {
        const d = dist[i * n + k] + dist[k * n + j];
        if (d < dist[i * n + j]) {
          dist[i * n + j] = d;
          next[i * n + j] = next[i * n + k];
        }
      }

  const latency_us: number[] = [];
  const bandwidth_gbps: number[] = [];
  const pathLinks: LinkId[][] = [];
  for (let a = 0; a < n; a++)
    for (let b = 0; b < n; b++) {
      if (a === b) {
        latency_us.push(engine.intra_node_latency_us);
        bandwidth_gbps.push(engine.intra_node_bandwidth_gbps);
        pathLinks.push([]);
        continue;
      }
      const ls: LinkId[] = [];
      let bw = INF;
      let cur = a;
      let guard = 0;
      while (cur !== b && next[cur * n + b] >= 0 && guard++ < n) {
        const hop = next[cur * n + b];
        const lid = viaLink[cur * n + hop];
        ls.push(lid);
        bw = Math.min(bw, links[lid].bandwidth_gbps);
        cur = hop;
      }
      latency_us.push(Number.isFinite(dist[a * n + b]) ? dist[a * n + b] : 0);
      bandwidth_gbps.push(Number.isFinite(bw) ? bw : 0);
      pathLinks.push(ls);
    }

  return {
    model: { ...s.model, compute_scale: s.model.compute_scale ?? 1, vision: s.model.vision ?? null },
    kv_block_size: engine.kv_block_size,
    nodes,
    links,
    gateway,
    workers,
    paths: { n, latency_us, bandwidth_gbps, links: pathLinks },
  };
}
