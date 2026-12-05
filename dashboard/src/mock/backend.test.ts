import { describe, expect, it } from 'vitest';
import type { DoneEvent, LogEvent, RequestRecord, RoutedEvent } from '../api/types';
import { termsAreAdditive } from '../lib/explain';
import { sampleEvents } from './MockBackend';
import { MOCK_ROUTERS } from './routers';
import { MOCK_SCENARIOS } from './scenarios';
import { MockSim } from './sim';

const routed = (i: number): LogEvent => ({ type: 'routed', at_us: i, request: i, stage: 'prefill', worker: 0, explain: null });
const done = (i: number, status: RequestRecord['status']): LogEvent => ({ type: 'done', record: { id: i, status } as RequestRecord }) as DoneEvent;

describe('server-side event sampling (as the real server does it)', () => {
  it('keeps failures and status events, samples routine kinds to 100 each, keeps order', () => {
    const evs: LogEvent[] = [];
    for (let i = 0; i < 500; i++) evs.push(routed(i));
    for (let i = 0; i < 300; i++) evs.push(done(i, i % 50 === 0 ? 'failed' : 'completed'));
    evs.push({ type: 'worker_status', at_us: 1, worker: 0, alive: false });
    evs.push({ type: 'note', at_us: 2, text: 'hi' });
    const { events, dropped } = sampleEvents(evs, () => 0.5);
    const kinds = (t: string) => events.filter((e) => e.type === t);
    expect(kinds('routed').length).toBe(100);
    expect(kinds('worker_status').length).toBe(1);
    expect(kinds('note').length).toBe(1);
    const dones = kinds('done') as DoneEvent[];
    expect(dones.filter((d) => d.record.status === 'failed').length).toBe(6);
    expect(dones.filter((d) => d.record.status === 'completed').length).toBe(100);
    expect(dropped).toBe(evs.length - events.length);
    const idx = events.map((e) => evs.indexOf(e));
    expect(idx).toEqual([...idx].sort((a, b) => a - b));
  });

  it('passes small batches through untouched', () => {
    const evs = [routed(1), routed(2)];
    expect(sampleEvents(evs)).toEqual({ events: evs, dropped: 0 });
  });
});

describe('mock routers mirror the real explanations', () => {
  const kinds = MOCK_ROUTERS.map((r) => r.kind);
  it('offers the same router kinds as the server', () => {
    expect(kinds).toEqual(['round-robin', 'random', 'least-loaded', 'p2c', 'session-affinity', 'kv', 'kv-plus', 'template']);
  });

  for (const id of ['homelab-3pc', 'homelab-disagg', 'vlm-epd']) {
    it(`explains every decision additively with real term names (${id})`, () => {
      for (const kind of kinds) {
        const sim = new MockSim(MOCK_SCENARIOS.find((s) => s.id === id)!.scenario, { router: { kind, seed: 1, params: { router_temperature: kind === 'kv-plus' ? 0.5 : 0 } } });
        sim.runUntil(40e6);
        const evs = sim.drainEvents().events.filter((e): e is RoutedEvent => e.type === 'routed' && e.explain !== null);
        expect(evs.length).toBeGreaterThan(5);
        for (const e of evs) {
          const ex = e.explain!;
          expect(ex.policy).toBe(kind);
          expect(ex.candidates.some((c) => c.worker === e.worker)).toBe(true);
          if (kind !== 'random') expect(termsAreAdditive(ex.candidates)).toBe(true);
          const probs = ex.candidates.map((c) => c.probability);
          if (probs.some((p) => p !== null)) expect(probs.reduce<number>((a, p) => a + (p ?? 0), 0)).toBeCloseTo(1, 6);
          if (kind === 'kv') {
            const names = ex.candidates[0].terms.map((t) => t.name);
            if (e.stage === 'decode') expect(names).toEqual(['active_decode_blocks', 'incoming_active_blocks', 'active_request_blocks']);
            if (e.stage === 'encode') expect(names).toEqual(['active_encode_images', 'incoming_images', 'cached_images']);
            if (e.stage === 'prefill') expect(names.slice(0, 4)).toEqual(['active_prefill_blocks', 'incoming_prompt_blocks', 'overlap_credit', 'prefill_clamp']);
            for (const c of ex.candidates) expect(c.terms.find((t) => t.name === 'overlap_credit')?.value ?? 0).toBeLessThanOrEqual(0);
            expect(ex.note?.startsWith(`${e.stage} · `)).toBe(true);
          }
        }
        // Aggregated requests carry no separate decode worker, as on the server.
        if (id === 'homelab-3pc') for (const r of sim.recentRecords(50)) expect(r.decode_worker).toBeNull();
      }
    });
  }
});
