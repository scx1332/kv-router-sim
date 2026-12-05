import { describe, expect, it } from 'vitest';
import type { CandidateScore, MetricsPoint, Pcts, RoutedEvent } from '../api/types';
import { decisionMargin, termNames, termsAreAdditive } from './explain';
import { computeKpis, series } from './kpi';

const P = (count: number, p50: number, p95: number): Pcts => ({ count, mean: p50, p50, p95, p99: p95, max: p95 });

function pt(seq: number, o: Partial<MetricsPoint> = {}): MetricsPoint {
  return {
    seq,
    t_us: seq * 1e6,
    arrivals: 2,
    completions: 1,
    failures: 0,
    in_flight: 3,
    queued: 1,
    output_tps: 100,
    prefill_tps: 500,
    cache_hit_ratio: 0.5,
    ttft_ms: P(1, 100, 200),
    itl_ms: P(10, 20, 40),
    e2e_ms: P(1, 1000, 2000),
    sla_ok_ratio: 1,
    kv_transfer_bytes: 0,
    workers: [],
    ...o,
  };
}

describe('kpis', () => {
  it('averages rates over the window of 1 s points', () => {
    const k = computeKpis(
      Array.from({ length: 30 }, (_, i) => pt(i)),
      1e6,
      10,
    );
    expect(k.points).toBe(10);
    expect(k.windowS).toBe(10);
    expect(k.arrivalsPerS).toBe(2);
    expect(k.completionsPerS).toBe(1);
    expect(k.outputTps).toBe(100);
    expect(k.cacheHit).toBe(0.5);
  });

  it('weights percentiles by sample count and skips empty intervals', () => {
    const k = computeKpis([pt(0, { ttft_ms: P(3, 100, 300) }), pt(1, { ttft_ms: P(1, 200, 400) }), pt(2, { ttft_ms: P(0, 9999, 9999) })], 1e6, 10);
    expect(k.ttftP50).toBeCloseTo(125);
    expect(k.ttftP95).toBeCloseTo(325);
    expect(k.ttftSamples).toBe(4);
  });

  it('weights SLA by completions and tolerates missing ratios', () => {
    const k = computeKpis([pt(0, { completions: 3, sla_ok_ratio: 1 }), pt(1, { completions: 1, sla_ok_ratio: 0 }), pt(2, { cache_hit_ratio: null, sla_ok_ratio: null })], 1e6, 10);
    expect(k.slaOk).toBeCloseTo(0.75);
    expect(k.cacheHit).toBe(0.5);
  });

  it('returns nulls without data', () => {
    const k = computeKpis([], 1e6);
    expect(k.ttftP50).toBeNull();
    expect(k.outputTps).toBeNull();
    expect(k.completionsPerS).toBeNull();
    expect(series([pt(0), pt(1), pt(2)], 2, (p) => p.seq)).toEqual([1, 2]);
  });
});

describe('explain arithmetic', () => {
  const c = (worker: number, cost: number, terms: [string, number][], overlap = 0): CandidateScore => ({
    worker,
    overlap_blocks: overlap,
    cost,
    terms: terms.map(([name, value]) => ({ name, value })),
  });

  it('collects term names in first-seen order', () => {
    expect(termNames([c(0, 1, [['a', 1]]), c(1, 3, [['b', 1], ['a', 2]])])).toEqual(['a', 'b']);
  });

  it('detects whether terms add up to the cost', () => {
    expect(termsAreAdditive([c(0, 3, [['a', 1], ['b', 2]])])).toBe(true);
    expect(termsAreAdditive([c(0, 3.5, [['a', 1], ['b', 2]])])).toBe(false);
    expect(termsAreAdditive([c(0, 0, [])])).toBe(false);
    expect(termsAreAdditive([])).toBe(false);
  });

  it('computes the margin to the next-best candidate', () => {
    const ev: RoutedEvent = {
      type: 'routed',
      at_us: 0,
      request: 1,
      stage: 'prefill',
      worker: 1,
      explain: { policy: 'kv', candidates: [c(0, 5, []), c(1, 2, []), c(2, 4, [])] },
    };
    expect(decisionMargin(ev)).toBe(2);
    expect(decisionMargin({ ...ev, worker: null })).toBeNull();
    expect(decisionMargin({ ...ev, explain: null })).toBeNull();
  });
});
