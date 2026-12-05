// Headline numbers over a short rolling window of MetricsPoints.
//
// Rates are exact window averages. Percentiles cannot be merged exactly from
// per-interval summaries, so latency tiles show the sample-count-weighted mean
// of the per-interval percentiles (labelled as such in the UI); exact
// whole-run percentiles come from the run summary.

import type { MetricsPoint, Pcts } from '../api/types';

export interface Kpis {
  windowS: number;
  points: number;
  ttftP50: number | null;
  ttftP95: number | null;
  itlP50: number | null;
  itlP95: number | null;
  e2eP50: number | null;
  outputTps: number | null;
  prefillTps: number | null;
  completionsPerS: number | null;
  arrivalsPerS: number | null;
  cacheHit: number | null;
  slaOk: number | null;
  ttftSamples: number;
}

function weighted(pts: readonly MetricsPoint[], pick: (p: MetricsPoint) => Pcts, field: 'p50' | 'p95'): number | null {
  let w = 0;
  let s = 0;
  for (const p of pts) {
    const v = pick(p);
    if (!v || v.count <= 0) continue;
    w += v.count;
    s += v[field] * v.count;
  }
  return w > 0 ? s / w : null;
}

export function computeKpis(metrics: readonly MetricsPoint[], intervalUs: number, windowS = 10): Kpis {
  const n = Math.max(1, Math.round((windowS * 1e6) / Math.max(1, intervalUs)));
  const pts = metrics.slice(-n);
  const ivS = intervalUs / 1e6;
  const span = pts.length * ivS;
  const sum = (f: (p: MetricsPoint) => number) => pts.reduce((a, p) => a + f(p), 0);
  let hitW = 0;
  let hitS = 0;
  for (const p of pts) {
    if (p.cache_hit_ratio === null || p.cache_hit_ratio === undefined) continue;
    hitW += 1;
    hitS += p.cache_hit_ratio;
  }
  let slaW = 0;
  let slaS = 0;
  for (const p of pts) {
    if (p.sla_ok_ratio === null || p.sla_ok_ratio === undefined || p.completions <= 0) continue;
    slaW += p.completions;
    slaS += p.sla_ok_ratio * p.completions;
  }
  return {
    windowS: span,
    points: pts.length,
    ttftP50: weighted(pts, (p) => p.ttft_ms, 'p50'),
    ttftP95: weighted(pts, (p) => p.ttft_ms, 'p95'),
    itlP50: weighted(pts, (p) => p.itl_ms, 'p50'),
    itlP95: weighted(pts, (p) => p.itl_ms, 'p95'),
    e2eP50: weighted(pts, (p) => p.e2e_ms, 'p50'),
    outputTps: pts.length ? sum((p) => p.output_tps) / pts.length : null,
    prefillTps: pts.length ? sum((p) => p.prefill_tps) / pts.length : null,
    completionsPerS: span > 0 ? sum((p) => p.completions) / span : null,
    arrivalsPerS: span > 0 ? sum((p) => p.arrivals) / span : null,
    cacheHit: hitW > 0 ? hitS / hitW : null,
    slaOk: slaW > 0 ? slaS / slaW : null,
    ttftSamples: sum((p) => p.ttft_ms?.count ?? 0),
  };
}

/** Last `n` values of a metric for a sparkline (nulls kept as gaps). */
export function series(metrics: readonly MetricsPoint[], n: number, f: (p: MetricsPoint) => number | null): (number | null)[] {
  return metrics.slice(-n).map(f);
}
