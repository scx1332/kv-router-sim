// Application wiring: the two stores (server-driven data, local UI state),
// the WebSocket dispatcher and the actions the UI calls. Components import
// hooks and actions from here and never touch the backend directly.

import { isLocked, LOCKED_MESSAGE, type Backend } from '../api/backend';
import type {
  CompareRequest,
  CompareResponse,
  ControlRequest,
  LinkId,
  NodeId,
  RequestId,
  RoutedEvent,
  RouterConfig,
  SimCommand,
  StartRequest,
  WorkerId,
  WsMessage,
} from '../api/types';
import { initialData, isSameRun, mergeRecords, reduce, type DataState } from './reducer';
import { createStore, useSelector, type Equality, type Store } from './store';
import { transfers } from './transfers';

// ------------------------------------------------------------------ UI state

export type Selection =
  | { kind: 'worker'; id: WorkerId }
  | { kind: 'link'; id: LinkId }
  | { kind: 'node'; id: NodeId }
  | { kind: 'request'; id: RequestId }
  | { kind: 'decision'; ev: RoutedEvent };

export type Tab = 'charts' | 'requests' | 'decisions' | 'compare' | 'summary';
export type Theme = 'dark' | 'light';

export interface Toast {
  id: number;
  kind: 'error' | 'info';
  text: string;
}

export interface UiState {
  selection: Selection | null;
  tab: Tab;
  theme: Theme;
  /** Seconds of simulated time shown in charts; 0 = everything kept. */
  chartWindowS: number;
  /** Decision feed stops scrolling so one decision can be studied. */
  feedFrozen: boolean;
  glossary: { open: boolean; focus: string | null };
  /** Narrow screens: the inspector is an overlay. */
  inspectorOpen: boolean;
  toasts: Toast[];
}

function initialTheme(): Theme {
  try {
    const t = localStorage.getItem('routerlab.theme');
    if (t === 'light' || t === 'dark') return t;
  } catch {
    /* storage unavailable */
  }
  return 'dark';
}

export const ui = createStore<UiState>({
  selection: null,
  tab: 'charts',
  theme: initialTheme(),
  chartWindowS: 300,
  feedFrozen: false,
  glossary: { open: false, focus: null },
  inspectorOpen: false,
  toasts: [],
});

export function useUi<T>(sel: (s: UiState) => T, eq?: Equality<T>): T {
  return useSelector(ui, sel, eq);
}

// ---------------------------------------------------------------- data state

let backend: Backend | null = null;
let dataStore: Store<DataState> = createStore(initialData('live', ''));

export function data(): Store<DataState> {
  return dataStore;
}

export function useData<T>(sel: (s: DataState) => T, eq?: Equality<T>): T {
  return useSelector(dataStore, sel, eq);
}

export function getBackend(): Backend {
  if (!backend) throw new Error('backend not initialised');
  return backend;
}

let toastSeq = 0;
export function toast(text: string, kind: Toast['kind'] = 'error') {
  const id = ++toastSeq;
  // The same text again (say, every click on a locked control) replaces the
  // visible copy and restarts its timer instead of stacking up.
  ui.update((s) => ({ ...s, toasts: [...s.toasts.filter((t) => t.text !== text).slice(-3), { id, kind, text }] }));
  setTimeout(() => ui.update((s) => ({ ...s, toasts: s.toasts.filter((t) => t.id !== id) })), kind === 'error' ? 7000 : 3500);
}

/** Turn a rejected action into a toast (the UI never needs the error itself). */
function fail(what: string) {
  return (e: unknown): void => {
    // Locked by the deployment: whatever was attempted, the reason is the same.
    if (isLocked(e)) return toast(LOCKED_MESSAGE);
    const msg = e instanceof Error ? e.message : String(e);
    toast(`${what}: ${msg}`);
  };
}

export function handleMessage(msg: WsMessage) {
  const prev = dataStore.get();
  const newRun = msg.type === 'idle' || (msg.type === 'hello' && !isSameRun(prev, msg.run.run_id));
  const next = reduce(prev, msg, performance.now());
  if (newRun) {
    // Also when nobody asked for it (an always-on server restarting its
    // scenario): nothing selected or frozen may point into the old run. The
    // narrow-screen inspector overlay closes, as it does on deselect.
    transfers.clear();
    ui.update((s) => ({ ...s, selection: null, inspectorOpen: false, feedFrozen: false, tab: s.tab === 'summary' ? 'charts' : s.tab }));
  }
  if (msg.type === 'events' && next.session) {
    const xs = msg.events.filter((e) => e.type === 'transfer');
    if (xs.length) transfers.push(xs, performance.now());
  }
  dataStore.set(next);
  if (msg.type === 'hello' && newRun) void loadRecords();
  // A run that just finished (or is finished when we join it): fetch its summary once.
  const finished = (r: DataState['run'], snap: DataState['snap']) => r?.state === 'finished' || !!snap?.finished;
  if (next.session && finished(next.run, next.snap) && !finished(prev.run, prev.snap) && next.summary?.runId !== next.session.runId) {
    void actions.loadSummary();
  }
}

/** Finished requests the server still holds (most recent first; it caps at 2000). */
async function loadRecords() {
  const runId = dataStore.get().session?.runId;
  try {
    const recs = await getBackend().records(500);
    const s = dataStore.get();
    if (s.session?.runId !== runId) return;
    dataStore.set({ ...s, done: mergeRecords(s.done, recs) });
  } catch {
    /* records are a nicety; the live Done events fill the list anyway */
  }
}

async function loadMeta() {
  for (let attempt = 0; ; attempt++) {
    try {
      const meta = await getBackend().meta();
      dataStore.set({ ...dataStore.get(), meta, metaError: null });
      return;
    } catch (e) {
      dataStore.set({ ...dataStore.get(), metaError: e instanceof Error ? e.message : String(e) });
      await new Promise((r) => setTimeout(r, Math.min(5000, 1000 * (attempt + 1))));
    }
  }
}

/** Connect to the backend; returns a cleanup function. */
export function initApp(b: Backend): () => void {
  backend = b;
  dataStore = createStore(initialData(b.mode, b.label));
  void loadMeta();
  const unsub = b.subscribe({
    onMessage: handleMessage,
    onConnState: (state, detail) => {
      const s = dataStore.get();
      const connEpoch = state === 'open' && s.conn.state !== 'open' ? s.connEpoch + 1 : s.connEpoch;
      dataStore.set({ ...s, conn: { ...s.conn, state, detail }, connEpoch });
    },
  });
  return unsub;
}

// ------------------------------------------------------------------ actions

/**
 * The server keeps the speed across runs (and cannot change it while idle),
 * so a new run silently inherits the last one: after "max" it would finish at
 * once. The start forms therefore show and send a speed, defaulting to the
 * last one this browser used.
 */
export function rememberedSpeed(): number | null {
  try {
    const v = localStorage.getItem('routerlab.speed');
    return v === null ? null : Number(v);
  } catch {
    return null;
  }
}
function rememberSpeed(v: number) {
  try {
    localStorage.setItem('routerlab.speed', String(v));
  } catch {
    /* storage unavailable */
  }
}

/** Apply a control reply, unless the stream has moved on (idle, or a newer run). */
function setRun(run: DataState['run']) {
  if (!run) return;
  const s = dataStore.get();
  if (s.loaded !== 'sim' || (s.session && s.session.runId !== run.run_id)) return;
  dataStore.set({ ...s, run });
}

export const actions = {
  select(sel: Selection | null) {
    ui.update((s) => ({ ...s, selection: sel, inspectorOpen: sel !== null }));
  },
  setTab(tab: Tab) {
    ui.update((s) => ({ ...s, tab }));
  },
  setTheme(theme: Theme) {
    try {
      localStorage.setItem('routerlab.theme', theme);
    } catch {
      /* ignore */
    }
    // Applied before the store notifies, so canvases re-reading CSS
    // variables on the theme change see the new values.
    document.documentElement.dataset.theme = theme;
    ui.update((s) => ({ ...s, theme }));
  },
  openGlossary(focus: string | null = null) {
    ui.update((s) => ({ ...s, glossary: { open: true, focus } }));
  },
  closeGlossary() {
    ui.update((s) => ({ ...s, glossary: { open: false, focus: null } }));
  },
  setChartWindow(sec: number) {
    ui.update((s) => ({ ...s, chartWindowS: sec }));
  },
  setFeedFrozen(v: boolean) {
    ui.update((s) => ({ ...s, feedFrozen: v }));
  },
  closeInspector() {
    ui.update((s) => ({ ...s, inspectorOpen: false }));
  },

  start(req: StartRequest) {
    if (req.speed != null) rememberSpeed(req.speed);
    return getBackend().start(req).then(setRun, fail('Could not start the simulation'));
  },
  control(req: ControlRequest) {
    return getBackend().control(req).then(setRun, fail('Control failed'));
  },
  togglePause() {
    const run = dataStore.get().run;
    if (!run) return Promise.resolve();
    if (run.state === 'running') return actions.control({ action: 'pause' });
    if (run.state === 'paused') return actions.control({ action: 'resume' });
    return Promise.resolve();
  },
  step(simMs: number) {
    return actions.control({ action: 'step', sim_ms: simMs });
  },
  setSpeed(speed: number) {
    rememberSpeed(speed);
    return actions.control({ action: 'set_speed', speed });
  },
  stop() {
    // The server broadcasts `idle`; its HTTP reply (paused/finished) is not applied.
    return getBackend()
      .control({ action: 'stop' })
      .then(() => undefined, fail('Could not stop the simulation'));
  },
  async loadSummary() {
    const runId = dataStore.get().session?.runId;
    if (runId === undefined) return;
    try {
      const data = await getBackend().summary();
      const s = dataStore.get();
      if (s.session?.runId !== runId) return;
      dataStore.set({ ...s, summary: { runId, data, atUs: s.snap?.now_us ?? 0 } });
    } catch (e) {
      fail('Could not load the run summary')(e);
    }
  },
  command(cmd: SimCommand, what = 'Command failed') {
    return getBackend().command(cmd).catch(fail(what));
  },
  setArrivalScale(scale: number) {
    return actions.command({ type: 'set_arrival_scale', scale }, 'Could not change the arrival rate');
  },
  setRouter(config: RouterConfig) {
    return actions.command({ type: 'set_router', config }, 'Could not switch router');
  },
  setRouterParam(name: string, value: number) {
    return actions.command({ type: 'set_router_param', name, value }, `Could not set ${name}`);
  },
  setWorkerAlive(worker: WorkerId, alive: boolean) {
    return actions.command({ type: 'set_worker_alive', worker, alive }, alive ? 'Could not revive worker' : 'Could not kill worker');
  },
  setLink(link: LinkId, bandwidth_gbps: number | null, latency_us: number | null) {
    return actions.command({ type: 'set_link', link, bandwidth_gbps, latency_us }, 'Could not change the link');
  },
  compare(req: CompareRequest): Promise<CompareResponse> {
    return getBackend().compare(req);
  },
  scenario(id: string) {
    return getBackend().scenario(id);
  },
};

/** Best estimate of the simulated clock right now (extrapolated between snapshots). */
export function simNowEstimate(s: DataState, wallMs: number): number {
  const snap = s.snap;
  if (!snap) return 0;
  const run = s.run;
  // At "max" the clock jumps by arbitrary amounts between snapshots: never extrapolate.
  if (!run || run.state !== 'running' || snap.finished || run.speed === 0) return snap.now_us;
  // Snapshots arrive every 100 ms while running; extrapolate at most that far.
  const dt = Math.min(120, Math.max(0, wallMs - s.snapWallMs));
  const sp = run.achieved_speed > 0 ? Math.min(run.achieved_speed, run.speed * 1.5) : run.speed;
  return snap.now_us + dt * 1000 * sp;
}
