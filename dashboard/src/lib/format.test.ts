import { describe, expect, it } from 'vitest';
import * as f from './format';

describe('format', () => {
  it('handles missing values everywhere', () => {
    for (const fn of [f.num, f.int, f.compact, f.ms, f.us, f.pct, f.bytes, f.gbps, f.speed, f.tokens, f.signed]) {
      expect(fn(null)).toBe('—');
      expect(fn(undefined)).toBe('—');
      expect(fn(Number.NaN)).toBe('—');
      expect(fn(Number.POSITIVE_INFINITY)).toBe('—');
    }
    expect(f.simClock(null)).toBe('—');
  });

  it('num keeps significant digits', () => {
    expect(f.num(0)).toBe('0');
    expect(f.num(3.14159)).toBe('3.14');
    expect(f.num(0.012345, 2)).toBe('0.012');
    expect(f.num(12345)).toBe('12,345');
    expect(f.num(-2.5)).toBe('-2.5');
  });

  it('compact counts', () => {
    expect(f.compact(950)).toBe('950');
    expect(f.compact(9500)).toBe('9.5K');
    expect(f.compact(12_345)).toBe('12.3K');
    expect(f.compact(1_250_000)).toBe('1.3M');
    expect(f.compact(3e9)).toBe('3B');
  });

  it('durations pick a human unit', () => {
    expect(f.ms(0)).toBe('0 ms');
    expect(f.ms(0.42)).toBe('420 µs');
    expect(f.ms(12.34)).toBe('12.3 ms');
    expect(f.ms(412)).toBe('412 ms');
    expect(f.ms(1240)).toBe('1.24 s');
    expect(f.ms(125_000)).toBe('2 m 05 s');
    expect(f.us(1500)).toBe('1.5 ms');
    expect(f.us(80)).toBe('80 µs');
  });

  it('simulated clock', () => {
    expect(f.simClock(0)).toBe('0:00.0');
    expect(f.simClock(7_300_000)).toBe('0:07.3');
    expect(f.simClock(724_000_000)).toBe('12:04.0');
    expect(f.simClock(3_723_000_000)).toBe('1:02:03');
    expect(f.simClock(1_234_567, 3)).toBe('0:01.235');
    expect(f.simClock(-5)).toBe('0:00.0');
  });

  it('axis ticks', () => {
    expect(f.simTick(0)).toBe('0s');
    expect(f.simTick(45)).toBe('45s');
    expect(f.simTick(120)).toBe('2m');
    expect(f.simTick(150)).toBe('2m30');
    expect(f.simTick(3900)).toBe('1h05');
  });

  it('percentages avoid misleading 0% / 100%', () => {
    expect(f.pct(0)).toBe('0%');
    expect(f.pct(0.004)).toBe('<1%');
    expect(f.pct(0.995)).toBe('>99%');
    expect(f.pct(1)).toBe('100%');
    expect(f.pct(0.1234, 1)).toBe('12.3%');
  });

  it('bytes, bandwidth, speed, signed', () => {
    expect(f.bytes(512)).toBe('512 B');
    expect(f.bytes(1_500_000)).toBe('1.5 MB');
    expect(f.bytes(2.5e9)).toBe('2.5 GB');
    expect(f.gbps(0.5)).toBe('500 Mb/s');
    expect(f.gbps(25)).toBe('25 Gb/s');
    expect(f.speed(0)).toBe('max');
    expect(f.speed(0.25)).toBe('0.25×');
    expect(f.speed(100)).toBe('100×');
    expect(f.signed(0)).toBe('±0');
    expect(f.signed(1.5)).toBe('+1.5');
    expect(f.signed(-3)).toBe('−3');
    expect(f.rate(1240, 'tok')).toBe('1.2K tok/s');
    expect(f.reqId(42)).toBe('r42');
  });
});
