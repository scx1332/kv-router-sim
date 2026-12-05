// Demo-mode routing policies. They mirror the real routers in crates/lab-router
// as observed on the wire: the same descriptors, eligibility rules, term names
// (credits negative, terms adding up to the cost), probabilities and note
// wording, so the dashboard behaves the same in demo mode. The numbers are an
// approximation of the real ones, not a copy.

import type { CandidateScore, ClusterInfo, RouteExplain, RouterConfig, RouterDescriptor, Stage, WorkerId } from '../api/types';
import { Rng } from './rng';

// Descriptors copied from the real server's GET /api/meta (descriptions
// abridged) so demo mode offers the same knobs with the same ranges.

const COND_PARAMS = [
  {
    name: 'conditional_disagg',
    description:
      'Conditional disaggregation (only matters when the cluster has prefill workers). Off = classic flow: prefill workers prefill, decode workers decode. On = a request whose new prompt tokens are below the threshold is prefilled locally on its decode worker.',
    default: 0,
    min: 0,
    max: 1,
    step: 1,
  },
  {
    name: 'conditional_disagg_eff_isl_threshold',
    description:
      "With conditional_disagg on: prompts needing fewer new tokens than this (prompt minus the best decode worker's cached prefix, if the router knows it) prefill locally on a decode worker. Dynamo's default is 2048.",
    default: 2048,
    min: 0,
    max: 65536,
    step: 128,
  },
];

const KV_PARAMS = [
  {
    name: 'overlap_score_credit',
    description:
      'How much prefill work one cached prompt block saves, in blocks. 1 = exactly its size (Dynamo default). 0 ignores the cache entirely (pure load balancing); above 1 chases cache hits even onto busier workers.',
    default: 1.0,
    min: 0,
    max: 4,
    step: 0.05,
  },
  {
    name: 'prefill_load_scale',
    description:
      'Weight of prefill work (prompt tokens still to compute, in blocks) against KV blocks held for decoding. Above 1 favours time-to-first-token; below 1 favours spreading decode memory. Dynamo default 1.',
    default: 1.0,
    min: 0,
    max: 10,
    step: 0.1,
  },
  {
    name: 'decode_active_request_weight',
    description: 'Extra cost per request already in flight on the worker, in block-equivalents. Dynamo default 0 (experimental there).',
    default: 0,
    min: 0,
    max: 512,
    step: 1,
  },
  {
    name: 'router_temperature',
    description:
      '0 = always pick the cheapest worker (ties at random). Above 0 = sample with a softmax over costs normalised to [0, 1]: 0.1 strongly prefers the cheapest, 10 is close to uniform.',
    default: 0,
    min: 0,
    max: 100,
    step: 0.05,
  },
  {
    name: 'use_kv_events',
    description:
      '1 = learn what each worker caches from its KV events (exact, slightly delayed). 0 = no events (Dynamo --no-router-kv-events): predict caches from this router\'s own decisions and forget each prediction ttl_secs later.',
    default: 1,
    min: 0,
    max: 1,
    step: 1,
  },
  {
    name: 'ttl_secs',
    description: "With use_kv_events = 0: how long the prediction 'this worker caches that prompt' is trusted after the router last sent the prompt there (Dynamo: router_ttl_secs, default 120 s).",
    default: 120,
    min: 1,
    max: 3600,
    step: 1,
  },
];

export const MOCK_ROUTERS: RouterDescriptor[] = [
  { kind: 'round-robin', title: 'Round robin', description: "Eligible workers take turns, per stage, regardless of load or cache. Dynamo's default.", params: COND_PARAMS },
  { kind: 'random', title: 'Random', description: 'A uniformly random eligible worker (seeded, so runs are reproducible).', params: COND_PARAMS },
  {
    kind: 'least-loaded',
    title: 'Least loaded',
    description: 'The eligible worker with the fewest requests this router has in flight on it (ties broken at random).',
    params: COND_PARAMS,
  },
  { kind: 'p2c', title: 'Power of two choices', description: 'Sample two eligible workers at random; the one with fewer requests in flight wins.', params: COND_PARAMS },
  {
    kind: 'session-affinity',
    title: 'Session affinity',
    description:
      'Each conversation sticks to the worker that served its first turn (per stage); new sessions, and sessions whose worker died, go to the least-loaded worker.',
    params: [
      {
        name: 'session_ttl_secs',
        description: "Forget a session's worker after this long without a new turn (bounds memory; a returning session is then placed afresh).",
        default: 600,
        min: 1,
        max: 86400,
        step: 1,
      },
      ...COND_PARAMS,
    ],
  },
  {
    kind: 'kv',
    title: 'KV-aware (Dynamo)',
    description:
      "Dynamo's KV router: send each request where the cached prefix and the load together make it cheapest. Cost = prefill work left after the cache hit + KV blocks the worker would hold for decoding (+ an optional per-request charge).",
    params: [...KV_PARAMS, ...COND_PARAMS],
  },
  {
    kind: 'kv-plus',
    title: 'KV-aware + card speed + network',
    description:
      "kv plus two extensions Dynamo's block-count cost lacks, each with its own switch: costs in estimated seconds on each worker's own card (fast cards get more work), and decode placement that adds the time to copy the missing KV across the network. With both switches off it behaves exactly like kv.",
    params: [
      ...KV_PARAMS,
      ...COND_PARAMS,
      {
        name: 'card_speed_normalisation',
        description:
          "1 = price work in estimated seconds on each worker's own card (prefill blocks via prefill_tps, the answer's decode time via decode_tps and the batch it would join), so faster cards get proportionally more work. 0 = Dynamo's block counts.",
        default: 1,
        min: 0,
        max: 1,
        step: 1,
      },
      {
        name: 'network_aware_decode',
        description:
          "1 = at the decode stage, add the time to copy the KV the candidate lacks from the prefill worker's node (uncontended estimate from the path's latency and bottleneck bandwidth).",
        default: 1,
        min: 0,
        max: 1,
        step: 1,
      },
      { name: 'assumed_output_tokens', description: 'Seconds mode only: answer length assumed when the request carries no expected_output_tokens hint.', default: 256, min: 1, max: 8192, step: 1 },
    ],
  },
  {
    kind: 'template',
    title: 'Template (first eligible)',
    description: 'A deliberately minimal skeleton: always the first eligible worker. Copy src/policies/template.rs to start your own router.',
    params: [],
  },
];

// ------------------------------------------------------------------ inputs

export interface MockRouteRequest {
  id: number;
  session: number;
  promptTokens: number;
  blockHashes: string[];
  imageIds: number[];
  encodeWorker: WorkerId | null;
  prefillWorker: WorkerId | null;
}

export interface MockWorkerLoad {
  alive: boolean;
  queued: number;
  running: number;
  pendingPrefillTokens: number;
  /** Encode workers: images queued or being encoded. */
  pendingImages: number;
}

export interface MockRouteContext {
  now: number;
  cluster: ClusterInfo;
  loads: MockWorkerLoad[];
  /** Leading prompt blocks each worker caches according to KV events. */
  overlap(hashes: string[], workers: WorkerId[]): number[];
  /** How many of these images the encode worker has in its embedding cache. */
  encCached(worker: WorkerId, images: number[]): number;
}

export type MockRouterEvent =
  | { type: 'prefill_done'; request: number; worker: WorkerId }
  | { type: 'first_token'; request: number; worker: WorkerId }
  | { type: 'finished'; request: number }
  | { type: 'failed'; request: number }
  | { type: 'worker_status'; worker: WorkerId; alive: boolean };

export interface MockDecision {
  worker: WorkerId | null;
  explain: RouteExplain | null;
  reason?: string;
}

export interface MockRouter {
  readonly kind: string;
  params(): Record<string, number>;
  setParam(name: string, value: number): string | null;
  route(stage: Stage, req: MockRouteRequest, ctx: MockRouteContext): MockDecision;
  onEvent(now: number, ev: MockRouterEvent): void;
}

export interface Eligible {
  workers: WorkerId[];
  /** The candidate-set part of the note, worded as the real server does. */
  scope: string;
}

/**
 * Who may serve a stage, as the real routers decide it: prefill goes to
 * prefill workers (plus aggregated ones) when any prefill worker is alive,
 * otherwise every aggregated/decode worker prefills locally; with
 * conditional_disagg on, short prompts also prefill locally on a decode worker.
 */
export function eligible(stage: Stage, ctx: MockRouteContext, req?: MockRouteRequest, p?: Record<string, number>): Eligible {
  const alive = ctx.cluster.workers.filter((w) => ctx.loads[w.id].alive);
  if (stage === 'encode') return { workers: alive.filter((w) => w.role === 'encode').map((w) => w.id), scope: 'encode workers' };
  const decoders = alive.filter((w) => w.role === 'decode' || w.role === 'aggregated').map((w) => w.id);
  if (stage === 'decode') return { workers: decoders, scope: 'decode-capable workers (KV will be transferred from the prefill worker)' };
  const pre = alive.filter((w) => w.role === 'prefill');
  if (!pre.length) {
    return { workers: alive.filter((w) => w.role !== 'encode').map((w) => w.id), scope: 'no dedicated prefill workers: aggregated/decode workers prefill locally' };
  }
  if (req && p && (p.conditional_disagg ?? 0) >= 0.5 && decoders.length) {
    const best = Math.max(0, ...ctx.overlap(req.blockHashes, decoders));
    const eff = Math.max(0, req.promptTokens - best * ctx.cluster.kv_block_size);
    const thr = p.conditional_disagg_eff_isl_threshold ?? 2048;
    if (eff < thr) {
      return { workers: decoders, scope: `conditional disaggregation: ${eff} new prompt tokens < ${thr}, so a decode worker prefills locally` };
    }
  }
  return {
    workers: [...pre, ...alive.filter((w) => w.role === 'aggregated')].map((w) => w.id),
    scope: 'disaggregated: prefill workers (and aggregated workers, if any)',
  };
}

// ------------------------------------------------------------------ ledger

/** The router's own book of what it sent where (Dynamo's active sequences). */
class Ledger {
  prefillBlocks: number[];
  decodeBlocks: number[];
  requests: number[];
  private byReq = new Map<number, { pw?: WorkerId; pb: number; dw?: WorkerId; db: number; rw: WorkerId[] }>();

  constructor(n: number) {
    this.prefillBlocks = new Array(n).fill(0);
    this.decodeBlocks = new Array(n).fill(0);
    this.requests = new Array(n).fill(0);
  }
  private entry(req: number) {
    let e = this.byReq.get(req);
    if (!e) {
      e = { pb: 0, db: 0, rw: [] };
      this.byReq.set(req, e);
    }
    return e;
  }
  chargePrefill(req: number, w: WorkerId, blocks: number) {
    const e = this.entry(req);
    e.pw = w;
    e.pb = blocks;
    this.prefillBlocks[w] += blocks;
    this.requests[w] += 1;
    e.rw.push(w);
  }
  chargeDecode(req: number, w: WorkerId, blocks: number, countRequest: boolean) {
    const e = this.entry(req);
    e.dw = w;
    e.db = blocks;
    this.decodeBlocks[w] += blocks;
    if (countRequest) {
      this.requests[w] += 1;
      e.rw.push(w);
    }
  }
  chargeRequest(req: number, w: WorkerId) {
    this.entry(req).rw.push(w);
    this.requests[w] += 1;
  }
  releasePrefill(req: number) {
    const e = this.byReq.get(req);
    if (!e || e.pw === undefined) return;
    this.prefillBlocks[e.pw] = Math.max(0, this.prefillBlocks[e.pw] - e.pb);
    e.pb = 0;
  }
  /** Prefill-only worker handed the request on: it no longer counts there. */
  releasePrefillWorkerRequest(req: number) {
    const e = this.byReq.get(req);
    if (!e || e.pw === undefined) return;
    const i = e.rw.indexOf(e.pw);
    if (i >= 0) {
      e.rw.splice(i, 1);
      this.requests[e.pw] = Math.max(0, this.requests[e.pw] - 1);
    }
  }
  releaseAll(req: number) {
    const e = this.byReq.get(req);
    if (!e) return;
    if (e.pw !== undefined) this.prefillBlocks[e.pw] = Math.max(0, this.prefillBlocks[e.pw] - e.pb);
    if (e.dw !== undefined) this.decodeBlocks[e.dw] = Math.max(0, this.decodeBlocks[e.dw] - e.db);
    for (const w of e.rw) this.requests[w] = Math.max(0, this.requests[w] - 1);
    this.byReq.delete(req);
  }
  clearWorker(w: WorkerId) {
    this.prefillBlocks[w] = 0;
    this.decodeBlocks[w] = 0;
    this.requests[w] = 0;
  }
}

/**
 * The real routers' selection rule: lowest cost, ties broken at random; or,
 * with router_temperature > 0, a softmax over costs normalised to [0, 1].
 * Returns the rule part of the note as the server words it.
 */
export function pickByCost(costs: number[], temperature: number, rng: Rng): { index: number; probs: number[] | null; rule: string } {
  const min = Math.min(...costs);
  const max = Math.max(...costs);
  if (temperature > 0 && costs.length > 1) {
    const span = max - min;
    const w = costs.map((c) => Math.exp(-(span > 0 ? (c - min) / span : 0) / temperature));
    const sum = w.reduce((a, b) => a + b, 0);
    const probs = w.map((x) => x / sum);
    let u = rng.next();
    let index = probs.length - 1;
    for (let i = 0; i < probs.length; i++) {
      u -= probs[i];
      if (u <= 0) {
        index = i;
        break;
      }
    }
    return { index, probs, rule: `softmax sample at router_temperature ${temperature}` };
  }
  const tol = 1e-9 * Math.max(1, Math.abs(min));
  const ties = costs.map((c, i) => (c - min <= tol ? i : -1)).filter((i) => i >= 0);
  const index = ties.length > 1 ? ties[rng.int(ties.length)] : ties[0];
  return { index, probs: null, rule: ties.length > 1 ? `lowest cost wins (${ties.length}-way tie broken at random)` : 'lowest cost wins' };
}

function tieRule(base: string, n: number) {
  return n > 1 ? `${base} (${n}-way tie broken at random)` : base;
}

// ------------------------------------------------------------ base policy

abstract class BaseRouter implements MockRouter {
  abstract readonly kind: string;
  protected ledger: Ledger;
  protected rng: Rng;
  protected p: Record<string, number>;
  protected cluster: ClusterInfo;
  private specs: RouterDescriptor['params'];

  constructor(cluster: ClusterInfo, cfg: RouterConfig, kind: string) {
    this.cluster = cluster;
    this.ledger = new Ledger(cluster.workers.length);
    this.rng = new Rng((cfg.seed ?? 0) + 17);
    this.specs = MOCK_ROUTERS.find((d) => d.kind === kind)?.params ?? [];
    this.p = {};
    for (const s of this.specs) this.p[s.name] = cfg.params?.[s.name] ?? s.default;
  }
  params() {
    return { ...this.p };
  }
  setParam(name: string, value: number): string | null {
    const spec = this.specs.find((s) => s.name === name);
    if (!spec) return `unknown parameter \`${name}\` for router \`${this.kind}\``;
    if (!(value >= spec.min && value <= spec.max)) return `${name} must be within [${spec.min}, ${spec.max}]`;
    this.p[name] = value;
    return null;
  }
  protected blocksCeil(req: MockRouteRequest) {
    return Math.ceil(req.promptTokens / this.cluster.kv_block_size);
  }
  /** Book-keeping shared by every policy once a worker is chosen. */
  protected account(stage: Stage, req: MockRouteRequest, w: WorkerId, overlap: number) {
    const blocks = this.blocksCeil(req);
    const role = this.cluster.workers[w].role;
    if (stage === 'encode') this.ledger.chargeRequest(req.id, w);
    else if (stage === 'prefill') {
      this.ledger.chargePrefill(req.id, w, Math.max(0, blocks - overlap));
      if (role !== 'prefill') this.ledger.chargeDecode(req.id, w, blocks, false);
    } else this.ledger.chargeDecode(req.id, w, blocks, true);
  }
  onEvent(_now: number, ev: MockRouterEvent) {
    switch (ev.type) {
      case 'first_token':
        this.ledger.releasePrefill(ev.request);
        break;
      case 'prefill_done':
        this.ledger.releasePrefill(ev.request);
        this.ledger.releasePrefillWorkerRequest(ev.request);
        break;
      case 'finished':
      case 'failed':
        this.ledger.releaseAll(ev.request);
        break;
      case 'worker_status':
        if (!ev.alive) this.ledger.clearWorker(ev.worker);
        break;
    }
  }
  route(stage: Stage, req: MockRouteRequest, ctx: MockRouteContext): MockDecision {
    const el = eligible(stage, ctx, req, this.p);
    if (!el.workers.length) {
      const note = `no live ${stage === 'decode' ? 'decode-capable' : stage} worker`;
      return { worker: null, explain: { policy: this.kind, candidates: [], note }, reason: note };
    }
    const d = this.choose(stage, req, ctx, el);
    if (d.worker !== null) this.account(stage, req, d.worker, d.explain?.candidates.find((c) => c.worker === d.worker)?.overlap_blocks ?? 0);
    return d;
  }
  protected abstract choose(stage: Stage, req: MockRouteRequest, ctx: MockRouteContext, el: Eligible): MockDecision;

  protected decision(worker: WorkerId, candidates: CandidateScore[], note: string): MockDecision {
    return { worker, explain: { policy: this.kind, candidates, note } };
  }
  /** Fewest in flight (router's own count), ties at random. */
  protected leastLoaded(ws: WorkerId[]): { worker: WorkerId; ties: number; candidates: CandidateScore[] } {
    const candidates = ws.map((id) => {
      const v = this.ledger.requests[id];
      return { worker: id, overlap_blocks: 0, cost: v, terms: [{ name: 'active_requests', value: v }], probability: null };
    });
    const min = Math.min(...candidates.map((c) => c.cost));
    const tied = candidates.filter((c) => c.cost === min);
    return { worker: tied[tied.length > 1 ? this.rng.int(tied.length) : 0].worker, ties: tied.length, candidates };
  }
}

class RoundRobin extends BaseRouter {
  readonly kind = 'round-robin';
  private next: Record<Stage, number> = { encode: 0, prefill: 0, decode: 0 };
  protected choose(stage: Stage, _req: MockRouteRequest, _ctx: MockRouteContext, el: Eligible): MockDecision {
    const c = el.workers;
    const start = this.next[stage] % c.length;
    this.next[stage] = start + 1;
    const candidates: CandidateScore[] = c.map((id, i) => {
      const due = (i - start + c.length) % c.length;
      return { worker: id, overlap_blocks: 0, cost: due, terms: [{ name: 'turns_until_due', value: due }], probability: null };
    });
    return this.decision(c[start], candidates, `${el.scope} · next in rotation`);
  }
}

class RandomRouter extends BaseRouter {
  readonly kind = 'random';
  protected choose(_stage: Stage, _req: MockRouteRequest, _ctx: MockRouteContext, el: Eligible): MockDecision {
    const c = el.workers;
    const p = 1 / c.length;
    const candidates = c.map((id) => ({ worker: id, overlap_blocks: 0, cost: 0, terms: [], probability: p }));
    return this.decision(c[this.rng.int(c.length)], candidates, `${el.scope} · uniform random draw`);
  }
}

class LeastLoaded extends BaseRouter {
  readonly kind = 'least-loaded';
  protected choose(_stage: Stage, _req: MockRouteRequest, _ctx: MockRouteContext, el: Eligible): MockDecision {
    const ll = this.leastLoaded(el.workers);
    return this.decision(ll.worker, ll.candidates, `${el.scope} · ${tieRule('fewest requests in flight', ll.ties)}`);
  }
}

class P2C extends BaseRouter {
  readonly kind = 'p2c';
  protected choose(_stage: Stage, _req: MockRouteRequest, _ctx: MockRouteContext, el: Eligible): MockDecision {
    const c = el.workers;
    const load = (id: WorkerId) => this.ledger.requests[id];
    const n = c.length;
    // Exact probability of each worker winning: a uniformly sampled pair, fewer in flight wins, ties 50/50.
    const pairs = n > 1 ? (n * (n - 1)) / 2 : 1;
    const candidates: CandidateScore[] = c.map((id) => {
      let wins = n === 1 ? 1 : 0;
      for (const o of c) if (o !== id) wins += load(id) < load(o) ? 1 : load(id) === load(o) ? 0.5 : 0;
      return { worker: id, overlap_blocks: 0, cost: load(id), terms: [{ name: 'active_requests', value: load(id) }], probability: wins / pairs };
    });
    if (n === 1) return this.decision(c[0], candidates, `${el.scope} · only one eligible worker`);
    const a = c[this.rng.int(n)];
    let b = c[this.rng.int(n)];
    while (b === a) b = c[this.rng.int(n)];
    const w = load(a) < load(b) ? a : load(b) < load(a) ? b : this.rng.next() < 0.5 ? a : b;
    return this.decision(w, candidates, `${el.scope} · sampled w${a} (${load(a)} in flight) and w${b} (${load(b)} in flight); fewer wins`);
  }
}

class SessionAffinity extends BaseRouter {
  readonly kind = 'session-affinity';
  private home = new Map<string, { w: WorkerId; seen: number }>();
  protected choose(stage: Stage, req: MockRouteRequest, ctx: MockRouteContext, el: Eligible): MockDecision {
    const key = `${req.session}:${stage}`;
    const h = this.home.get(key);
    const ttl = (this.p.session_ttl_secs ?? 600) * 1e6;
    if (h && el.workers.includes(h.w) && ctx.now - h.seen <= ttl) {
      h.seen = ctx.now;
      const candidates = el.workers.map((id) => {
        const v = id === h.w ? 0 : 1;
        return { worker: id, overlap_blocks: 0, cost: v, terms: [{ name: 'not_session_worker', value: v }], probability: null };
      });
      return this.decision(h.w, candidates, `${el.scope} · session s${req.session} sticks to w${h.w}`);
    }
    const ll = this.leastLoaded(el.workers);
    this.home.set(key, { w: ll.worker, seen: ctx.now });
    return this.decision(ll.worker, ll.candidates, `${el.scope} · first ${stage} for session s${req.session} -> least loaded w${ll.worker} becomes its worker`);
  }
}

class Template extends BaseRouter {
  readonly kind = 'template';
  protected choose(_stage: Stage, _req: MockRouteRequest, _ctx: MockRouteContext, el: Eligible): MockDecision {
    const candidates = el.workers.map((id, i) => ({ worker: id, overlap_blocks: 0, cost: i, terms: [{ name: 'eligible_rank', value: i }], probability: null }));
    return this.decision(el.workers[0], candidates, `${el.scope} · first eligible worker`);
  }
}

const KV_PREFILL_FORMULA = 'prefill_load_scale*max(0, active_prefill_blocks + incoming_prompt_blocks - overlap_score_credit*overlap_blocks)';

/**
 * kv: Dynamo's block-count cost. kv-plus: the same structure in estimated
 * seconds on each card (card_speed_normalisation) plus, at the decode stage,
 * the time to copy the KV (network_aware_decode). Term names, signs and note
 * wording follow the real routers: every term adds up to the cost, credits
 * are negative.
 */
class KvRouter extends BaseRouter {
  readonly kind: string;
  private readonly plus: boolean;
  /** Predicted cache per worker when use_kv_events = 0: hash -> expiry (us). */
  private predicted: Map<string, number>[];

  constructor(cluster: ClusterInfo, cfg: RouterConfig, plus: boolean) {
    super(cluster, cfg, plus ? 'kv-plus' : 'kv');
    this.kind = plus ? 'kv-plus' : 'kv';
    this.plus = plus;
    this.predicted = cluster.workers.map(() => new Map());
  }

  private overlaps(req: MockRouteRequest, c: WorkerId[], ctx: MockRouteContext): number[] {
    if (this.p.use_kv_events >= 0.5) return ctx.overlap(req.blockHashes, c);
    return c.map((w) => {
      const m = this.predicted[w];
      let n = 0;
      for (const h of req.blockHashes) {
        const exp = m.get(h);
        if (exp === undefined || exp < ctx.now) break;
        n++;
      }
      return n;
    });
  }

  private seconds() {
    return this.plus && this.p.card_speed_normalisation >= 0.5;
  }

  /** Seconds per prompt token on this card (0 when not in seconds mode). */
  private secPerPromptTok(w: WorkerId) {
    return this.cluster.model.compute_scale / Math.max(1e-9, this.cluster.workers[w].gpu.prefill_tps);
  }

  /** Estimated time to generate the answer on this card in the batch it would join. */
  private decodeSeconds(w: WorkerId, ctx: MockRouteContext) {
    const g = this.cluster.workers[w].gpu;
    const batch = ctx.loads[w].running + 1;
    const perTok = (this.cluster.model.compute_scale / Math.max(1e-9, g.decode_tps)) * (1 + g.decode_batch_slope * (batch - 1));
    return (this.p.assumed_output_tokens ?? 256) * perTok;
  }

  private kvTransferSeconds(req: MockRouteRequest, w: WorkerId) {
    if (req.prefillWorker === null) return 0;
    const from = this.cluster.workers[req.prefillWorker].node;
    const to = this.cluster.workers[w].node;
    const bytes = req.promptTokens * this.cluster.model.kv_bytes_per_token;
    if (from === to) return 20e-6 + (bytes * 8) / 64e9;
    const n = this.cluster.paths.n;
    const bw = this.cluster.paths.bandwidth_gbps[from * n + to] || 1;
    const lat = this.cluster.paths.latency_us[from * n + to];
    return lat / 1e6 + (bytes * 8) / (bw * 1e9);
  }

  protected choose(stage: Stage, req: MockRouteRequest, ctx: MockRouteContext, el: Eligible): MockDecision {
    const c = el.workers;
    const sec = this.seconds();
    const credit = this.p.overlap_score_credit;
    const scale = this.p.prefill_load_scale;
    const reqW = this.p.decode_active_request_weight;
    const bs = this.cluster.kv_block_size;
    let candidates: CandidateScore[];
    let formula: string;

    if (stage === 'encode') {
      candidates = c.map((w) => {
        const enc = Math.max(1e-9, this.cluster.workers[w].gpu.encode_ips / this.cluster.model.compute_scale);
        const k = sec ? 1 / enc : 1;
        const terms = [
          { name: sec ? 'active_encode_s' : 'active_encode_images', value: ctx.loads[w].pendingImages * k },
          { name: sec ? 'incoming_images_s' : 'incoming_images', value: req.imageIds.length * k },
          { name: sec ? 'cached_images_s' : 'cached_images', value: -ctx.encCached(w, req.imageIds) * k },
        ];
        return { worker: w, overlap_blocks: 0, cost: terms.reduce((a, t) => a + t.value, 0), terms, probability: null };
      });
      formula = `cost = images still to encode there + this request's images - those it recently encoded${sec ? ", in seconds at each card's encode_ips" : ''}`;
    } else {
      const overlaps = stage === 'decode' ? c.map(() => 0) : this.overlaps(req, c, ctx);
      const local = stage === 'prefill' && !el.scope.startsWith('disaggregated');
      candidates = c.map((w, i) => {
        const role = this.cluster.workers[w].role;
        const terms: { name: string; value: number }[] = [];
        if (stage === 'prefill') {
          const k = sec ? scale * this.secPerPromptTok(w) : scale / bs;
          const active = this.ledger.prefillBlocks[w] * bs * k;
          const incoming = req.promptTokens * k;
          const cred = -credit * overlaps[i] * bs * k;
          const clamp = Math.max(0, -(active + incoming + cred));
          const sfx = sec ? '_s' : '';
          terms.push(
            { name: sec ? 'active_prefill_s' : 'active_prefill_blocks', value: active },
            { name: sec ? 'incoming_prompt_s' : 'incoming_prompt_blocks', value: incoming },
            { name: `overlap_credit${sfx}`, value: cred },
            { name: `prefill_clamp${sfx}`, value: clamp },
          );
        }
        if (role !== 'prefill') {
          if (sec) terms.push({ name: 'decode_s', value: this.decodeSeconds(w, ctx) });
          else
            terms.push(
              { name: 'active_decode_blocks', value: this.ledger.decodeBlocks[w] },
              { name: 'incoming_active_blocks', value: this.blocksCeil(req) },
              { name: 'active_request_blocks', value: reqW * this.ledger.requests[w] },
            );
        }
        if (stage === 'decode' && sec && this.p.network_aware_decode >= 0.5) terms.push({ name: 'kv_transfer_s', value: this.kvTransferSeconds(req, w) });
        return { worker: w, overlap_blocks: overlaps[i], cost: terms.reduce((a, t) => a + t.value, 0), terms, probability: null };
      });
      if (sec) {
        formula =
          stage === 'decode'
            ? "cost in estimated seconds on each card: prefill blocks at its prefill_tps + the answer's decode time at its decode_tps in the batch it would join + time to copy the missing KV from the prefill worker"
            : local
              ? "cost in estimated seconds on each card: prefill blocks at its prefill_tps + the answer's decode time at its decode_tps in the batch it would join"
              : 'cost in estimated seconds on each card: prefill blocks at its prefill_tps';
      } else {
        formula =
          stage === 'decode'
            ? 'cost = active_decode_blocks + incoming_active_blocks + active_request_blocks (decode stage: no prefill term, no overlap credit)'
            : local
              ? `cost = ${KV_PREFILL_FORMULA} + active_decode_blocks + incoming_active_blocks + decode_active_request_weight*active_requests`
              : `cost = prefill term only (prefill-only workers): ${KV_PREFILL_FORMULA}`;
      }
    }

    const pick = pickByCost(
      candidates.map((k) => k.cost),
      this.p.router_temperature,
      this.rng,
    );
    if (pick.probs) candidates.forEach((k, i) => (k.probability = pick.probs![i]));
    const winner = candidates[pick.index];
    if (stage !== 'encode' && this.p.use_kv_events < 0.5) {
      const m = this.predicted[winner.worker];
      const exp = ctx.now + this.p.ttl_secs * 1e6;
      for (const h of req.blockHashes) m.set(h, exp);
    }
    return this.decision(winner.worker, candidates, `${stage} · ${el.scope} · ${formula} · ${pick.rule}`);
  }

  onEvent(now: number, ev: MockRouterEvent) {
    super.onEvent(now, ev);
    if (ev.type === 'worker_status' && !ev.alive) this.predicted[ev.worker].clear();
  }
}

export function buildMockRouter(cluster: ClusterInfo, cfg: RouterConfig): MockRouter {
  switch (cfg.kind) {
    case 'round-robin':
      return new RoundRobin(cluster, cfg, cfg.kind);
    case 'random':
      return new RandomRouter(cluster, cfg, cfg.kind);
    case 'least-loaded':
      return new LeastLoaded(cluster, cfg, cfg.kind);
    case 'p2c':
      return new P2C(cluster, cfg, cfg.kind);
    case 'session-affinity':
      return new SessionAffinity(cluster, cfg, cfg.kind);
    case 'template':
      return new Template(cluster, cfg, cfg.kind);
    case 'kv':
      return new KvRouter(cluster, cfg, false);
    case 'kv-plus':
      return new KvRouter(cluster, cfg, true);
    default:
      throw new Error(`unknown router kind \`${cfg.kind}\``);
  }
}
