// Where did a request's time go? Turns the `Timeline` timestamps of a
// finished request (or the phase of an in-flight one) into labelled segments.

import type { RequestBrief, RequestRecord, Timeline } from '../api/types';
import { PHASES, type SegKind } from './semantics';

export interface Segment {
  key: string;
  label: string;
  kind: SegKind;
  start: number;
  end: number;
}

export interface StageTimeline {
  start: number;
  end: number;
  segments: Segment[];
  /** First token at the gateway, if it happened. */
  ttftAt: number | null;
  inFlight: boolean;
}

type Mark = [key: string, t: number | null, kind: SegKind, label: string];

export function timelineSegments(tl: Timeline, failed = false): StageTimeline {
  const encoded = tl.encode_end_us !== null;
  // The engine skips images already in the encoder's embedding cache; when all
  // of them were, the encode step takes no time at all.
  const encodeFree = encoded && tl.encode_start_us !== null && tl.encode_end_us === tl.encode_start_us;
  const handedOff = tl.decode_enqueue_us !== null || tl.transfer_start_us !== null;
  const marks: Mark[] = [
    ['encode_wait', tl.encode_start_us, 'wait', 'Image upload + encode queue'],
    ['encode', tl.encode_end_us, 'encode', encodeFree ? 'Encode (images already in its embedding cache)' : 'Encode'],
    [
      'dispatch',
      tl.prefill_enqueue_us,
      encoded ? 'embedding' : 'net',
      encoded ? 'Embedding transfer → prefill worker' : 'Dispatch gateway → prefill worker',
    ],
    ['prefill_wait', tl.prefill_start_us, 'wait', 'Prefill queue'],
    ['prefill', tl.prefill_end_us, 'prefill', 'Prefill'],
    ['handoff', tl.decode_enqueue_us, 'net', 'Route decode + hand-off'],
    ['decode_wait', tl.transfer_start_us, 'wait', 'Decode queue'],
    ['kv', tl.transfer_end_us, 'kv', 'KV transfer'],
    [
      'first',
      tl.first_token_us,
      handedOff ? 'decode' : 'net',
      handedOff ? 'First decode step + token → gateway' : 'First token → gateway',
    ],
  ];
  const segments: Segment[] = [];
  let prev = tl.arrival_us;
  for (const [key, t, kind, label] of marks) {
    if (t === null || t === undefined) continue;
    const end = Math.max(prev, t);
    segments.push({ key, label, kind, start: prev, end });
    prev = end;
  }
  const finish = tl.finish_us;
  if (finish !== null && finish !== undefined && finish >= prev) {
    if (failed) segments.push({ key: 'fail', label: 'Until failure', kind: 'fail', start: prev, end: finish });
    else if (tl.first_token_us !== null) segments.push({ key: 'stream', label: 'Decode (streaming)', kind: 'decode', start: prev, end: finish });
    else segments.push({ key: 'rest', label: 'Remaining', kind: 'wait', start: prev, end: finish });
    prev = finish;
  }
  return { start: tl.arrival_us, end: prev, segments, ttftAt: tl.first_token_us, inFlight: false };
}

export function recordTimeline(r: RequestRecord): StageTimeline {
  return timelineSegments(r.timeline, r.status !== 'completed');
}

/** In-flight requests only expose their current phase: show "earlier" + "now". */
export function liveTimeline(b: RequestBrief, nowUs: number): StageTimeline {
  const meta = PHASES[b.phase];
  const since = Math.min(Math.max(b.phase_since_us, b.arrival_us), nowUs);
  const segments: Segment[] = [];
  if (since > b.arrival_us) segments.push({ key: 'past', label: 'Earlier stages', kind: 'past', start: b.arrival_us, end: since });
  segments.push({ key: 'now', label: `${meta.label} (now)`, kind: meta.seg, start: since, end: Math.max(since, nowUs) });
  return { start: b.arrival_us, end: Math.max(since, nowUs), segments, ttftAt: b.first_token_us, inFlight: true };
}

/** Sum segment durations by label, keeping first-seen order. */
export function totalsByKind(t: StageTimeline): { kind: SegKind; label: string; us: number }[] {
  return t.segments.map((s) => ({ kind: s.kind, label: s.label, us: s.end - s.start }));
}
