// The one seam between the UI and "a routerlab backend". The real
// implementation (HttpBackend) talks REST + WebSocket to lab-server; the demo
// implementation (src/mock/) runs a fake simulation in the browser and speaks
// exactly the same messages. Nothing outside src/api and src/mock knows which
// one is in use, except for the badge in the top bar.

import type {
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

export type BackendMode = 'live' | 'mock';

/** State of the push channel (the WebSocket, or the mock's stand-in). */
export type ConnState = 'connecting' | 'open' | 'reconnecting';

export interface StreamHandlers {
  onMessage(msg: WsMessage): void;
  /** `detail` is a human-readable reason for reconnects. */
  onConnState(state: ConnState, detail?: string): void;
}

export interface Backend {
  readonly mode: BackendMode;
  /** Shown next to the mode badge (e.g. why the mock is running). */
  readonly label: string;

  meta(): Promise<Meta>;
  scenario(id: string): Promise<Scenario>;
  start(req: StartRequest): Promise<RunStatus>;
  control(req: ControlRequest): Promise<RunStatus>;
  command(cmd: SimCommand): Promise<void>;
  /** null when no simulation is loaded (HTTP 404). */
  state(): Promise<Snapshot | null>;
  summary(): Promise<RunSummary>;
  /** Most recent first. */
  records(limit: number): Promise<RequestRecord[]>;
  compare(req: CompareRequest): Promise<CompareResponse>;

  /** Open the push channel; returns a function that closes it for good. */
  subscribe(handlers: StreamHandlers): () => void;
}

/** A non-2xx API response (body `ApiError`) or a transport failure. */
export class ApiRequestError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.name = 'ApiRequestError';
    this.status = status;
  }
}

/**
 * routerlab itself never answers 401 or 403. They come from a proxy in front
 * of a public deployment that lets anyone watch (GET, WebSocket) but asks for
 * a password to change the run (POST). The browser shows its own sign-in
 * prompt for basic auth; this is what we say if the visitor cancels it.
 */
export const LOCKED_MESSAGE = 'Controls are locked on this deployment; sign in to change the run.';

/** Was this a POST refused by the deployment's access control (see LOCKED_MESSAGE)? */
export function isLocked(e: unknown): boolean {
  return e instanceof ApiRequestError && (e.status === 401 || e.status === 403);
}
