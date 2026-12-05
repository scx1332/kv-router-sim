// In-browser stand-in for lab-server: the same REST surface and the same
// WebSocket message flow, driven by MockSim and paced against the wall clock
// like the real server. Behaviour copied from the real server:
//   - on connect: `idle`, or `hello` immediately followed by `snapshot`;
//   - each publish: `snapshot`, then `metrics` (only new points), then
//     `events` (only if any); every 100 ms while running, every 1 s while
//     paused or finished, plus once right after any command;
//   - events per message: failed/rejected completions, worker status and notes
//     always kept; completed requests, routing decisions and transfers
//     reservoir-sampled to 100 each; `dropped` = discarded in this message;
//   - stop broadcasts `idle` (its reply still carries the old state) and the
//     run-scoped endpoints then answer 404; a finished run stays inspectable,
//     `resume` does nothing and `step` answers 409;
//   - speed persists across runs; comparisons run one at a time (a second
//     request waits for the first; 503 only when a run blows its wall budget).
// Every message is JSON round-tripped so the UI sees exactly wire-shaped data.

import { ApiRequestError, type Backend, type StreamHandlers } from '../api/backend';
import type {
  CompareRequest,
  LogEvent,
  CompareResponse,
  ControlRequest,
  Meta,
  RequestRecord,
  RunState,
  RunStatus,
  RunSummary,
  Scenario,
  SimCommand,
  Snapshot,
  StartRequest,
  WsMessage,
} from '../api/types';
import { BUILTIN_GPUS } from './cluster';
import { MOCK_ROUTERS } from './routers';
import { MOCK_SCENARIOS } from './scenarios';
import { MockSim } from './sim';

const TICK_MS = 100;
const IDLE_PUBLISH_MS = 1000;
const BUDGET_MS = 45;
const SAMPLE_PER_KIND = 100;
const SNAPSHOT_REQUESTS = 500;
const HISTORY_MAX = 10_000;
const MAX_SPEED = 100_000;
const RECORDS_DEFAULT = 100;
const RECORDS_MAX = 2000;
const COMPARE_MAX_S = 3600;
const COMPARE_MAX_ROUTERS = 12;

/**
 * The server's per-message event budget: keep what must not be missed, sample
 * the routine kinds (reservoir, SAMPLE_PER_KIND each), keep the order.
 */
export function sampleEvents(events: LogEvent[], rand: () => number = Math.random): { events: LogEvent[]; dropped: number } {
  const keep: number[] = [];
  const pools: Record<'done' | 'routed' | 'transfer', number[]> = { done: [], routed: [], transfer: [] };
  const seen = { done: 0, routed: 0, transfer: 0 };
  events.forEach((e, i) => {
    const kind = e.type === 'done' ? (e.record.status === 'completed' ? 'done' : null) : e.type === 'routed' || e.type === 'transfer' ? e.type : null;
    if (kind === null) {
      keep.push(i);
      return;
    }
    const pool = pools[kind];
    const n = ++seen[kind];
    if (pool.length < SAMPLE_PER_KIND) pool.push(i);
    else {
      const j = Math.floor(rand() * n);
      if (j < SAMPLE_PER_KIND) pool[j] = i;
    }
  });
  const idx = [...keep, ...pools.done, ...pools.routed, ...pools.transfer].sort((a, b) => a - b);
  return { events: idx.map((i) => events[i]), dropped: events.length - idx.length };
}

function wire<T>(x: T): T {
  return JSON.parse(JSON.stringify(x)) as T;
}

function delay<T>(v: T, ms = 30): Promise<T> {
  return new Promise((res) => setTimeout(() => res(v), ms));
}

export class MockBackend implements Backend {
  readonly mode = 'mock' as const;
  readonly label: string;

  private sim: MockSim | null = null;
  private runId = 0;
  private runState: RunState = 'paused';
  private speed = 1;
  private achieved = 0;
  private stepTarget: number | null = null;
  private metricsSent = 0;
  private subs = new Set<StreamHandlers>();
  private lastTick = performance.now();
  private lastPublish = 0;
  private publishNow = false;
  private compareQueue: Promise<void> = Promise.resolve();

  constructor(label: string) {
    this.label = label;
    setInterval(() => this.tick(), TICK_MS);
  }

  // ------------------------------------------------------------------ REST

  meta(): Promise<Meta> {
    return delay(
      wire({
        scenarios: MOCK_SCENARIOS.map((s) => ({ id: s.id, name: s.scenario.name, description: s.scenario.description ?? '' })),
        routers: MOCK_ROUTERS,
        gpu_catalog: BUILTIN_GPUS,
      }),
    );
  }

  scenario(id: string): Promise<Scenario> {
    const s = MOCK_SCENARIOS.find((x) => x.id === id);
    if (!s) return Promise.reject(new ApiRequestError(404, `unknown scenario \`${id}\``));
    return delay(wire(s.scenario));
  }

  async start(req: StartRequest): Promise<RunStatus> {
    const scenario = req.scenario ?? MOCK_SCENARIOS.find((x) => x.id === req.scenario_id)?.scenario;
    if (!scenario) throw new ApiRequestError(400, `unknown scenario \`${req.scenario_id ?? ''}\``);
    let sim: MockSim;
    try {
      sim = new MockSim(wire(scenario), { router: req.router ?? null, seed: req.seed ?? null });
    } catch (e) {
      throw new ApiRequestError(400, (e as Error).message);
    }
    this.sim = sim;
    this.runId += 1;
    this.runState = req.paused ? 'paused' : 'running';
    if (req.speed != null) this.speed = req.speed;
    if (req.speed != null && !(req.speed >= 0 && req.speed <= MAX_SPEED)) throw new ApiRequestError(400, `speed must be within [0, ${MAX_SPEED}]`);
    this.achieved = 0;
    this.stepTarget = null;
    this.metricsSent = 0;
    this.broadcast(this.hello());
    this.broadcast(this.snapshotMsg());
    return delay(this.status(), 10);
  }

  async control(req: ControlRequest): Promise<RunStatus> {
    const sim = this.requireSim();
    if (req.action === 'stop') {
      // Like the server: the reply carries the state the run had; then idle.
      if (this.runState === 'running') this.runState = 'paused';
      const reply = this.status();
      this.sim = null;
      this.broadcast({ type: 'idle' });
      return delay(reply, 10);
    }
    switch (req.action) {
      case 'pause':
        if (this.runState === 'running') this.runState = 'paused';
        break;
      case 'resume':
        if (this.runState !== 'finished') this.runState = 'running';
        break;
      case 'step':
        if (this.runState === 'finished') throw new ApiRequestError(409, 'the run has finished; start a new one');
        if (!(req.sim_ms > 0)) throw new ApiRequestError(400, 'sim_ms must be > 0');
        this.stepTarget = sim.now + req.sim_ms * 1000;
        this.runState = 'running';
        break;
      case 'set_speed':
        if (!(req.speed >= 0 && req.speed <= MAX_SPEED)) throw new ApiRequestError(400, `speed must be within [0, ${MAX_SPEED}]`);
        this.speed = req.speed;
        break;
    }
    this.publishNow = true;
    return delay(this.status(), 10);
  }

  async command(cmd: SimCommand): Promise<void> {
    const sim = this.requireSim();
    try {
      switch (cmd.type) {
        case 'set_arrival_scale':
          if (!(cmd.scale >= 0)) throw new Error('scale must be >= 0');
          sim.setArrivalScale(cmd.scale);
          break;
        case 'set_router':
          sim.setRouter(cmd.config);
          break;
        case 'set_router_param':
          sim.setRouterParam(cmd.name, cmd.value);
          break;
        case 'set_worker_alive':
          sim.setWorkerAlive(cmd.worker, cmd.alive);
          break;
        case 'set_link':
          sim.setLink(cmd.link, cmd.bandwidth_gbps, cmd.latency_us);
          break;
      }
    } catch (e) {
      throw new ApiRequestError(400, (e as Error).message);
    }
    this.publishNow = true;
    await delay(undefined, 10);
  }

  async state(): Promise<Snapshot | null> {
    return this.sim ? wire(this.sim.snapshot(SNAPSHOT_REQUESTS)) : null;
  }

  async summary(): Promise<RunSummary> {
    return wire(this.requireSim().summary());
  }

  async records(limit: number = RECORDS_DEFAULT): Promise<RequestRecord[]> {
    const sim = this.requireSim();
    return delay(wire(sim.recentRecords(Math.min(RECORDS_MAX, Math.max(1, limit)))), 20);
  }

  async compare(req: CompareRequest): Promise<CompareResponse> {
    const scenario = req.scenario ?? MOCK_SCENARIOS.find((x) => x.id === req.scenario_id)?.scenario;
    if (!scenario) throw new ApiRequestError(400, `unknown scenario \`${req.scenario_id ?? ''}\``);
    if (!req.routers.length) throw new ApiRequestError(400, 'no routers given');
    if (req.routers.length > COMPARE_MAX_ROUTERS) throw new ApiRequestError(400, `at most ${COMPARE_MAX_ROUTERS} routers per comparison`);
    const duration = req.duration_s ?? scenario.duration_s ?? 60;
    if (!(duration > 0 && duration <= COMPARE_MAX_S)) {
      throw new ApiRequestError(400, `duration_s must be > 0 and <= ${COMPARE_MAX_S} simulated seconds (got ${duration})`);
    }
    // Like the server: comparisons run one at a time; later ones wait their turn.
    const turn = this.compareQueue.then(() => this.runCompare(scenario, req, duration));
    this.compareQueue = turn.then(
      () => undefined,
      () => undefined,
    );
    return turn;
  }

  private async runCompare(scenario: Scenario, req: CompareRequest, duration: number): Promise<CompareResponse> {
    const runs: RunSummary[] = [];
    for (const router of req.routers) {
      let sim: MockSim;
      try {
        sim = new MockSim(wire(scenario), { router, seed: req.seed ?? null, durationS: duration, eventLog: false });
      } catch (e) {
        throw new ApiRequestError(400, (e as Error).message);
      }
      const hardStop = (duration + 120) * 1e6;
      let t0 = performance.now();
      while (!sim.finished && sim.now < hardStop) {
        sim.runUntil(sim.now + 250_000);
        if (performance.now() - t0 > 30) {
          await delay(undefined, 0);
          t0 = performance.now();
        }
      }
      runs.push(sim.summary());
    }
    return wire({ runs });
  }

  // ------------------------------------------------------------- push side

  subscribe(h: StreamHandlers): () => void {
    this.subs.add(h);
    h.onConnState('connecting');
    const t = setTimeout(() => {
      if (!this.subs.has(h)) return;
      h.onConnState('open');
      if (!this.sim) return h.onMessage({ type: 'idle' });
      h.onMessage(wire(this.hello()));
      h.onMessage(wire(this.snapshotMsg()));
    }, 60);
    return () => {
      clearTimeout(t);
      this.subs.delete(h);
    };
  }

  private broadcast(msg: WsMessage) {
    const m = wire(msg);
    for (const h of this.subs) h.onMessage(m);
  }

  private hello(): WsMessage {
    const sim = this.sim!;
    this.metricsSent = sim.metrics.length;
    return { type: 'hello', run: this.status(), scenario: sim.scenario, cluster: sim.cluster, history: sim.metrics.slice(-HISTORY_MAX) };
  }

  private snapshotMsg(): WsMessage {
    return { type: 'snapshot', run: this.status(), sim: this.sim!.snapshot(SNAPSHOT_REQUESTS) };
  }

  private status(): RunStatus {
    return { state: this.runState, speed: this.speed, achieved_speed: this.runState === 'running' ? this.achieved : 0, run_id: this.runId };
  }

  private requireSim(): MockSim {
    if (!this.sim) throw new ApiRequestError(404, 'no simulation is loaded');
    return this.sim;
  }

  private tick() {
    const now = performance.now();
    const wallDt = Math.min(0.5, (now - this.lastTick) / 1000);
    this.lastTick = now;
    const sim = this.sim;
    if (!sim) return;

    if (this.runState === 'running') {
      const t0 = sim.now;
      const target =
        this.stepTarget ?? (this.speed > 0 ? sim.now + this.speed * wallDt * 1e6 : Number.POSITIVE_INFINITY);
      const start = performance.now();
      while (sim.now < target && performance.now() - start < BUDGET_MS && !sim.finished) {
        sim.runUntil(Math.min(target, sim.now + 20_000));
      }
      if (sim.finished) {
        this.runState = 'finished';
        this.publishNow = true;
      } else if (this.stepTarget !== null && sim.now >= this.stepTarget) {
        this.stepTarget = null;
        this.runState = 'paused';
        this.publishNow = true;
      }
      const inst = wallDt > 0 ? (sim.now - t0) / 1e6 / wallDt : 0;
      this.achieved = this.achieved === 0 ? inst : this.achieved * 0.7 + inst * 0.3;
    }

    if (!this.subs.size) return;
    const due = this.runState === 'running' || this.publishNow || now - this.lastPublish >= IDLE_PUBLISH_MS;
    if (!due) return;
    this.publishNow = false;
    this.lastPublish = now;
    this.broadcast(this.snapshotMsg());
    if (sim.metrics.length > this.metricsSent) {
      this.broadcast({ type: 'metrics', points: sim.metrics.slice(this.metricsSent) });
      this.metricsSent = sim.metrics.length;
    }
    const drained = sim.drainEvents();
    if (drained.events.length) {
      const { events, dropped } = sampleEvents(drained.events);
      this.broadcast({ type: 'events', events, dropped: dropped + drained.dropped });
    }
  }
}
