// The wiring in app.ts, driven the way the WebSocket drives it: a fake
// backend captures the stream handlers, the test plays server messages.

import { describe, expect, it, vi } from 'vitest';

vi.hoisted(() => {
  // Node's experimental localStorage prints a warning when touched, and
  // app.ts reads it on import (theme). Storage unavailable is a case app.ts
  // handles anyway, as in a locked-down browser.
  Object.defineProperty(globalThis, 'localStorage', { value: undefined, configurable: true, writable: true });
});

import { ApiRequestError, LOCKED_MESSAGE, type Backend, type StreamHandlers } from '../api/backend';
import type { RequestRecord, RunStatus, RunSummary, Snapshot, WsMessage } from '../api/types';
import { buildCluster } from '../mock/cluster';
import { TEST_SCENARIOS } from '../mock/scenarios';
import { actions, data, initApp, ui } from './app';

const scenario = TEST_SCENARIOS[0].scenario;
const cluster = buildCluster(scenario);
const status = (id: number, state: RunStatus['state'] = 'running'): RunStatus => ({ state, speed: 1, achieved_speed: 1, run_id: id });
const hello = (id: number): WsMessage => ({ type: 'hello', run: status(id), scenario, cluster, history: [] });
const snapshot = (id: number, finished = false): WsMessage => ({
  type: 'snapshot',
  run: status(id, finished ? 'finished' : 'running'),
  sim: { now_us: 5, finished, workers: [], links: [], requests: [] } as unknown as Snapshot,
});
const doneRecord = { id: 7, timeline: { arrival_us: 1, finish_us: 2 } } as unknown as RequestRecord;

function never<T>(): Promise<T> {
  return new Promise<T>(() => {});
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  const p = new Promise<T>((r) => (resolve = r));
  return { p, resolve };
}

const flush = () => new Promise((r) => setTimeout(r, 0));

function connect(over: Partial<Backend> = {}): { h: StreamHandlers; stop: () => void } {
  let handlers: StreamHandlers | null = null;
  const b: Backend = {
    mode: 'mock',
    label: 'test',
    meta: never,
    scenario: never,
    start: never,
    control: never,
    command: never,
    state: async () => null,
    summary: never,
    records: async () => [],
    compare: never,
    subscribe: (h) => {
      handlers = h;
      return () => {};
    },
    ...over,
  };
  const stop = initApp(b);
  handlers!.onConnState('open');
  return { h: handlers!, stop };
}

describe('app wiring', () => {
  it('a run the server starts by itself resets the view, and late replies about the old run are dropped', async () => {
    const summary1 = deferred<RunSummary>();
    const records1 = deferred<RequestRecord[]>();
    let recordCalls = 0;
    const { h, stop } = connect({
      summary: () => summary1.p,
      records: () => (++recordCalls === 1 ? records1.p : Promise.resolve([])),
    });
    h.onMessage(hello(1)); // asks for run 1's records
    h.onMessage(snapshot(1, true)); // finished: asks for run 1's summary
    expect(data().get().run?.state).toBe('finished');
    actions.select({ kind: 'request', id: 7 });
    actions.setTab('summary');
    actions.setFeedFrozen(true);

    // Nobody touches anything; the server starts the scenario again.
    h.onMessage(hello(2));
    expect(ui.get()).toMatchObject({ selection: null, inspectorOpen: false, tab: 'charts', feedFrozen: false });
    expect(data().get().session?.runId).toBe(2);

    // The replies for run 1 arrive after run 2 began: they must not stick to it.
    summary1.resolve({ scenario: 'old' } as RunSummary);
    records1.resolve([doneRecord]);
    await flush();
    const d = data().get();
    expect(d.session?.runId).toBe(2);
    expect(d.summary).toBeNull();
    expect(d.done).toEqual([]);
    expect(d.run?.state).toBe('running');
    stop();
  });

  it('a hello while the start screen shows switches to the run', () => {
    const { h, stop } = connect();
    h.onMessage({ type: 'idle' });
    expect(data().get().loaded).toBe('idle');
    h.onMessage(hello(4));
    h.onMessage(snapshot(4));
    const d = data().get();
    expect([d.loaded, d.session?.runId, d.snap?.now_us]).toEqual(['sim', 4, 5]);
    stop();
  });

  it('a control refused by the deployment says so, once, without the action prefix', async () => {
    const locked = () => Promise.reject(new ApiRequestError(401, LOCKED_MESSAGE));
    const { h, stop } = connect({ start: locked, control: locked, command: locked });
    h.onMessage(hello(1));
    ui.update((s) => ({ ...s, toasts: [] }));
    await actions.togglePause();
    await actions.setArrivalScale(2);
    await actions.start({ scenario_id: 'x' });
    expect(ui.get().toasts.map((t) => t.text)).toEqual([LOCKED_MESSAGE]);
    // Any other failure keeps saying what failed and why.
    const other = connect({ control: () => Promise.reject(new ApiRequestError(409, 'the run has finished')) });
    other.h.onMessage(hello(1));
    await actions.step(100);
    expect(ui.get().toasts.map((t) => t.text)).toContain('Control failed: the run has finished');
    other.stop();
    stop();
  });
});
