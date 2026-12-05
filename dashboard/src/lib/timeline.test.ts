import { describe, expect, it } from 'vitest';
import type { RequestBrief, Timeline } from '../api/types';
import { liveTimeline, timelineSegments, totalsByKind } from './timeline';

const base: Timeline = {
  arrival_us: 1000,
  encode_start_us: null,
  encode_end_us: null,
  prefill_enqueue_us: null,
  prefill_start_us: null,
  prefill_end_us: null,
  decode_enqueue_us: null,
  transfer_start_us: null,
  transfer_end_us: null,
  first_token_us: null,
  finish_us: null,
};

function contiguous(segs: { start: number; end: number }[]) {
  for (let i = 1; i < segs.length; i++) expect(segs[i].start).toBe(segs[i - 1].end);
}

describe('stage timeline', () => {
  it('aggregated request: dispatch, queue, prefill, first token, stream', () => {
    const t = timelineSegments({
      ...base,
      prefill_enqueue_us: 1100,
      prefill_start_us: 1500,
      prefill_end_us: 5000,
      first_token_us: 5200,
      finish_us: 9000,
    });
    expect(t.segments.map((s) => s.kind)).toEqual(['net', 'wait', 'prefill', 'net', 'decode']);
    contiguous(t.segments);
    expect(t.start).toBe(1000);
    expect(t.end).toBe(9000);
    expect(t.ttftAt).toBe(5200);
  });

  it('disaggregated request includes the KV transfer', () => {
    const t = timelineSegments({
      ...base,
      prefill_enqueue_us: 1100,
      prefill_start_us: 1200,
      prefill_end_us: 3000,
      decode_enqueue_us: 3100,
      transfer_start_us: 3300,
      transfer_end_us: 4300,
      first_token_us: 4500,
      finish_us: 8000,
    });
    expect(t.segments.map((s) => s.key)).toEqual(['dispatch', 'prefill_wait', 'prefill', 'handoff', 'decode_wait', 'kv', 'first', 'stream']);
    const kv = t.segments.find((s) => s.kind === 'kv')!;
    expect(kv.end - kv.start).toBe(1000);
    contiguous(t.segments);
  });

  it('VLM request starts with encode and an embedding transfer', () => {
    const t = timelineSegments({
      ...base,
      encode_start_us: 1300,
      encode_end_us: 2000,
      prefill_enqueue_us: 2100,
      prefill_start_us: 2100,
      prefill_end_us: 3000,
      first_token_us: 3100,
      finish_us: 4000,
    });
    expect(t.segments.slice(0, 3).map((s) => s.kind)).toEqual(['wait', 'encode', 'embedding']);
  });

  it('failed request ends with a failure segment, out-of-order stamps are clamped', () => {
    const t = timelineSegments({ ...base, prefill_enqueue_us: 1100, prefill_start_us: 900, finish_us: 2000 }, true);
    expect(t.segments[t.segments.length - 1].kind).toBe('fail');
    for (const s of t.segments) expect(s.end).toBeGreaterThanOrEqual(s.start);
    contiguous(t.segments);
  });

  it('in-flight requests show earlier stages + the current phase', () => {
    const b = { arrival_us: 1000, phase: 'decoding', phase_since_us: 4000, first_token_us: 4200 } as RequestBrief;
    const t = liveTimeline(b, 6000);
    expect(t.inFlight).toBe(true);
    expect(t.segments.map((s) => s.kind)).toEqual(['past', 'decode']);
    expect(t.end).toBe(6000);
  });

  it('totals by kind sum the segments', () => {
    const t = timelineSegments({ ...base, prefill_enqueue_us: 1100, prefill_start_us: 1500, prefill_end_us: 5000, first_token_us: 5200, finish_us: 9000 });
    const tot = totalsByKind(t);
    const sum = tot.reduce((a, x) => a + x.us, 0);
    expect(sum).toBe(t.end - t.start);
    expect(tot.find((x) => x.kind === 'prefill')!.us).toBe(3500);
  });
});
