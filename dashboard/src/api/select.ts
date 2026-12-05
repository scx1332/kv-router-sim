// Picks the backend implementation at startup.
//
//  * `?mock=1`            -> in-browser demo simulation.
//  * dev server, backend unreachable (and no `?mock=0`) -> demo simulation,
//    flagged in the top bar as a fallback.
//  * otherwise            -> the real server.
//
// The mock is loaded with a dynamic import, so it is a separate chunk that the
// real path never downloads.

import type { Backend } from './backend';
import { HttpBackend } from './http';

async function loadMock(label: string): Promise<Backend> {
  const { MockBackend } = await import('../mock/MockBackend');
  return new MockBackend(label);
}

export async function selectBackend(): Promise<Backend> {
  const params = new URLSearchParams(location.search);
  const mock = params.get('mock');
  if (mock === '1' || mock === 'true') {
    return loadMock('demo mode (?mock=1)');
  }
  const live = new HttpBackend('');
  if (import.meta.env.DEV && mock !== '0') {
    try {
      await live.meta();
    } catch {
      return loadMock('backend unreachable on :7900 — dev fallback to demo mode');
    }
  }
  return live;
}
