// Seeded randomness for the demo simulation (deterministic per seed).

import type { Arrival, Dist } from '../api/types';

export class Rng {
  private s: number;
  constructor(seed: number) {
    this.s = (seed >>> 0) ^ 0x9e3779b9;
    if (this.s === 0) this.s = 0x1234567;
  }
  /** mulberry32: uniform in [0, 1). */
  next(): number {
    let t = (this.s = (this.s + 0x6d2b79f5) >>> 0);
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  }
  int(n: number): number {
    return Math.floor(this.next() * n);
  }
  exp(mean: number): number {
    return -Math.log(1 - this.next()) * mean;
  }
  normal(): number {
    const u = Math.max(1e-12, this.next());
    const v = this.next();
    return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * v);
  }
  pick<T>(xs: readonly T[]): T {
    return xs[this.int(xs.length)];
  }
}

export function sampleDist(rng: Rng, d: Dist): number {
  switch (d.dist) {
    case 'fixed':
      return d.value;
    case 'uniform':
      return d.min + rng.next() * (d.max - d.min);
    case 'exponential':
      return rng.exp(d.mean);
    case 'log_normal': {
      let x = d.median * Math.exp(d.sigma * rng.normal());
      if (d.min != null) x = Math.max(d.min, x);
      if (d.max != null) x = Math.min(d.max, x);
      return x;
    }
  }
}

/** Zipf(s) over ranks 0..count-1 via a precomputed CDF. */
export class Zipf {
  private cdf: Float64Array;
  constructor(count: number, s: number) {
    const n = Math.max(1, count);
    this.cdf = new Float64Array(n);
    let acc = 0;
    for (let k = 0; k < n; k++) {
      acc += 1 / Math.pow(k + 1, s);
      this.cdf[k] = acc;
    }
    for (let k = 0; k < n; k++) this.cdf[k] /= acc;
  }
  sample(rng: Rng): number {
    const u = rng.next();
    let lo = 0;
    let hi = this.cdf.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.cdf[mid] < u) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }
}

/** Instantaneous session arrival rate (sessions/s) at simulated second t. */
export function arrivalRate(a: Arrival, tS: number): number {
  switch (a.kind) {
    case 'poisson':
    case 'constant':
      return a.rate;
    case 'ramp':
      return tS >= a.over_s ? a.to : a.from + ((a.to - a.from) * tS) / Math.max(1e-9, a.over_s);
    case 'bursty': {
      // As lab-sim: each period starts calm and ends with the burst.
      const phase = a.period_s > 0 ? (tS / a.period_s) % 1 : 0;
      return phase >= 1 - a.duty ? a.burst : a.base;
    }
    case 'steps': {
      let r = 0;
      for (const st of a.steps) if (tS >= st.at_s) r = st.rate;
      return r;
    }
  }
}

/** 64-bit-looking hex hash of a string (two independent 32-bit lanes). */
export function hex16(str: string): string {
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let i = 0; i < str.length; i++) {
    const ch = str.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (h2 >>> 0).toString(16).padStart(8, '0') + (h1 >>> 0).toString(16).padStart(8, '0');
}
