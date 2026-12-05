import { afterEach, describe, expect, it, vi } from 'vitest';
import { ApiRequestError, LOCKED_MESSAGE } from './backend';
import { HttpBackend } from './http';

/** What nginx answers when basic auth is required and was not given. */
const NGINX_401 = '<html><head><title>401 Authorization Required</title></head><body><center><h1>401 Authorization Required</h1></center></body></html>';

function respond(status: number, body: string) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(body, { status })),
  );
}

async function failure(p: Promise<unknown>): Promise<ApiRequestError> {
  const e = await p.then(
    () => null,
    (x: unknown) => x,
  );
  expect(e).toBeInstanceOf(ApiRequestError);
  return e as ApiRequestError;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('HttpBackend errors', () => {
  it('a POST refused by the deployment (401/403) says the controls are locked', async () => {
    const b = new HttpBackend('http://routerlab.test');
    for (const st of [401, 403]) {
      respond(st, NGINX_401);
      const calls = [
        () => b.start({ scenario_id: 'steady-chat' }),
        () => b.control({ action: 'pause' }),
        () => b.command({ type: 'set_arrival_scale', scale: 2 }),
        () => b.compare({ scenario_id: 'steady-chat', routers: [{ kind: 'kv', seed: 0, params: {} }] }),
      ];
      for (const call of calls) {
        const e = await failure(call());
        expect([e.status, e.message]).toEqual([st, LOCKED_MESSAGE]);
      }
    }
  });

  it('other failures keep the server message, or the status line', async () => {
    const b = new HttpBackend('http://routerlab.test');
    respond(400, JSON.stringify({ error: 'speed must be between 0 and 100000' }));
    expect((await failure(b.control({ action: 'set_speed', speed: -1 }))).message).toBe('speed must be between 0 and 100000');
    // GETs are public in that deployment; a 401 there is not about controls.
    respond(401, NGINX_401);
    expect((await failure(b.summary())).message).toBe('GET /api/sim/summary: HTTP 401');
  });
});
