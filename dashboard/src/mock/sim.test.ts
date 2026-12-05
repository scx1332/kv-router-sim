import { describe, expect, it } from 'vitest';
import { MOCK_SCENARIOS, TEST_SCENARIOS } from './scenarios';
import { MockSim } from './sim';

function scenario(id: string) {
  return TEST_SCENARIOS.find((s) => s.id === id)!.scenario;
}

// Set MOCK_REPORT=1 to print the tuning report (node env, no @types/node needed).
const REPORT = (globalThis as { process?: { env: Record<string, string | undefined> } }).process?.env.MOCK_REPORT;

function run(id: string, kind: string, seconds: number, scale = 1) {
  const sim = new MockSim(scenario(id), { router: { kind, seed: 1, params: {} } });
  sim.setArrivalScale(scale);
  const t0 = performance.now();
  sim.runUntil(seconds * 1e6);
  const wall = performance.now() - t0;
  return { sim, s: sim.summary(), wall };
}

describe('mock simulation', () => {
  it('runs every scenario and completes requests through the real phases', () => {
    for (const { id } of MOCK_SCENARIOS) {
      const { sim, s, wall } = run(id, 'kv', 90);
      if (REPORT) {
        const last = sim.metrics.slice(-30);
        const avg = (f: (p: (typeof last)[0]) => number) => last.reduce((a, p) => a + f(p), 0) / last.length;
        console.log(
          id,
          `wall=${wall.toFixed(0)}ms`,
          `done=${s.totals.completed} fail=${s.totals.failed} rej=${s.totals.rejected} inflight=${s.totals.in_flight}`,
          `ttft p50=${s.ttft_ms.p50.toFixed(0)} p95=${s.ttft_ms.p95.toFixed(0)}`,
          `itl p50=${s.itl_ms.p50.toFixed(1)} p95=${s.itl_ms.p95.toFixed(1)}`,
          `tps=${s.output_tps.toFixed(0)} rps=${s.requests_per_s.toFixed(2)} hit=${(s.cache_hit_ratio * 100).toFixed(0)}% sla=${(s.sla_ok_ratio * 100).toFixed(0)}%`,
          `util=${s.workers.map((w) => w.util.toFixed(2)).join(',')}`,
          `queued~${avg((p) => p.queued).toFixed(1)}`,
        );
      }
      expect(s.totals.completed).toBeGreaterThan(20);
      expect(s.ttft_ms.count).toBeGreaterThan(0);
      expect(sim.metrics.length).toBe(90);
      expect(sim.metrics.every((p, i) => p.seq === i)).toBe(true);
      const snap = sim.snapshot(100);
      expect(snap.workers.length).toBe(sim.cluster.workers.length);
      for (const w of snap.workers) {
        expect(w.kv_active_blocks + w.kv_cached_blocks).toBeLessThanOrEqual(w.kv_capacity_blocks);
        expect(w.kv_active_blocks).toBeGreaterThanOrEqual(0);
      }
    }
  });

  it('is deterministic for a given seed and router', () => {
    const a = run('homelab-agg', 'kv', 30).s;
    const b = run('homelab-agg', 'kv', 30).s;
    expect(a).toEqual(b);
  });

  it('KV-aware routing reuses more cache than round robin', () => {
    const kv = run('homelab-agg', 'kv', 120).s;
    const rr = run('homelab-agg', 'round-robin', 120).s;
    if (REPORT) {
      console.log('kv hit', kv.cache_hit_ratio, 'ttft', kv.ttft_ms.p50, '| rr hit', rr.cache_hit_ratio, 'ttft', rr.ttft_ms.p50);
    }
    expect(kv.cache_hit_ratio).toBeGreaterThan(rr.cache_hit_ratio);
  });

  it('disaggregated runs move KV between workers; VLM runs encode images', () => {
    const d = run('disagg-pd', 'kv', 60);
    expect(d.s.totals.kv_transfer_bytes).toBeGreaterThan(0);
    const v = run('vlm-epd', 'kv', 60);
    const { events } = v.sim.drainEvents();
    expect(events.some((e) => e.type === 'transfer' && e.kind === 'image')).toBe(true);
    expect(events.some((e) => e.type === 'transfer' && e.kind === 'embedding')).toBe(true);
    expect(events.some((e) => e.type === 'routed' && e.stage === 'encode')).toBe(true);
    expect(events.some((e) => e.type === 'done' && e.record.timeline.encode_start_us !== null)).toBe(true);
  });

  it('never overcommits KV memory, even with a degraded link holding KV on prefill workers', () => {
    const sim = new MockSim(scenario('disagg-pd'), { router: { kind: 'kv', seed: 1, params: {} } });
    sim.setArrivalScale(2);
    sim.runUntil(10e6);
    for (const l of sim.cluster.links) sim.setLink(l.id, l.bandwidth_gbps / 10, null);
    for (let t = 10; t <= 90; t += 0.5) {
      sim.runUntil(t * 1e6);
      for (const w of sim.snapshot(0).workers) {
        expect(w.kv_active_blocks + w.kv_cached_blocks).toBeLessThanOrEqual(w.kv_capacity_blocks);
      }
    }
  });

  it('killing a worker fails its requests and empties its cache', () => {
    const sim = new MockSim(scenario('homelab-agg'));
    sim.runUntil(40e6);
    sim.drainEvents();
    sim.setWorkerAlive(0, false);
    const snap = sim.snapshot(1000);
    expect(snap.workers[0].alive).toBe(false);
    expect(snap.workers[0].kv_active_blocks + snap.workers[0].kv_cached_blocks).toBe(0);
    expect(snap.requests.every((r) => r.prefill_worker !== 0 && r.decode_worker !== 0)).toBe(true);
    sim.runUntil(60e6);
    const { events } = sim.drainEvents();
    const routed = events.filter((e) => e.type === 'routed');
    expect(routed.every((e) => e.type === 'routed' && e.worker !== 0)).toBe(true);
  });
});
