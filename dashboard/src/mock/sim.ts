// A small discrete-event fake of lab-sim for the demo mode. It follows the
// request lifecycle of docs/ARCHITECTURE.md §3–4 in simplified form:
// sessions → turns → (encode) → prefill → (KV transfer) → decode, with
// per-worker continuous batching, chunked prefill, KV pools with prefix reuse
// and LRU eviction, a contended network and the LinearPerfModel timings.
// Simplifications: KV events and load reports reach the router instantly,
// paths are fixed at start, only turn 1 of a VLM session carries images.

import { DEFAULT_ENGINE, DEFAULT_SLA } from '../api/defaults';
import type {
  ClusterInfo,
  EngineConfig,
  LinkState,
  LogEvent,
  MetricsPoint,
  RequestBrief,
  RequestPhase,
  RequestRecord,
  RequestStatus,
  RouterConfig,
  RunSummary,
  Scenario,
  SlaConfig,
  Snapshot,
  Stage,
  Timeline,
  Totals,
  TrafficClass,
  TransferKind,
  WorkerInfo,
  WorkerState,
  WorkerSummary,
} from '../api/types';
import { buildCluster } from './cluster';
import { Hist } from './hist';
import { buildMockRouter, type MockDecision, type MockRouteContext, type MockRouteRequest, type MockRouter } from './routers';
import { Rng, Zipf, arrivalRate, hex16, sampleDist } from './rng';

// ------------------------------------------------------------- event heap

interface Ev {
  t: number;
  seq: number;
  fn: () => void;
}

class Heap {
  private a: Ev[] = [];
  get size() {
    return this.a.length;
  }
  peek(): Ev | undefined {
    return this.a[0];
  }
  push(e: Ev) {
    const a = this.a;
    a.push(e);
    let i = a.length - 1;
    while (i > 0) {
      const p = (i - 1) >> 1;
      if (less(a[i], a[p])) {
        [a[i], a[p]] = [a[p], a[i]];
        i = p;
      } else break;
    }
  }
  pop(): Ev | undefined {
    const a = this.a;
    if (!a.length) return undefined;
    const top = a[0];
    const last = a.pop()!;
    if (a.length) {
      a[0] = last;
      let i = 0;
      for (;;) {
        const l = 2 * i + 1;
        const r = l + 1;
        let m = i;
        if (l < a.length && less(a[l], a[m])) m = l;
        if (r < a.length && less(a[r], a[m])) m = r;
        if (m === i) break;
        [a[i], a[m]] = [a[m], a[i]];
        i = m;
      }
    }
    return top;
  }
}
function less(x: Ev, y: Ev) {
  return x.t < y.t || (x.t === y.t && x.seq < y.seq);
}

// ---------------------------------------------------------------- KV pool

class KvPool {
  /** hash -> refcount; Map order doubles as LRU order (oldest first). */
  private map = new Map<string, number>();
  private cachedN = 0;
  anon = 0;
  readonly capacity: number;
  constructor(capacity: number) {
    this.capacity = capacity;
  }
  get active() {
    return this.map.size - this.cachedN + this.anon;
  }
  get cached() {
    return this.cachedN;
  }
  get free() {
    return this.capacity - this.map.size - this.anon;
  }
  lookup(hashes: readonly string[]): number {
    let n = 0;
    for (const h of hashes) {
      if (!this.map.has(h)) break;
      n++;
    }
    return n;
  }
  /**
   * Can `need` new blocks be allocated after pinning the first `hit` blocks of
   * `hashes`? Those blocks stop being evictable once pinned, so they must not
   * be counted as reclaimable space.
   */
  canFit(need: number, hashes: readonly string[] = [], hit = 0) {
    let pinnedFromCache = 0;
    for (let i = 0; i < hit; i++) if (this.map.get(hashes[i]) === 0) pinnedFromCache++;
    return this.free + this.cachedN - pinnedFromCache >= need;
  }
  pin(hashes: readonly string[], n: number): string[] {
    const out: string[] = [];
    for (let i = 0; i < n; i++) {
      const h = hashes[i];
      const ref = this.map.get(h) ?? 0;
      if (ref === 0) this.cachedN--;
      this.map.delete(h);
      this.map.set(h, ref + 1);
      out.push(h);
    }
    return out;
  }
  /** Allocate `n` anonymous blocks, evicting least-recently-used cached (unreferenced) blocks as needed. */
  alloc(n: number, onEvict: (h: string) => void) {
    let short = n - this.free;
    if (short > 0) {
      // Deleting the current entry while iterating a Map is safe in JS.
      for (const [h, ref] of this.map) {
        if (short <= 0) break;
        if (ref !== 0) continue;
        this.map.delete(h);
        this.cachedN--;
        onEvict(h);
        short--;
      }
    }
    this.anon += n;
  }
  /** Turn freshly computed anonymous blocks into named, shareable ones. */
  commit(hashes: readonly string[], into: string[], onStore: (h: string) => void) {
    for (const h of hashes) {
      if (this.anon <= 0) break;
      this.anon--;
      const ref = this.map.get(h);
      if (ref === undefined) {
        this.map.set(h, 1);
        onStore(h);
      } else {
        if (ref === 0) this.cachedN--;
        this.map.delete(h);
        this.map.set(h, ref + 1);
      }
      into.push(h);
    }
  }
  /** Unpin tail-first so prefixes stay more recently used than suffixes. */
  release(pinned: readonly string[], anon: number) {
    for (let i = pinned.length - 1; i >= 0; i--) {
      const h = pinned[i];
      const ref = this.map.get(h);
      if (ref === undefined) continue;
      if (ref <= 1) {
        this.map.delete(h);
        this.map.set(h, 0);
        this.cachedN++;
      } else this.map.set(h, ref - 1);
    }
    this.anon = Math.max(0, this.anon - anon);
  }
  clear() {
    this.map.clear();
    this.cachedN = 0;
    this.anon = 0;
  }
}

// ------------------------------------------------------------ entities

interface Seg {
  id: string;
  len: number;
}

interface Session {
  id: number;
  cls: TrafficClass;
  clsIdx: number;
  turn: number;
  turns: number;
  segs: Seg[];
  tokens: number;
  hashes: string[];
  images: number[];
  alive: boolean;
}

interface Hold {
  pinned: string[];
  anon: number;
  hit: number;
}

interface Req {
  id: number;
  sess: Session;
  turn: number;
  P: number;
  O: number;
  segs: Seg[];
  hashes: string[];
  images: number[];
  phase: RequestPhase;
  since: number;
  ew: number | null;
  pw: number | null;
  dw: number | null;
  cached: number | null;
  prefilled: number;
  generated: number;
  firstGw: number | null;
  tl: Timeline;
  kvBytes: number;
  itlSum: number;
  itlN: number;
  itlMax: number;
  lastTok: number | null;
  done: boolean;
  holds: Map<number, Hold>;
  inlineEncUs: number;
  fromEncoder: boolean;
}

type SeqState = 'prefilling' | 'awaiting_kv' | 'decoding';
interface Seq {
  r: Req;
  st: SeqState;
  left: number;
}

interface QItem {
  r: Req;
  stage: Stage;
}

interface W {
  info: WorkerInfo;
  alive: boolean;
  canDecode: boolean;
  queue: QItem[];
  batch: Seq[];
  pool: KvPool | null;
  stepping: boolean;
  stepStart: number;
  epoch: number;
  plan: { pre: [Seq, number][]; dec: Seq[] };
  lastStepUs: number;
  lastPre: number;
  lastDec: number;
  busy: number;
  busyTotal: number;
  util: number;
  outInt: number;
  preInt: number;
  outTps: number;
  preTps: number;
  completed: number;
  outTot: number;
  preTot: number;
  cachedTot: number;
  encJob: Req | null;
  encCache: Map<number, true>;
  latToGw: number;
}

interface LinkRt {
  bw: number;
  lat: number;
  active: number;
  bytesInt: number;
  bytesTotal: number;
  util: number;
}

const MAX_EVENTS = 5000;
const MAX_RECORDS = 1000;

export interface MockSimOptions {
  router?: RouterConfig | null;
  seed?: number | null;
  durationS?: number | null;
  /** Headless runs (compare) skip the event log. */
  eventLog?: boolean;
}

export class MockSim {
  readonly scenario: Scenario;
  readonly cluster: ClusterInfo;
  readonly engine: EngineConfig;
  readonly sla: SlaConfig;
  now = 0;
  arrivalScale = 1;
  router: MockRouter;
  routerCfg: RouterConfig;

  private heap = new Heap();
  private seq = 0;
  private rng: Rng;
  private workers: W[];
  private links: LinkRt[];
  private reqs = new Map<number, Req>();
  private nextReq = 1;
  private nextSess = 1;
  private sessionsStarted = 0;
  private arrGen = 0;
  private durationUs: number | null;
  private index = new Map<string, Set<number>>();
  private spLens: number[][];
  private docLens: number[][];
  private spZipf: Zipf[];
  private docZipf: Zipf[];
  private imgZipf: Zipf[];
  private classWeights: number[];
  private hasEncode: boolean;
  private eventLog: boolean;

  // event log / outputs
  private events: LogEvent[] = [];
  private droppedEvents = 0;
  readonly metrics: MetricsPoint[] = [];
  private records: RequestRecord[] = [];
  private totals: Totals = {
    sessions_started: 0,
    arrived: 0,
    completed: 0,
    failed: 0,
    rejected: 0,
    in_flight: 0,
    prompt_tokens: 0,
    cached_tokens: 0,
    output_tokens: 0,
    kv_transfer_bytes: 0,
    sla_ok: 0,
  };

  // interval accumulators
  private lastSample = 0;
  private iArr = 0;
  private iDone = 0;
  private iFail = 0;
  private iOut = 0;
  private iPre = 0;
  private iPrompt = 0;
  private iCached = 0;
  private iKv = 0;
  private iSlaOk = 0;
  private iTtft = new Hist();
  private iItl = new Hist();
  private iE2e = new Hist();
  private rTtft = new Hist();
  private rItl = new Hist();
  private rE2e = new Hist();

  constructor(scenario: Scenario, opts: MockSimOptions = {}) {
    this.scenario = scenario;
    this.cluster = buildCluster(scenario);
    this.engine = { ...DEFAULT_ENGINE, ...(scenario.engine ?? {}) };
    this.sla = { ...DEFAULT_SLA, ...(scenario.sla ?? {}) };
    const seed = opts.seed ?? scenario.seed ?? 0;
    this.rng = new Rng(seed);
    this.eventLog = opts.eventLog ?? true;
    this.routerCfg = opts.router ?? scenario.router;
    this.router = buildMockRouter(this.cluster, this.routerCfg);
    const dur = opts.durationS ?? scenario.duration_s ?? null;
    this.durationUs = dur == null ? null : dur * 1e6;
    this.hasEncode = this.cluster.workers.some((w) => w.role === 'encode');

    const n = this.cluster.paths.n;
    this.workers = this.cluster.workers.map((info) => ({
      info,
      alive: true,
      canDecode: info.role === 'aggregated' || info.role === 'decode',
      queue: [],
      batch: [],
      pool: info.role === 'encode' ? null : new KvPool(info.kv_capacity_blocks),
      stepping: false,
      stepStart: 0,
      epoch: 0,
      plan: { pre: [], dec: [] },
      lastStepUs: 0,
      lastPre: 0,
      lastDec: 0,
      busy: 0,
      busyTotal: 0,
      util: 0,
      outInt: 0,
      preInt: 0,
      outTps: 0,
      preTps: 0,
      completed: 0,
      outTot: 0,
      preTot: 0,
      cachedTot: 0,
      encJob: null,
      encCache: new Map(),
      latToGw: this.cluster.paths.latency_us[info.node * n + this.cluster.gateway],
    }));
    this.links = this.cluster.links.map((l) => ({ bw: l.bandwidth_gbps, lat: l.latency_us, active: 0, bytesInt: 0, bytesTotal: 0, util: 0 }));

    // Pool items are fixed per seed: the same item always has the same length.
    const itemRng = new Rng(seed ^ 0x5bd1e995);
    const cls = scenario.workload.classes;
    this.spLens = cls.map((c) =>
      Array.from({ length: c.system_prompts.count }, () => Math.max(1, Math.round(c.system_prompts.tokens ? sampleDist(itemRng, c.system_prompts.tokens) : 500))),
    );
    this.docLens = cls.map((c) =>
      c.docs ? Array.from({ length: c.docs.pool.count }, () => Math.max(1, Math.round(c.docs!.pool.tokens ? sampleDist(itemRng, c.docs!.pool.tokens) : 800))) : [],
    );
    this.spZipf = cls.map((c) => new Zipf(c.system_prompts.count, c.system_prompts.zipf_s ?? 0));
    this.docZipf = cls.map((c) => new Zipf(c.docs?.pool.count ?? 1, c.docs?.pool.zipf_s ?? 0));
    this.imgZipf = cls.map((c) => new Zipf(c.images?.pool.count ?? 1, c.images?.pool.zipf_s ?? 0));
    this.classWeights = cls.map((c) => c.weight ?? 1);

    this.scheduleNextSession();
    this.at(this.engine.sample_interval_us, () => this.sample());
  }

  // ------------------------------------------------------------- driving

  private at(t: number, fn: () => void) {
    this.heap.push({ t: Math.max(t, this.now), seq: this.seq++, fn });
  }

  runUntil(t: number) {
    for (;;) {
      const e = this.heap.peek();
      if (!e || e.t > t) break;
      this.heap.pop();
      this.now = e.t;
      e.fn();
    }
    if (t > this.now) this.now = t;
  }

  private accepting() {
    if (this.durationUs !== null && this.now >= this.durationUs) return false;
    const max = this.scenario.workload.max_sessions;
    return max == null || this.sessionsStarted < max;
  }

  get finished() {
    return !this.accepting() && this.reqs.size === 0;
  }

  // ------------------------------------------------------------ workload

  private scheduleNextSession() {
    const gen = ++this.arrGen;
    const rate = arrivalRate(this.scenario.workload.arrival, this.now / 1e6) * this.arrivalScale;
    if (!(rate > 0)) {
      this.at(this.now + 1e6, () => gen === this.arrGen && this.scheduleNextSession());
      return;
    }
    const dt = this.scenario.workload.arrival.kind === 'constant' ? 1 / rate : this.rng.exp(1 / rate);
    this.at(this.now + dt * 1e6, () => {
      if (gen !== this.arrGen || !this.accepting()) return;
      this.newSession();
      this.scheduleNextSession();
    });
  }

  setArrivalScale(scale: number) {
    this.arrivalScale = Math.max(0, scale);
    this.scheduleNextSession();
  }

  private newSession() {
    const total = this.classWeights.reduce((a, b) => a + b, 0);
    let u = this.rng.next() * total;
    let ci = 0;
    for (; ci < this.classWeights.length - 1; ci++) {
      u -= this.classWeights[ci];
      if (u <= 0) break;
    }
    const cls = this.scenario.workload.classes[ci];
    const sp = this.spZipf[ci].sample(this.rng);
    const s: Session = {
      id: this.nextSess++,
      cls,
      clsIdx: ci,
      turn: 0,
      turns: Math.max(1, Math.round(sampleDist(this.rng, cls.turns))),
      segs: [{ id: `sp:${ci}:${sp}`, len: this.spLens[ci][sp] }],
      tokens: this.spLens[ci][sp],
      hashes: [],
      images: [],
      alive: true,
    };
    const vision = this.cluster.model.vision;
    if (cls.images && vision) {
      const k = Math.max(0, Math.round(sampleDist(this.rng, cls.images.per_session)));
      for (let i = 0; i < k; i++) {
        const img = this.imgZipf[ci].sample(this.rng);
        s.images.push(img);
        s.segs.push({ id: `img:${img}`, len: vision.tokens_per_image });
        s.tokens += vision.tokens_per_image;
      }
    }
    this.sessionsStarted++;
    this.totals.sessions_started++;
    this.nextTurn(s);
  }

  private nextTurn(s: Session) {
    if (!s.alive || s.turn >= s.turns || !this.accepting()) return;
    const ci = s.clsIdx;
    const cls = s.cls;
    s.turn++;
    const segs = s.segs.slice();
    let tokens = s.tokens;
    if (cls.docs) {
      const k = Math.max(0, Math.round(sampleDist(this.rng, cls.docs.per_turn)));
      for (let i = 0; i < k; i++) {
        const d = this.docZipf[ci].sample(this.rng);
        segs.push({ id: `doc:${ci}:${d}`, len: this.docLens[ci][d] });
        tokens += this.docLens[ci][d];
      }
    }
    const user = Math.max(1, Math.round(sampleDist(this.rng, cls.user_tokens)));
    segs.push({ id: `u:${s.id}:${s.turn}`, len: user });
    tokens += user;
    const O = Math.max(1, Math.round(sampleDist(this.rng, cls.output_tokens)));
    if (tokens + O > this.cluster.model.max_context_tokens) {
      s.alive = false;
      return;
    }
    const hashes = this.extendHashes(segs, tokens, s.hashes);
    const r: Req = {
      id: this.nextReq++,
      sess: s,
      turn: s.turn,
      P: tokens,
      O,
      segs,
      hashes,
      images: s.turn === 1 ? s.images.slice() : [],
      phase: 'prefill_queued',
      since: this.now,
      ew: null,
      pw: null,
      dw: null,
      cached: null,
      prefilled: 0,
      generated: 0,
      firstGw: null,
      tl: {
        arrival_us: this.now,
        encode_start_us: null,
        encode_end_us: null,
        prefill_enqueue_us: null,
        prefill_start_us: null,
        prefill_end_us: null,
        decode_enqueue_us: null,
        transfer_start_us: null,
        transfer_end_us: null,
        first_token_us: null,
        finish_us: null,
      },
      kvBytes: 0,
      itlSum: 0,
      itlN: 0,
      itlMax: 0,
      lastTok: null,
      done: false,
      holds: new Map(),
      inlineEncUs: 0,
      fromEncoder: false,
    };
    s.segs = segs;
    s.tokens = tokens;
    this.reqs.set(r.id, r);
    this.totals.arrived++;
    this.iArr++;
    if (r.images.length && this.hasEncode) this.routeEncode(r);
    else this.routePrefill(r);
  }

  /** Sequence hashes of every full block, reusing `prev` (a prefix of the same token stream). */
  private extendHashes(segs: readonly Seg[], tokens: number, prev: readonly string[]): string[] {
    const bs = this.cluster.kv_block_size;
    const nBlocks = Math.floor(tokens / bs);
    const out = prev.slice(0, Math.min(prev.length, nBlocks));
    if (out.length === nBlocks) return out;
    const starts: number[] = [];
    let acc = 0;
    for (const sg of segs) {
      starts.push(acc);
      acc += sg.len;
    }
    let si = 0;
    for (let b = out.length; b < nBlocks; b++) {
      const lo = b * bs;
      const hi = lo + bs;
      while (si < segs.length - 1 && starts[si + 1] <= lo) si++;
      let key = '';
      for (let j = si; j < segs.length && starts[j] < hi; j++) {
        const a = Math.max(lo, starts[j]) - starts[j];
        const z = Math.min(hi, starts[j] + segs[j].len) - starts[j];
        key += `${segs[j].id}@${a}-${z};`;
      }
      out.push(hex16((out.length ? out[out.length - 1] : '') + '|' + key));
    }
    return out;
  }

  // ------------------------------------------------------------ routing

  private routeReq(r: Req): MockRouteRequest {
    return {
      id: r.id,
      session: r.sess.id,
      promptTokens: r.P,
      blockHashes: r.hashes,
      imageIds: r.images,
      encodeWorker: r.ew,
      prefillWorker: r.pw,
    };
  }

  private ctx(): MockRouteContext {
    return {
      now: this.now,
      cluster: this.cluster,
      loads: this.workers.map((w) => ({
        alive: w.alive,
        queued: w.queue.length,
        running: w.info.role === 'encode' ? (w.encJob ? 1 : 0) : w.batch.length,
        pendingPrefillTokens: 0,
        pendingImages: w.info.role === 'encode' ? w.queue.reduce((n, q) => n + q.r.images.length, 0) + (w.encJob?.images.length ?? 0) : 0,
      })),
      encCached: (wid, images) => images.filter((i) => this.workers[wid].encCache.has(i)).length,
      overlap: (hashes, ws) =>
        ws.map((w) => {
          let n = 0;
          for (const h of hashes) {
            if (!this.index.get(h)?.has(w)) break;
            n++;
          }
          return n;
        }),
    };
  }

  private decide(stage: Stage, r: Req): MockDecision {
    const d = this.router.route(stage, this.routeReq(r), this.ctx());
    this.log({ type: 'routed', at_us: this.now, request: r.id, stage, worker: d.worker, explain: d.explain });
    return d;
  }

  private validFor(w: W, stage: Stage) {
    if (!w.alive) return false;
    const role = w.info.role;
    if (stage === 'encode') return role === 'encode';
    if (stage === 'prefill') return role !== 'encode';
    return role === 'decode' || role === 'aggregated';
  }

  private routeEncode(r: Req) {
    const d = this.decide('encode', r);
    if (d.worker === null) return this.finish(r, 'rejected', d.reason ?? 'rejected by router');
    const w = this.workers[d.worker];
    if (!this.validFor(w, 'encode')) return this.finish(r, 'failed', `invalid routing decision: ${w.info.name} cannot encode`);
    r.ew = w.info.id;
    this.setPhase(r, 'encode_queued');
    const bytes = r.images.length * (this.cluster.model.vision?.image_bytes ?? 0);
    this.transfer('image', r, this.cluster.gateway, w.info.node, bytes, () => {
      if (r.done) return;
      if (!w.alive) return this.finish(r, 'failed', `encode worker ${w.info.name} is dead`);
      w.queue.push({ r, stage: 'encode' });
      this.kickEncoder(w);
    });
  }

  private kickEncoder(w: W) {
    if (w.encJob || !w.alive) return;
    let item = w.queue.shift();
    while (item && item.r.done) item = w.queue.shift();
    if (!item) return;
    const r = item.r;
    w.encJob = r;
    r.tl.encode_start_us = this.now;
    this.setPhase(r, 'encoding');
    const uncached = r.images.filter((i) => !w.encCache.has(i)).length;
    const dur = this.engine.step_overhead_us + (uncached * 1e6) / Math.max(1e-9, w.info.gpu.encode_ips);
    w.stepping = true;
    w.stepStart = this.now;
    const ep = ++w.epoch;
    this.at(this.now + dur, () => {
      if (w.epoch !== ep) return;
      this.addBusy(w);
      w.stepping = false;
      w.encJob = null;
      w.lastStepUs = dur;
      w.completed++;
      for (const i of r.images) {
        w.encCache.delete(i);
        w.encCache.set(i, true);
      }
      while (w.encCache.size > this.engine.embedding_cache_images) w.encCache.delete(w.encCache.keys().next().value!);
      if (!r.done) {
        r.tl.encode_end_us = this.now;
        r.fromEncoder = true;
        this.routePrefill(r);
      }
      this.kickEncoder(w);
    });
  }

  private routePrefill(r: Req) {
    const d = this.decide('prefill', r);
    if (d.worker === null) return this.finish(r, 'rejected', d.reason ?? 'rejected by router');
    const w = this.workers[d.worker];
    if (!this.validFor(w, 'prefill')) return this.finish(r, 'failed', `invalid routing decision: ${w.info.name} cannot prefill`);
    r.pw = w.info.id;
    if (w.canDecode) r.dw = w.info.id;
    if (r.images.length && !this.hasEncode) {
      r.inlineEncUs = (r.images.length * 1e6) / Math.max(1e-9, w.info.gpu.encode_ips);
    }
    const enqueue = () => {
      if (r.done) return;
      if (!w.alive) return this.finish(r, 'failed', `prefill worker ${w.info.name} is dead`);
      r.tl.prefill_enqueue_us = this.now;
      this.setPhase(r, 'prefill_queued');
      w.queue.push({ r, stage: 'prefill' });
      this.kick(w);
    };
    if (r.fromEncoder && r.ew !== null) {
      const vision = this.cluster.model.vision;
      const bytes = r.images.length * (vision?.tokens_per_image ?? 0) * (vision?.embed_bytes_per_token ?? 0);
      this.setPhase(r, 'embedding_transfer');
      this.transfer('embedding', r, this.workers[r.ew].info.node, w.info.node, bytes, enqueue);
    } else {
      this.setPhase(r, 'prefill_queued');
      this.at(this.now + this.lat(this.cluster.gateway, w.info.node), enqueue);
    }
  }

  private routeDecode(r: Req) {
    const d = this.decide('decode', r);
    if (d.worker === null) return this.finish(r, 'rejected', d.reason ?? 'rejected by router');
    const w = this.workers[d.worker];
    if (!this.validFor(w, 'decode')) return this.finish(r, 'failed', `invalid routing decision: ${w.info.name} cannot decode`);
    r.dw = w.info.id;
    this.setPhase(r, 'decode_queued');
    const from = this.workers[r.pw!].info.node;
    this.at(this.now + this.lat(from, w.info.node), () => {
      if (r.done) return;
      if (!w.alive) return this.finish(r, 'failed', `decode worker ${w.info.name} is dead`);
      r.tl.decode_enqueue_us = this.now;
      w.queue.push({ r, stage: 'decode' });
      this.kick(w);
    });
  }

  // ---------------------------------------------------------- the engine

  private kick(w: W) {
    if (!w.alive || w.stepping) return;
    this.admit(w);
    this.plan(w);
  }

  private admit(w: W) {
    const pool = w.pool!;
    const bs = this.cluster.kv_block_size;
    while (w.queue.length && w.batch.length < w.info.max_batch_size) {
      const { r, stage } = w.queue[0];
      if (r.done) {
        w.queue.shift();
        continue;
      }
      const hit = pool.lookup(r.hashes);
      const total = stage === 'decode' || w.canDecode ? Math.ceil((r.P + r.O) / bs) : Math.ceil(r.P / bs);
      const need = Math.max(0, total - hit);
      if (need > pool.capacity) {
        w.queue.shift();
        this.finish(r, 'failed', `needs ${need} KV blocks, worker has ${pool.capacity}`);
        continue;
      }
      if (!pool.canFit(need, r.hashes, hit)) break; // head-of-line blocking
      w.queue.shift();
      const pinned = pool.pin(r.hashes, hit);
      pool.alloc(need, (h) => this.unindex(w.info.id, h));
      r.holds.set(w.info.id, { pinned, anon: need, hit });
      if (stage === 'prefill') {
        const cached = Math.min(hit * bs, r.P - 1);
        r.cached = cached;
        r.tl.prefill_start_us = this.now;
        this.setPhase(r, 'prefilling');
        this.iPrompt += r.P;
        this.iCached += cached;
        this.totals.prompt_tokens += r.P;
        this.totals.cached_tokens += cached;
        w.cachedTot += cached;
        w.batch.push({ r, st: 'prefilling', left: r.P - cached });
      } else {
        const seq: Seq = { r, st: 'awaiting_kv', left: 0 };
        w.batch.push(seq);
        const missing = Math.max(0, r.P - hit * bs);
        const bytes = missing * this.cluster.model.kv_bytes_per_token;
        r.kvBytes += bytes;
        this.totals.kv_transfer_bytes += bytes;
        this.iKv += bytes;
        r.tl.transfer_start_us = this.now;
        this.setPhase(r, 'kv_transfer');
        const from = this.workers[r.pw!];
        this.transfer('kv', r, from.info.node, w.info.node, bytes, () => this.kvArrived(w, from, seq));
      }
    }
  }

  private kvArrived(w: W, from: W, seq: Seq) {
    const r = seq.r;
    if (r.done) return;
    if (!w.alive || !from.alive) return this.finish(r, 'failed', 'KV transfer endpoint died');
    r.tl.transfer_end_us = this.now;
    const hold = r.holds.get(w.info.id)!;
    const full = Math.floor(r.P / this.cluster.kv_block_size);
    w.pool!.commit(r.hashes.slice(hold.hit, full), hold.pinned, (h) => this.indexAdd(w.info.id, h));
    hold.anon = Math.max(0, hold.anon - Math.max(0, full - hold.hit));
    const ph = r.holds.get(from.info.id);
    if (ph) {
      from.pool!.release(ph.pinned, ph.anon);
      r.holds.delete(from.info.id);
    }
    seq.st = 'decoding';
    this.setPhase(r, 'decoding');
    this.kick(w);
  }

  private plan(w: W) {
    const dec: Seq[] = [];
    const pre: [Seq, number][] = [];
    let budget = this.engine.max_prefill_tokens_per_step;
    let extra = 0;
    let preTok = 0;
    for (const s of w.batch) {
      if (s.st === 'decoding') dec.push(s);
      else if (s.st === 'prefilling' && budget > 0) {
        const n = Math.min(budget, s.left);
        pre.push([s, n]);
        budget -= n;
        preTok += n;
        if (s.r.inlineEncUs) {
          extra += s.r.inlineEncUs;
          s.r.inlineEncUs = 0;
        }
      }
    }
    if (!dec.length && !pre.length) return;
    const sc = this.cluster.model.compute_scale || 1;
    const g = w.info.gpu;
    const decodeUs = dec.length ? ((1e6 * sc) / g.decode_tps) * (1 + g.decode_batch_slope * (dec.length - 1)) : 0;
    const dur = this.engine.step_overhead_us + (preTok * 1e6 * sc) / g.prefill_tps + decodeUs + extra;
    w.plan = { pre, dec };
    w.stepping = true;
    w.stepStart = this.now;
    w.lastPre = preTok;
    w.lastDec = dec.length;
    const ep = ++w.epoch;
    this.at(this.now + dur, () => {
      if (w.epoch === ep) this.stepEnd(w);
    });
  }

  private addBusy(w: W) {
    const d = this.now - Math.max(w.stepStart, this.lastSample);
    if (d > 0) w.busy += d;
    w.busyTotal += this.now - w.stepStart;
  }

  private stepEnd(w: W) {
    this.addBusy(w);
    w.lastStepUs = this.now - w.stepStart;
    w.stepping = false;
    const { pre, dec } = w.plan;
    for (const [s, n] of pre) {
      if (s.r.done) continue;
      s.left -= n;
      s.r.prefilled += n;
      w.preInt += n;
      w.preTot += n;
      this.iPre += n;
      if (s.left <= 0) this.prefillComplete(w, s);
    }
    for (const s of dec) {
      if (s.r.done || s.st !== 'decoding') continue;
      this.emitToken(w, s);
    }
    this.kick(w);
  }

  private prefillComplete(w: W, s: Seq) {
    const r = s.r;
    r.tl.prefill_end_us = this.now;
    const hold = r.holds.get(w.info.id)!;
    const full = Math.floor(r.P / this.cluster.kv_block_size);
    w.pool!.commit(r.hashes.slice(hold.hit, full), hold.pinned, (h) => this.indexAdd(w.info.id, h));
    hold.anon = Math.max(0, hold.anon - Math.max(0, full - hold.hit));
    if (w.canDecode) {
      s.st = 'decoding';
      r.dw = w.info.id;
      this.setPhase(r, 'decoding');
      this.emitToken(w, s);
    } else {
      w.batch.splice(w.batch.indexOf(s), 1);
      this.router.onEvent(this.now, { type: 'prefill_done', request: r.id, worker: w.info.id });
      this.setPhase(r, 'decode_queued');
      this.routeDecode(r);
    }
  }

  private emitToken(w: W, s: Seq) {
    const r = s.r;
    r.generated++;
    w.outInt++;
    w.outTot++;
    this.iOut++;
    this.totals.output_tokens++;
    if (r.lastTok !== null) {
      const gap = this.now - r.lastTok;
      r.itlSum += gap;
      r.itlN++;
      if (gap > r.itlMax) r.itlMax = gap;
      this.iItl.add(gap / 1000);
      this.rItl.add(gap / 1000);
    } else {
      const wid = w.info.id;
      this.at(this.now + w.latToGw, () => {
        if (r.done) return;
        r.firstGw = this.now;
        r.tl.first_token_us = this.now;
        const ttft = (this.now - r.tl.arrival_us) / 1000;
        this.iTtft.add(ttft);
        this.rTtft.add(ttft);
        this.router.onEvent(this.now, { type: 'first_token', request: r.id, worker: wid });
      });
    }
    r.lastTok = this.now;
    if (r.generated >= r.O) this.completeAtWorker(w, s);
  }

  private completeAtWorker(w: W, s: Seq) {
    const r = s.r;
    w.batch.splice(w.batch.indexOf(s), 1);
    w.completed++;
    // The answer's full blocks become shareable: the next turn starts with them.
    const outSegs = r.segs.concat([{ id: `o:${r.sess.id}:${r.turn}`, len: r.O }]);
    const fullHashes = this.extendHashes(outSegs, r.P + r.O, r.hashes);
    const hold = r.holds.get(w.info.id);
    if (hold) {
      const pFull = Math.floor(r.P / this.cluster.kv_block_size);
      w.pool!.commit(fullHashes.slice(pFull), hold.pinned, (h) => this.indexAdd(w.info.id, h));
      hold.anon = Math.max(0, hold.anon - Math.max(0, fullHashes.length - pFull));
      w.pool!.release(hold.pinned, hold.anon);
      r.holds.delete(w.info.id);
    }
    r.sess.segs = outSegs;
    r.sess.tokens = r.P + r.O;
    r.sess.hashes = fullHashes;
    this.at(this.now + w.latToGw, () => this.finish(r, 'completed', null));
  }

  // ------------------------------------------------------ finishing / faults

  private finish(r: Req, status: RequestStatus, error: string | null) {
    if (r.done) return;
    r.done = true;
    this.reqs.delete(r.id);
    for (const wid of [r.ew, r.pw, r.dw]) {
      if (wid === null) continue;
      const w = this.workers[wid];
      if (w.queue.some((q) => q.r === r)) w.queue = w.queue.filter((q) => q.r !== r);
      const i = w.batch.findIndex((s) => s.r === r);
      if (i >= 0) w.batch.splice(i, 1);
    }
    for (const [wid, h] of r.holds) {
      const w = this.workers[wid];
      if (w.alive && w.pool) w.pool.release(h.pinned, h.anon);
    }
    r.holds.clear();
    r.tl.finish_us = this.now;
    const ttft = r.firstGw !== null ? r.firstGw - r.tl.arrival_us : null;
    const itlMean = r.itlN ? r.itlSum / r.itlN : null;
    const e2e = status === 'completed' ? this.now - r.tl.arrival_us : null;
    const slaOk =
      status === 'completed' && ttft !== null && ttft <= this.sla.ttft_ms * 1000 && (itlMean === null || itlMean <= this.sla.itl_ms * 1000);
    const rec: RequestRecord = {
      id: r.id,
      session: r.sess.id,
      class: r.sess.cls.name,
      turn: r.turn,
      status,
      error,
      prompt_tokens: r.P,
      cached_tokens: r.cached ?? 0,
      output_tokens: status === 'completed' ? r.O : r.generated,
      images: r.images.length,
      encode_worker: r.ew,
      prefill_worker: r.pw,
      decode_worker: r.dw === r.pw ? null : r.dw, // the real server: null when the prefill worker decodes too
      kv_transfer_bytes: r.kvBytes,
      timeline: { ...r.tl },
      ttft_us: ttft,
      itl_mean_us: itlMean,
      itl_max_us: r.itlN ? r.itlMax : null,
      e2e_us: e2e,
      sla_ok: slaOk,
    };
    this.records.push(rec);
    if (this.records.length > MAX_RECORDS) this.records.splice(0, this.records.length - MAX_RECORDS);
    this.log({ type: 'done', at_us: this.now, record: rec });
    if (status === 'completed') {
      this.totals.completed++;
      this.iDone++;
      if (slaOk) {
        this.totals.sla_ok++;
        this.iSlaOk++;
      }
      if (e2e !== null) {
        this.iE2e.add(e2e / 1000);
        this.rE2e.add(e2e / 1000);
      }
      this.router.onEvent(this.now, { type: 'finished', request: r.id });
      const s = r.sess;
      if (s.alive && s.turn < s.turns) {
        const think = Math.max(0, sampleDist(this.rng, s.cls.think_time_s));
        this.at(this.now + think * 1e6, () => this.nextTurn(s));
      }
    } else {
      if (status === 'failed') this.totals.failed++;
      else this.totals.rejected++;
      this.iFail++;
      r.sess.alive = false;
      this.router.onEvent(this.now, { type: 'failed', request: r.id });
    }
  }

  setWorkerAlive(id: number, alive: boolean) {
    const w = this.workers[id];
    if (!w) throw new Error(`no worker ${id}`);
    if (w.alive === alive) return;
    if (!alive) {
      w.alive = false;
      for (const r of [...this.reqs.values()]) {
        const holds = r.holds.has(id);
        const enc = r.ew === id && (r.phase === 'encode_queued' || r.phase === 'encoding');
        const pre = r.pw === id && ['embedding_transfer', 'prefill_queued', 'prefilling'].includes(r.phase);
        const dec = r.dw === id && ['decode_queued', 'kv_transfer', 'decoding', 'prefilling', 'prefill_queued'].includes(r.phase);
        if (holds || enc || pre || dec) this.finish(r, 'failed', `worker w${id} (${w.info.name}) failed`);
      }
      w.pool?.clear();
      for (const set of this.index.values()) set.delete(id);
      w.queue = [];
      w.batch = [];
      w.encJob = null;
      w.encCache.clear();
      if (w.stepping) this.addBusy(w);
      w.stepping = false;
      w.epoch++;
    } else {
      w.alive = true;
    }
    this.router.onEvent(this.now, { type: 'worker_status', worker: id, alive });
    this.log({ type: 'worker_status', at_us: this.now, worker: id, alive });
  }

  setLink(id: number, bandwidth: number | null | undefined, latency: number | null | undefined) {
    const l = this.links[id];
    if (!l) throw new Error(`no link ${id}`);
    if (bandwidth != null) {
      if (!(bandwidth > 0)) throw new Error('bandwidth_gbps must be > 0');
      l.bw = bandwidth;
    }
    if (latency != null) {
      if (!(latency >= 0)) throw new Error('latency_us must be >= 0');
      l.lat = Math.round(latency);
    }
    const info = this.cluster.links[id];
    const a = this.cluster.nodes[info.a].name;
    const b = this.cluster.nodes[info.b].name;
    this.log({ type: 'note', at_us: this.now, text: `link ${a}–${b} set to ${l.bw} Gb/s, ${l.lat} µs` });
  }

  setRouter(cfg: RouterConfig) {
    this.router = buildMockRouter(this.cluster, cfg);
    this.routerCfg = cfg;
    this.log({ type: 'note', at_us: this.now, text: `router switched to ${cfg.kind}` });
  }

  setRouterParam(name: string, value: number) {
    const err = this.router.setParam(name, value);
    if (err) throw new Error(err);
    this.log({ type: 'note', at_us: this.now, text: `router param ${name} = ${value}` });
  }

  // ------------------------------------------------------------- network

  private lat(a: number, b: number): number {
    if (a === b) return this.engine.intra_node_latency_us;
    const n = this.cluster.paths.n;
    let lat = 0;
    for (const l of this.cluster.paths.links[a * n + b]) lat += this.links[l].lat;
    return lat;
  }

  private transfer(kind: TransferKind, r: Req, from: number, to: number, bytes: number, done: () => void) {
    const n = this.cluster.paths.n;
    const path = from === to ? [] : this.cluster.paths.links[from * n + to];
    let lat: number;
    let bw: number;
    if (from === to) {
      lat = this.engine.intra_node_latency_us;
      bw = this.engine.intra_node_bandwidth_gbps;
    } else {
      lat = 0;
      bw = Number.POSITIVE_INFINITY;
      for (const id of path) {
        const l = this.links[id];
        lat += l.lat;
        bw = Math.min(bw, l.bw / (1 + l.active));
      }
    }
    const dur = lat + Math.ceil(((bytes * 8) / (bw * 1e9)) * 1e6);
    for (const id of path) {
      const l = this.links[id];
      l.active++;
      l.bytesInt += bytes;
      l.bytesTotal += bytes;
    }
    this.log({ type: 'transfer', at_us: this.now, end_us: this.now + dur, request: r.id, kind, from, to, links: path.slice(), bytes });
    this.at(this.now + dur, () => {
      for (const id of path) this.links[id].active = Math.max(0, this.links[id].active - 1);
      done();
    });
  }

  // ----------------------------------------------------------- KV index

  private indexAdd(w: number, h: string) {
    let s = this.index.get(h);
    if (!s) {
      s = new Set();
      this.index.set(h, s);
    }
    s.add(w);
  }

  private unindex(w: number, h: string) {
    const s = this.index.get(h);
    if (!s) return;
    s.delete(w);
    if (s.size === 0) this.index.delete(h);
  }

  // ------------------------------------------------------------ outputs

  private setPhase(r: Req, p: RequestPhase) {
    if (r.phase !== p) {
      r.phase = p;
      r.since = this.now;
    }
  }

  private log(e: LogEvent) {
    if (!this.eventLog) return;
    this.events.push(e);
    if (this.events.length > MAX_EVENTS) {
      const drop = this.events.length - MAX_EVENTS;
      this.events.splice(0, drop);
      this.droppedEvents += drop;
    }
  }

  drainEvents(): { events: LogEvent[]; dropped: number } {
    const out = { events: this.events, dropped: this.droppedEvents };
    this.events = [];
    this.droppedEvents = 0;
    return out;
  }

  recentRecords(limit: number): RequestRecord[] {
    return this.records.slice(-limit).reverse();
  }

  private sample() {
    const iv = this.engine.sample_interval_us;
    const ivS = iv / 1e6;
    const workers = this.workers.map((w) => {
      if (w.stepping) {
        const d = this.now - Math.max(w.stepStart, this.lastSample);
        if (d > 0) w.busy += d;
      }
      w.util = Math.min(1, w.busy / iv);
      w.busy = 0;
      w.outTps = w.outInt / ivS;
      w.preTps = w.preInt / ivS;
      w.outInt = 0;
      w.preInt = 0;
      const cap = w.pool?.capacity ?? 0;
      return {
        util: w.util,
        running: w.info.role === 'encode' ? (w.encJob ? 1 : 0) : w.batch.length,
        queue_len: w.queue.length,
        kv_used_frac: cap ? (w.pool!.active + w.pool!.cached) / cap : 0,
        output_tps: w.outTps,
      };
    });
    // Stepping workers carried busy time into the next interval from `now`.
    for (const l of this.links) {
      l.util = Math.min(1, (l.bytesInt * 8) / (l.bw * 1e9 * ivS));
      l.bytesInt = 0;
    }
    let queued = 0;
    for (const w of this.workers) queued += w.queue.length;
    const p: MetricsPoint = {
      seq: this.metrics.length,
      t_us: this.now,
      arrivals: this.iArr,
      completions: this.iDone,
      failures: this.iFail,
      in_flight: this.reqs.size,
      queued,
      output_tps: this.iOut / ivS,
      prefill_tps: this.iPre / ivS,
      cache_hit_ratio: this.iPrompt > 0 ? this.iCached / this.iPrompt : null,
      ttft_ms: this.iTtft.pcts(),
      itl_ms: this.iItl.pcts(),
      e2e_ms: this.iE2e.pcts(),
      sla_ok_ratio: this.iDone > 0 ? this.iSlaOk / this.iDone : null,
      kv_transfer_bytes: this.iKv,
      workers,
    };
    this.metrics.push(p);
    this.lastSample = this.now;
    this.iArr = this.iDone = this.iFail = this.iOut = this.iPre = this.iPrompt = this.iCached = this.iKv = this.iSlaOk = 0;
    this.iTtft.reset();
    this.iItl.reset();
    this.iE2e.reset();
    if (!this.finished) this.at(this.now + iv, () => this.sample());
  }

  private phaseOrder(r: Req) {
    return r.tl.arrival_us;
  }

  snapshot(maxRequests: number): Snapshot {
    const workers: WorkerState[] = this.workers.map((w) => {
      let prefilling = 0;
      let decoding = 0;
      let awaiting = 0;
      let pending = 0;
      for (const s of w.batch) {
        if (s.st === 'prefilling') {
          prefilling++;
          pending += s.left;
        } else if (s.st === 'decoding') decoding++;
        else awaiting++;
      }
      for (const q of w.queue) if (q.stage === 'prefill') pending += q.r.P;
      return {
        id: w.info.id,
        alive: w.alive,
        queue_len: w.queue.length,
        pending_prefill_tokens: pending,
        prefilling: w.info.role === 'encode' ? (w.encJob ? 1 : 0) : prefilling,
        decoding,
        awaiting_kv: awaiting,
        kv_active_blocks: w.pool?.active ?? 0,
        kv_cached_blocks: w.pool?.cached ?? 0,
        kv_capacity_blocks: w.pool?.capacity ?? 0,
        util: w.util,
        last_step_us: w.lastStepUs,
        last_step_prefill_tokens: w.lastPre,
        last_step_decode_seqs: w.lastDec,
        output_tps: w.outTps,
        prefill_tps: w.preTps,
        completed: w.completed,
        output_tokens_total: w.outTot,
        prefill_tokens_total: w.preTot,
        cached_tokens_total: w.cachedTot,
      };
    });
    const links: LinkState[] = this.links.map((l, id) => ({
      id,
      bandwidth_gbps: l.bw,
      latency_us: l.lat,
      active_transfers: l.active,
      util: l.util,
      bytes_total: l.bytesTotal,
    }));
    const requests: RequestBrief[] = [];
    for (const r of this.reqs.values()) {
      if (requests.length >= maxRequests) break;
      requests.push({
        id: r.id,
        session: r.sess.id,
        class: r.sess.cls.name,
        turn: r.turn,
        phase: r.phase,
        phase_since_us: r.since,
        arrival_us: this.phaseOrder(r),
        encode_worker: r.ew,
        prefill_worker: r.pw,
        decode_worker: r.dw === r.pw ? null : r.dw,
        prompt_tokens: r.P,
        cached_tokens: r.cached,
        prefilled_tokens: r.prefilled,
        output_tokens: r.O,
        generated_tokens: r.generated,
        first_token_us: r.firstGw,
      });
    }
    return {
      now_us: this.now,
      finished: this.finished,
      router: { kind: this.router.kind, params: this.router.params() },
      arrival_scale: this.arrivalScale,
      workers,
      links,
      requests,
      totals: { ...this.totals, in_flight: this.reqs.size },
    };
  }

  summary(): RunSummary {
    const dur = Math.max(1e-9, this.now / 1e6);
    const t = { ...this.totals, in_flight: this.reqs.size };
    const workers: WorkerSummary[] = this.workers.map((w) => ({
      worker: w.info.id,
      name: w.info.name,
      util: Math.min(1, w.busyTotal / Math.max(1, this.now)),
      completed: w.completed,
      output_tokens: w.outTot,
      prefill_tokens: w.preTot,
      cached_tokens: w.cachedTot,
    }));
    return {
      scenario: this.scenario.name,
      router: { kind: this.router.kind, params: this.router.params() },
      sim_duration_s: dur,
      totals: t,
      ttft_ms: this.rTtft.pcts(),
      itl_ms: this.rItl.pcts(),
      e2e_ms: this.rE2e.pcts(),
      output_tps: t.output_tokens / dur,
      requests_per_s: t.completed / dur,
      goodput_rps: t.sla_ok / dur,
      cache_hit_ratio: t.prompt_tokens > 0 ? t.cached_tokens / t.prompt_tokens : 0,
      sla_ok_ratio: t.completed > 0 ? t.sla_ok / t.completed : 0,
      workers,
    };
  }
}
