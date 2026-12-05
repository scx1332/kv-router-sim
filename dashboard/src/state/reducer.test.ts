import { describe, expect, it } from 'vitest';
import type { LogEvent, MetricsPoint, Pcts, RequestRecord, RoutedEvent, RunStatus, RunSummary, Snapshot, Timeline, WsMessage } from '../api/types';
import { buildCluster } from '../mock/cluster';
import { TEST_SCENARIOS } from '../mock/scenarios';
import { CAPS, appendCapped, appendMetrics, initialData, isSameRun, mergeRecords, reduce, splitEvents, type DataState } from './reducer';

const scenario = TEST_SCENARIOS[0].scenario;
const cluster = buildCluster(scenario);
const run = (id: number, state: RunStatus['state'] = 'running'): RunStatus => ({ state, speed: 1, achieved_speed: 1, run_id: id });
const P: Pcts = { count: 0, mean: 0, p50: 0, p95: 0, p99: 0, max: 0 };

function point(seq: number): MetricsPoint {
  return {
    seq,
    t_us: seq * 1_000_000,
    arrivals: 1,
    completions: 1,
    failures: 0,
    in_flight: 2,
    queued: 0,
    output_tps: 100,
    prefill_tps: 1000,
    cache_hit_ratio: null,
    ttft_ms: P,
    itl_ms: P,
    e2e_ms: P,
    sla_ok_ratio: null,
    kv_transfer_bytes: 0,
    workers: [],
  };
}

const TL: Timeline = {
  arrival_us: 0,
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
};

function record(id: number, finish: number): RequestRecord {
  return {
    id,
    session: 1,
    class: 'chat',
    turn: 0,
    status: 'completed',
    prompt_tokens: 100,
    cached_tokens: 0,
    output_tokens: 10,
    images: 0,
    encode_worker: null,
    prefill_worker: 0,
    decode_worker: 0,
    kv_transfer_bytes: 0,
    timeline: { ...TL, arrival_us: finish - 10, finish_us: finish },
    ttft_us: 5,
    itl_mean_us: 1,
    itl_max_us: 1,
    e2e_us: 10,
    sla_ok: true,
  };
}

function routed(at: number): RoutedEvent {
  return { type: 'routed', at_us: at, request: at, stage: 'prefill', worker: 0, explain: null };
}

const hello = (id: number, history: MetricsPoint[] = []): WsMessage => ({ type: 'hello', run: run(id), scenario, cluster, history });

function snapshot(id: number): WsMessage {
  const sim = { now_us: 1, finished: false, workers: [], links: [], requests: [] } as unknown as Snapshot;
  return { type: 'snapshot', run: run(id), sim };
}

function fold(msgs: WsMessage[], s: DataState = initialData('mock', 'test')): DataState {
  return msgs.reduce((acc, m) => reduce(acc, m, 0), s);
}

describe('reducer', () => {
  it('hello starts a session and loads history', () => {
    const s = fold([hello(1, [point(0), point(1)])]);
    expect(s.loaded).toBe('sim');
    expect(s.session?.runId).toBe(1);
    expect(s.session?.cluster.workers.length).toBe(cluster.workers.length);
    expect(s.metrics.map((p) => p.seq)).toEqual([0, 1]);
    expect(s.session?.disaggregated).toBe(false);
  });

  it('a second hello resets everything from the previous run', () => {
    let s = fold([hello(1), { type: 'metrics', points: [point(0), point(1)] }, { type: 'events', events: [routed(1)], dropped: 3 }, snapshot(1)]);
    expect(s.routed.length).toBe(1);
    expect(s.dropped).toBe(3);
    expect(s.snap).not.toBeNull();
    s = reduce(s, hello(2), 0);
    expect(s.session?.runId).toBe(2);
    expect(s.metrics).toEqual([]);
    expect(s.routed).toEqual([]);
    expect(s.dropped).toBe(0);
    expect(s.snap).toBeNull();
  });

  it('a new run the server started by itself replaces a finished one with nothing left over', () => {
    // An always-on server (serve --autostart) restarts the scenario a while
    // after a run finished: the browser just gets a hello with a new run id.
    const finishedSnap: WsMessage = {
      type: 'snapshot',
      run: run(1, 'finished'),
      sim: { now_us: 9, finished: true, workers: [], links: [], requests: [] } as unknown as Snapshot,
    };
    const events: LogEvent[] = [routed(1), { type: 'done', at_us: 5, record: record(1, 5) }, { type: 'note', at_us: 6, text: 'x' }];
    let s = fold([hello(1, [point(0)]), { type: 'metrics', points: [point(1)] }, { type: 'events', events, dropped: 2 }, finishedSnap]);
    s = { ...s, summary: { runId: 1, data: {} as RunSummary, atUs: 9 } };
    expect([s.run?.state, s.snap?.finished, s.done.length, s.log.length, s.metrics.length]).toEqual(['finished', true, 1, 1, 2]);
    s = reduce(s, hello(2), 1000);
    expect(s.loaded).toBe('sim');
    expect(s.session?.runId).toBe(2);
    expect(s.run).toEqual(run(2));
    expect(s.snap).toBeNull();
    expect(s.summary).toBeNull();
    expect([s.metrics, s.routed, s.done, s.log]).toEqual([[], [], [], []]);
    expect([s.dropped, s.lastDropWallMs, s.eventsSeen]).toEqual([0, null, 0]);
    // A straggler from the old run is not drawn against the new one.
    s = reduce(s, finishedSnap, 1001);
    expect(s.snap).toBeNull();
    s = reduce(s, snapshot(2), 1002);
    expect(s.snap?.finished).toBe(false);
  });

  it('a hello while the start screen shows (idle) loads the run', () => {
    let s = fold([hello(1), snapshot(1), { type: 'idle' }]);
    expect(s.loaded).toBe('idle');
    s = reduce(s, hello(2, [point(0), point(1)]), 0);
    expect(s.loaded).toBe('sim');
    expect(s.session?.runId).toBe(2);
    expect(s.metrics.map((p) => p.seq)).toEqual([0, 1]);
  });

  it('a repeated hello for the same run on the same connection keeps the feeds (lagging-client resync)', () => {
    let s = fold([hello(1, [point(0), point(1)]), snapshot(1), { type: 'events', events: [routed(1)], dropped: 0 }, { type: 'metrics', points: [point(2)] }]);
    expect(isSameRun(s, 1)).toBe(true);
    s = reduce(s, hello(1, [point(1), point(2), point(3), point(4)]), 0);
    expect(s.routed.length).toBe(1);
    expect(s.snap).not.toBeNull();
    expect(s.metrics.map((p) => p.seq)).toEqual([0, 1, 2, 3, 4]);
  });

  it('a hello on a new connection resets even with the same run id (the server may have restarted)', () => {
    let s = fold([hello(1), snapshot(1), { type: 'events', events: [routed(1)], dropped: 0 }]);
    s = { ...s, connEpoch: s.connEpoch + 1 };
    expect(isSameRun(s, 1)).toBe(false);
    s = reduce(s, hello(1), 0);
    expect(s.routed).toEqual([]);
    expect(s.snap).toBeNull();
    expect(s.session?.epoch).toBe(s.connEpoch);
  });

  it('remembers when the server last sampled events away', () => {
    let s = fold([hello(1)]);
    s = reduce(s, { type: 'events', events: [routed(1)], dropped: 0 }, 100);
    expect(s.lastDropWallMs).toBeNull();
    s = reduce(s, { type: 'events', events: [routed(2)], dropped: 40 }, 200);
    s = reduce(s, { type: 'events', events: [routed(3)], dropped: 0 }, 300);
    expect(s.lastDropWallMs).toBe(200);
    expect(s.dropped).toBe(40);
  });

  it('idle clears the run', () => {
    const s = fold([hello(1), snapshot(1), { type: 'idle' }]);
    expect(s.loaded).toBe('idle');
    expect(s.session).toBeNull();
    expect(s.snap).toBeNull();
    expect(s.run).toBeNull();
  });

  it('ignores data that arrives without a session or for another run', () => {
    let s = fold([{ type: 'metrics', points: [point(0)] }, { type: 'events', events: [routed(1)], dropped: 0 }, snapshot(7)]);
    expect(s.metrics).toEqual([]);
    expect(s.routed).toEqual([]);
    expect(s.snap).toBeNull();
    expect(s.run?.run_id).toBe(7);
    s = fold([hello(1), snapshot(2)]);
    expect(s.snap).toBeNull();
    expect(s.run?.run_id).toBe(2);
  });

  it('deduplicates metrics by seq (history overlap after reconnect)', () => {
    const s = fold([hello(1, [point(0), point(1), point(2)]), { type: 'metrics', points: [point(1), point(2), point(3)] }]);
    expect(s.metrics.map((p) => p.seq)).toEqual([0, 1, 2, 3]);
    expect(appendMetrics([point(5)], [point(4)]).map((p) => p.seq)).toEqual([5]);
  });

  it('bounds every list', () => {
    const many = Array.from({ length: CAPS.metrics + 50 }, (_, i) => point(i));
    expect(appendMetrics([], many).length).toBe(CAPS.metrics);
    expect(appendMetrics([], many)[0].seq).toBe(50);
    const evs = Array.from({ length: CAPS.routed + 10 }, (_, i) => routed(i));
    const s = fold([hello(1), { type: 'events', events: evs.slice(0, 100), dropped: 0 }, { type: 'events', events: evs.slice(100), dropped: 0 }]);
    expect(s.routed.length).toBe(CAPS.routed);
    expect(s.routed[s.routed.length - 1].at_us).toBe(CAPS.routed + 9);
    expect(s.eventsSeen).toBe(CAPS.routed + 10);
  });

  it('appendCapped keeps the newest items', () => {
    expect(appendCapped([1, 2, 3], [4, 5], 4)).toEqual([2, 3, 4, 5]);
    expect(appendCapped([1, 2], [3, 4, 5, 6, 7], 3)).toEqual([5, 6, 7]);
    const a = [1];
    expect(appendCapped(a, [], 3)).toBe(a);
  });

  it('splits events by kind and sums dropped', () => {
    const events: LogEvent[] = [
      routed(1),
      { type: 'done', at_us: 100, record: record(1, 100) },
      { type: 'transfer', at_us: 1, end_us: 6, request: 1, kind: 'kv', from: 0, to: 1, links: [], bytes: 10 },
      { type: 'worker_status', at_us: 2, worker: 0, alive: false },
      { type: 'note', at_us: 3, text: 'hi' },
      { type: 'future_kind' } as unknown as LogEvent,
    ];
    const parts = splitEvents(events);
    expect(parts.routed.length).toBe(1);
    expect(parts.done.length).toBe(1);
    expect(parts.transfers.length).toBe(1);
    expect(parts.log.length).toBe(2);
    const s = fold([hello(1), { type: 'events', events, dropped: 4 }, { type: 'events', events: [], dropped: 6 }]);
    expect(s.dropped).toBe(10);
    expect(s.done.length).toBe(1);
    expect(s.log.length).toBe(2);
  });

  it('merges finished records from REST and live events without duplicates', () => {
    const live = mergeRecords([], [record(1, 100), record(2, 200)]);
    expect(live.map((r) => r.id)).toEqual([1, 2]);
    // REST page (newest first, overlapping) merged into what the stream delivered.
    const merged = mergeRecords(live, [record(3, 300), record(2, 200), record(0, 50)]);
    expect(merged.map((r) => r.id)).toEqual([0, 1, 2, 3]);
    // Fast path: strictly newer batch is appended.
    const appended = mergeRecords(merged, [record(4, 400)]);
    expect(appended.map((r) => r.id)).toEqual([0, 1, 2, 3, 4]);
    const capped = mergeRecords(
      [],
      Array.from({ length: CAPS.done + 5 }, (_, i) => record(i, i * 10)),
    );
    expect(capped.length).toBe(CAPS.done);
    expect(capped[0].id).toBe(5);
  });
});
