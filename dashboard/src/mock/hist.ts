// Log-bucketed histogram (about ±2% resolution) for latency percentiles in
// the demo simulation; O(1) insert, exact count / mean / max.

import type { Pcts } from '../api/types';

const MIN = 0.001; // ms
const RATIO = 1.04;
const LOG_R = Math.log(RATIO);
const N = 560; // covers 1 µs .. ~4e6 ms

export class Hist {
  private b = new Float64Array(N);
  count = 0;
  sum = 0;
  max = 0;

  add(vMs: number, weight = 1) {
    if (!(weight > 0)) return;
    const idx = vMs <= MIN ? 0 : Math.min(N - 1, Math.floor(Math.log(vMs / MIN) / LOG_R));
    this.b[idx] += weight;
    this.count += weight;
    this.sum += vMs * weight;
    if (vMs > this.max) this.max = vMs;
  }

  quantile(q: number): number {
    if (this.count === 0) return 0;
    const target = q * this.count;
    let acc = 0;
    for (let i = 0; i < N; i++) {
      acc += this.b[i];
      if (acc >= target) return Math.min(this.max, MIN * Math.pow(RATIO, i + 0.5));
    }
    return this.max;
  }

  pcts(): Pcts {
    if (this.count === 0) return { count: 0, mean: 0, p50: 0, p95: 0, p99: 0, max: 0 };
    return {
      count: Math.round(this.count),
      mean: this.sum / this.count,
      p50: this.quantile(0.5),
      p95: this.quantile(0.95),
      p99: this.quantile(0.99),
      max: this.max,
    };
  }

  reset() {
    this.b.fill(0);
    this.count = 0;
    this.sum = 0;
    this.max = 0;
  }
}
