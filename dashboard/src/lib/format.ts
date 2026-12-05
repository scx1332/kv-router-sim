// Human formatting for every number the dashboard shows. Units follow the
// wire contract: *_us = microseconds, *_ms = milliseconds, *_s = seconds,
// bandwidth in Gbit/s, sizes in bytes.

const DASH = '—';

function finite(x: number | null | undefined): x is number {
  return typeof x === 'number' && Number.isFinite(x);
}

/** Up to `sig` significant digits, no trailing zeros noise for big values. */
export function num(x: number | null | undefined, sig = 3): string {
  if (!finite(x)) return DASH;
  if (x === 0) return '0';
  const a = Math.abs(x);
  if (a >= 10 ** sig) return Math.round(x).toLocaleString('en-US');
  const s = Number(x.toPrecision(sig));
  return s.toLocaleString('en-US', { maximumFractionDigits: 6 });
}

/** Integer with thousands separators. */
export function int(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  return Math.round(x).toLocaleString('en-US');
}

/** Compact count: 950, 9.5K, 12K, 1.2M. */
export function compact(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  const a = Math.abs(x);
  if (a < 1000) return num(x, 3);
  if (a < 1e6) return `${num(x / 1e3, a < 1e4 ? 2 : 3)}K`;
  if (a < 1e9) return `${num(x / 1e6, a < 1e7 ? 2 : 3)}M`;
  return `${num(x / 1e9, 3)}B`;
}

/** A duration given in milliseconds: 0.42 ms, 12.3 ms, 412 ms, 1.24 s, 2 m 05 s. */
export function ms(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  const a = Math.abs(x);
  if (a === 0) return '0 ms';
  if (a < 1) return `${num(x * 1000, 3)} µs`;
  if (a < 1000) return `${num(x, 3)} ms`;
  if (a < 60_000) return `${num(x / 1000, 3)} s`;
  const totalS = Math.round(a / 1000);
  const m = Math.floor(totalS / 60);
  const s = totalS % 60;
  return `${x < 0 ? '-' : ''}${m} m ${String(s).padStart(2, '0')} s`;
}

/** A duration given in microseconds. */
export function us(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  return ms(x / 1000);
}

/** Simulated clock: 0:07.3, 12:04.0, 1:02:03. */
export function simClock(tUs: number | null | undefined, decimals = 1): string {
  if (!finite(tUs)) return DASH;
  const totalS = Math.max(0, tUs) / 1e6;
  const h = Math.floor(totalS / 3600);
  const m = Math.floor((totalS % 3600) / 60);
  const s = totalS - h * 3600 - m * 60;
  const sStr = s.toFixed(decimals).padStart(decimals > 0 ? 3 + decimals : 2, '0');
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${sStr.split('.')[0].padStart(2, '0')}`;
  return `${m}:${sStr}`;
}

/** Short axis tick for simulated time in seconds: 0s, 45s, 2m, 2m30s, 1h05m. */
export function simTick(tS: number): string {
  if (!Number.isFinite(tS)) return '';
  const t = Math.round(tS);
  if (Math.abs(t) < 60) return `${t}s`;
  if (Math.abs(t) < 3600) {
    const m = Math.floor(t / 60);
    const s = t % 60;
    return s === 0 ? `${m}m` : `${m}m${String(s).padStart(2, '0')}`;
  }
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  return `${h}h${String(m).padStart(2, '0')}`;
}

/** Ratio 0..1 as a percentage. */
export function pct(x: number | null | undefined, decimals = 0): string {
  if (!finite(x)) return DASH;
  const v = x * 100;
  if (decimals === 0 && v > 0 && v < 1) return '<1%';
  if (decimals === 0 && v < 100 && v > 99) return '>99%';
  return `${v.toFixed(decimals)}%`;
}

/** Bytes, decimal units (network & VRAM are quoted in powers of ten). */
export function bytes(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  const a = Math.abs(x);
  if (a < 1e3) return `${Math.round(x)} B`;
  if (a < 1e6) return `${num(x / 1e3, 3)} kB`;
  if (a < 1e9) return `${num(x / 1e6, 3)} MB`;
  if (a < 1e12) return `${num(x / 1e9, 3)} GB`;
  return `${num(x / 1e12, 3)} TB`;
}

/** Link bandwidth given in Gbit/s. */
export function gbps(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  if (x < 1) return `${num(x * 1000, 3)} Mb/s`;
  return `${num(x, 3)} Gb/s`;
}

/** Rate per second with a unit word: "1,240 tok/s". */
export function rate(x: number | null | undefined, unit: string): string {
  if (!finite(x)) return DASH;
  return `${compact(x)} ${unit}/s`;
}

/** Simulation speed multiplier: 0.5×, 10×, 120×; 0 means "max". */
export function speed(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  if (x === 0) return 'max';
  return `${num(x, x < 10 ? 2 : 3)}×`;
}

export function tokens(x: number | null | undefined): string {
  if (!finite(x)) return DASH;
  return `${compact(x)} tok`;
}

/** Signed delta, e.g. "+12.5" / "−3". */
export function signed(x: number | null | undefined, sig = 3): string {
  if (!finite(x)) return DASH;
  if (x === 0) return '±0';
  return `${x > 0 ? '+' : '−'}${num(Math.abs(x), sig)}`;
}

export function reqId(id: number): string {
  return `r${id}`;
}

export const dash = DASH;
