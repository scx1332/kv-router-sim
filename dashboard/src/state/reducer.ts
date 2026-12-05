// Pure fold of WebSocket messages into dashboard data state. Everything
// unbounded on the wire is bounded here (metrics, decisions, finished
// requests, notes), so memory stays flat however long a run lasts.

import type { BackendMode, ConnState } from '../api/backend';
import { engineOf, slaOf } from '../api/defaults';
import type {
  ClusterInfo,
  RunSummary,
  EngineConfig,
  LinkId,
  LogEvent,
  Meta,
  MetricsPoint,
  NodeId,
  NoteEvent,
  RequestRecord,
  RoutedEvent,
  RunStatus,
  Scenario,
  SlaConfig,
  Snapshot,
  TransferEvent,
  WorkerId,
  WorkerStatusEvent,
  WsMessage,
} from '../api/types';

export const CAPS = {
  metrics: 3600,
  routed: 1500,
  done: 1000,
  log: 200,
} as const;

export interface SessionInfo {
  runId: number;
  scenario: Scenario;
  cluster: ClusterInfo;
  sla: SlaConfig;
  engine: EngineConfig;
  /** Cluster has encode workers (E/P/D pipeline). */
  hasEncode: boolean;
  /** Cluster has prefill-only workers (disaggregated serving). */
  disaggregated: boolean;
  /** Worker ids hosted on each node. */
  workersByNode: Map<NodeId, WorkerId[]>;
  /** "a-b" (a < b) -> link id, for drawing. */
  linkByPair: Map<string, LinkId>;
  /** Connection epoch the hello arrived on (see DataState.connEpoch). */
  epoch: number;
}

export type Loaded = 'unknown' | 'idle' | 'sim';

export interface DataState {
  conn: { state: ConnState; detail?: string; mode: BackendMode; label: string };
  meta: Meta | null;
  metaError: string | null;
  /** What the server last told us: nothing yet, no simulation, a simulation. */
  loaded: Loaded;
  session: SessionInfo | null;
  run: RunStatus | null;
  snap: Snapshot | null;
  /** performance.now() when `snap` arrived (to extrapolate the sim clock). */
  snapWallMs: number;
  metrics: MetricsPoint[];
  routed: RoutedEvent[];
  done: RequestRecord[];
  log: (NoteEvent | WorkerStatusEvent)[];
  /** Events the server said it dropped (sum of the per-message `dropped`). */
  dropped: number;
  /** Wall clock (performance.now) of the last events message that reported drops (null = never). */
  lastDropWallMs: number | null;
  eventsSeen: number;
  /**
   * Bumped every time the WebSocket (re)opens. A `hello` for the same run_id
   * on the same connection is a lagging-client resync and keeps the feeds; a
   * hello on a new connection may come from a restarted server (run ids start
   * again at 1), so it is treated as a new run.
   */
  connEpoch: number;
  /** Whole-run summary from GET /api/sim/summary (loaded on finish or on demand). */
  summary: { runId: number; data: RunSummary; atUs: number } | null;
}

export function initialData(mode: BackendMode, label: string): DataState {
  return {
    conn: { state: 'connecting', mode, label },
    meta: null,
    metaError: null,
    loaded: 'unknown',
    session: null,
    run: null,
    snap: null,
    snapWallMs: 0,
    metrics: [],
    routed: [],
    done: [],
    log: [],
    dropped: 0,
    lastDropWallMs: null,
    eventsSeen: 0,
    connEpoch: 0,
    summary: null,
  };
}

export function deriveSession(runId: number, scenario: Scenario, cluster: ClusterInfo, epoch = 0): SessionInfo {
  const workersByNode = new Map<NodeId, WorkerId[]>();
  for (const n of cluster.nodes) workersByNode.set(n.id, []);
  for (const w of cluster.workers) {
    const list = workersByNode.get(w.node) ?? [];
    list.push(w.id);
    workersByNode.set(w.node, list);
  }
  const linkByPair = new Map<string, LinkId>();
  for (const l of cluster.links) linkByPair.set(pairKey(l.a, l.b), l.id);
  return {
    runId,
    scenario,
    cluster,
    sla: slaOf(scenario),
    engine: engineOf(scenario),
    hasEncode: cluster.workers.some((w) => w.role === 'encode'),
    disaggregated: cluster.workers.some((w) => w.role === 'prefill'),
    workersByNode,
    linkByPair,
    epoch,
  };
}

/** Is this hello a resync of the run we already show (same run, same connection)? */
export function isSameRun(s: DataState, runId: number): boolean {
  return !!s.session && s.session.runId === runId && s.session.epoch === s.connEpoch;
}

export function pairKey(a: number, b: number): string {
  return a < b ? `${a}-${b}` : `${b}-${a}`;
}

/** Append `items` to `arr`, keeping only the newest `cap` entries. */
export function appendCapped<T>(arr: readonly T[], items: readonly T[], cap: number): T[] {
  if (items.length === 0) return arr as T[];
  if (items.length >= cap) return items.slice(items.length - cap);
  const keep = Math.max(0, arr.length + items.length - cap);
  return keep === 0 ? arr.concat(items) : arr.slice(keep).concat(items);
}

/** Append metrics points, ignoring ones we already have (seq <= last seq). */
export function appendMetrics(arr: readonly MetricsPoint[], pts: readonly MetricsPoint[]): MetricsPoint[] {
  const last = arr.length ? arr[arr.length - 1].seq : -1;
  const fresh = pts.filter((p) => p.seq > last);
  return appendCapped(arr, fresh, CAPS.metrics);
}

function recordTime(r: RequestRecord): number {
  return r.timeline.finish_us ?? r.timeline.arrival_us;
}

/** Merge records (any order, possibly overlapping) into the finished list. */
export function mergeRecords(arr: readonly RequestRecord[], recs: readonly RequestRecord[]): RequestRecord[] {
  if (recs.length === 0) return arr as RequestRecord[];
  // Fast path: a live batch of Done events, newer than everything we hold.
  let ordered = arr.length === 0 || recordTime(recs[0]) >= recordTime(arr[arr.length - 1]);
  for (let i = 1; ordered && i < recs.length; i++) ordered = recordTime(recs[i]) >= recordTime(recs[i - 1]);
  if (ordered) {
    const tailIds = new Set(arr.slice(-recs.length).map((r) => r.id));
    if (!recs.some((r) => tailIds.has(r.id))) return appendCapped(arr, recs, CAPS.done);
  }
  const byId = new Map<number, RequestRecord>();
  for (const r of arr) byId.set(r.id, r);
  for (const r of recs) byId.set(r.id, r);
  const all = [...byId.values()].sort((a, b) => recordTime(a) - recordTime(b) || a.id - b.id);
  return all.length > CAPS.done ? all.slice(all.length - CAPS.done) : all;
}

function resetRun(s: DataState): DataState {
  return {
    ...s,
    session: null,
    snap: null,
    metrics: [],
    routed: [],
    done: [],
    log: [],
    dropped: 0,
    lastDropWallMs: null,
    eventsSeen: 0,
    summary: null,
  };
}

/** Split an events batch by kind (transfers are consumed by the animation layer). */
export function splitEvents(events: readonly LogEvent[]) {
  const routed: RoutedEvent[] = [];
  const done: RequestRecord[] = [];
  const log: (NoteEvent | WorkerStatusEvent)[] = [];
  const transfers: TransferEvent[] = [];
  for (const e of events) {
    switch (e.type) {
      case 'routed':
        routed.push(e);
        break;
      case 'done':
        done.push(e.record);
        break;
      case 'transfer':
        transfers.push(e);
        break;
      case 'worker_status':
      case 'note':
        log.push(e);
        break;
      default:
        break; // unknown future event kinds are ignored
    }
  }
  return { routed, done, log, transfers };
}

export function reduce(s: DataState, msg: WsMessage, wallMs: number): DataState {
  switch (msg.type) {
    case 'hello': {
      const history = msg.history ?? [];
      if (isSameRun(s, msg.run.run_id)) {
        // Resync after lagging: keep feeds and selection, refresh the history
        // (it may now start later than what we hold, or extend it).
        const hist = appendMetrics([], history);
        if (!hist.length) return { ...s, loaded: 'sim', run: msg.run };
        const older = s.metrics.filter((p) => p.seq < hist[0].seq);
        return { ...s, loaded: 'sim', run: msg.run, metrics: appendCapped(older, hist, CAPS.metrics) };
      }
      const base = resetRun(s);
      return {
        ...base,
        loaded: 'sim',
        session: deriveSession(msg.run.run_id, msg.scenario, msg.cluster, s.connEpoch),
        run: msg.run,
        metrics: appendMetrics([], history),
      };
    }
    case 'idle':
      return { ...resetRun(s), loaded: 'idle', run: null };
    case 'snapshot': {
      if (!s.session) {
        // A snapshot without a preceding hello (should not happen): keep the
        // run status so controls work, but there is no cluster to draw.
        return { ...s, run: msg.run };
      }
      if (msg.run.run_id !== s.session.runId) {
        // A new run started and its hello has not arrived yet: the snapshot
        // indexes a different cluster, so do not draw it against this one.
        return { ...s, run: msg.run };
      }
      return { ...s, run: msg.run, snap: msg.sim, snapWallMs: wallMs };
    }
    case 'metrics': {
      if (!s.session) return s;
      return { ...s, metrics: appendMetrics(s.metrics, msg.points ?? []) };
    }
    case 'events': {
      if (!s.session) return s;
      const events = msg.events ?? [];
      const { routed, done, log } = splitEvents(events);
      return {
        ...s,
        routed: appendCapped(s.routed, routed, CAPS.routed),
        done: done.length ? mergeRecords(s.done, done) : s.done,
        log: appendCapped(s.log, log, CAPS.log),
        dropped: s.dropped + (msg.dropped ?? 0),
        lastDropWallMs: (msg.dropped ?? 0) > 0 ? wallMs : s.lastDropWallMs,
        eventsSeen: s.eventsSeen + events.length,
      };
    }
    default:
      return s;
  }
}
