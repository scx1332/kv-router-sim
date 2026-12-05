// Real backend: REST under /api and the /api/ws WebSocket (see
// docs/ARCHITECTURE.md §6). In dev, Vite proxies /api to 127.0.0.1:7900; in
// production the backend serves this bundle itself, so same-origin works.

import { ApiRequestError, LOCKED_MESSAGE, type Backend, type StreamHandlers } from './backend';
import type {
  ApiError,
  CompareRequest,
  CompareResponse,
  ControlRequest,
  Meta,
  RequestRecord,
  RunStatus,
  RunSummary,
  Scenario,
  SimCommand,
  Snapshot,
  StartRequest,
  WsMessage,
} from './types';

const WS_TYPES = new Set(['hello', 'idle', 'snapshot', 'metrics', 'events']);

export class HttpBackend implements Backend {
  readonly mode = 'live' as const;
  readonly label: string;
  private readonly base: string;

  constructor(base = '') {
    this.base = base;
    this.label = 'routerlab server';
  }

  private async request<T>(method: string, path: string, body?: unknown): Promise<T> {
    let res: Response;
    try {
      res = await fetch(this.base + path, {
        method,
        headers: body === undefined ? undefined : { 'content-type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
    } catch (e) {
      throw new ApiRequestError(0, `network error: ${(e as Error).message}`);
    }
    const text = await res.text();
    if (!res.ok) {
      // A proxy's access control, not routerlab (its body is the proxy's HTML page).
      if (method !== 'GET' && (res.status === 401 || res.status === 403)) throw new ApiRequestError(res.status, LOCKED_MESSAGE);
      let message = `${method} ${path}: HTTP ${res.status}`;
      try {
        const err = JSON.parse(text) as ApiError;
        if (err && typeof err.error === 'string') message = err.error;
      } catch {
        /* non-JSON error body (e.g. the dev proxy's own 502) */
      }
      throw new ApiRequestError(res.status, message);
    }
    if (text === '') return undefined as T;
    try {
      return JSON.parse(text) as T;
    } catch {
      throw new ApiRequestError(res.status, `${method} ${path}: response is not JSON`);
    }
  }

  meta() {
    return this.request<Meta>('GET', '/api/meta');
  }
  scenario(id: string) {
    return this.request<Scenario>('GET', `/api/scenarios/${encodeURIComponent(id)}`);
  }
  start(req: StartRequest) {
    return this.request<RunStatus>('POST', '/api/sim/start', req);
  }
  control(req: ControlRequest) {
    return this.request<RunStatus>('POST', '/api/sim/control', req);
  }
  async command(cmd: SimCommand) {
    await this.request<unknown>('POST', '/api/sim/command', cmd);
  }
  async state() {
    try {
      return await this.request<Snapshot>('GET', '/api/sim/state');
    } catch (e) {
      if (e instanceof ApiRequestError && e.status === 404) return null;
      throw e;
    }
  }
  summary() {
    return this.request<RunSummary>('GET', '/api/sim/summary');
  }
  records(limit: number) {
    return this.request<RequestRecord[]>('GET', `/api/sim/records?limit=${Math.min(2000, Math.max(1, Math.floor(limit)))}`);
  }
  compare(req: CompareRequest) {
    return this.request<CompareResponse>('POST', '/api/compare', req);
  }

  subscribe(handlers: StreamHandlers): () => void {
    return openReconnectingSocket(wsUrl(this.base, '/api/ws'), handlers);
  }
}

export function wsUrl(base: string, path: string): string {
  if (/^https?:\/\//.test(base)) {
    return base.replace(/^http/, 'ws') + path;
  }
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${proto}//${location.host}${base}${path}`;
}

/** Backoff schedule for reconnect attempts (ms), capped at the last entry. */
export function reconnectDelay(attempt: number): number {
  const steps = [250, 500, 1000, 2000, 4000];
  const d = steps[Math.min(attempt, steps.length - 1)];
  return d + Math.floor(Math.random() * d * 0.2);
}

/**
 * A WebSocket that reconnects forever with backoff. Every (re)connect is
 * followed by the server's `hello` or `idle`, which resets client state, so
 * no resume logic is needed here.
 */
function openReconnectingSocket(url: string, h: StreamHandlers): () => void {
  let ws: WebSocket | null = null;
  let closed = false;
  let attempt = 0;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const connect = () => {
    if (closed) return;
    h.onConnState(attempt === 0 ? 'connecting' : 'reconnecting');
    let socket: WebSocket;
    try {
      socket = new WebSocket(url);
    } catch (e) {
      schedule(`cannot open WebSocket: ${(e as Error).message}`);
      return;
    }
    ws = socket;
    socket.onopen = () => {
      attempt = 0;
      h.onConnState('open');
    };
    socket.onmessage = (ev) => {
      if (typeof ev.data !== 'string') return;
      let msg: WsMessage;
      try {
        msg = JSON.parse(ev.data) as WsMessage;
      } catch {
        console.warn('[ws] dropping non-JSON message');
        return;
      }
      if (!msg || typeof msg !== 'object' || !WS_TYPES.has((msg as { type?: string }).type ?? '')) {
        console.warn('[ws] dropping message of unknown type', (msg as { type?: unknown })?.type);
        return;
      }
      h.onMessage(msg);
    };
    socket.onclose = (ev) => {
      if (ws === socket) ws = null;
      schedule(ev.reason || (ev.code === 1006 ? 'connection lost' : `closed (${ev.code})`));
    };
    socket.onerror = () => {
      /* onclose follows and handles the retry */
    };
  };

  const schedule = (why: string) => {
    if (closed) return;
    const delay = reconnectDelay(attempt);
    attempt += 1;
    h.onConnState('reconnecting', `${why}; retrying in ${(delay / 1000).toFixed(1)} s`);
    timer = setTimeout(connect, delay);
  };

  connect();
  return () => {
    closed = true;
    if (timer) clearTimeout(timer);
    if (ws) {
      ws.onclose = null;
      ws.close();
    }
  };
}
