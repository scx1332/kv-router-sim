import { describe, expect, it } from 'vitest';
import { costUnit, fmtVal, knobsIn, parseNote, termLabel, termUnit } from './explain';
import { termColors, termFamily } from './semantics';

// Notes and term names as the real routerlab server sends them.
const KV_AGG =
  'prefill · no dedicated prefill workers: aggregated/decode workers prefill locally · cost = prefill_load_scale*max(0, active_prefill_blocks + incoming_prompt_blocks - overlap_score_credit*overlap_blocks) + active_decode_blocks + incoming_active_blocks + decode_active_request_weight*active_requests · lowest cost wins (3-way tie broken at random)';
const KV_PLUS_DECODE =
  "decode · decode-capable workers (KV will be transferred from the prefill worker) · cost in estimated seconds on each card: prefill blocks at its prefill_tps + the answer's decode time at its decode_tps in the batch it would join + time to copy the missing KV from the prefill worker · softmax sample at router_temperature 0.5";
const KV_TERMS = ['active_prefill_blocks', 'incoming_prompt_blocks', 'overlap_credit', 'prefill_clamp', 'active_decode_blocks', 'incoming_active_blocks', 'active_request_blocks'];

describe('router notes', () => {
  it('splits a kv note into scope, formula and rule', () => {
    const n = parseNote(KV_AGG);
    expect(n.scope).toEqual(['prefill', 'no dedicated prefill workers: aggregated/decode workers prefill locally']);
    expect(n.formula?.startsWith('cost = prefill_load_scale*max(0,')).toBe(true);
    expect(n.rule).toEqual(['lowest cost wins (3-way tie broken at random)']);
  });

  it('treats "cost in estimated seconds" as the formula and simple notes as scope + rule', () => {
    expect(parseNote(KV_PLUS_DECODE).formula?.startsWith('cost in estimated seconds')).toBe(true);
    expect(parseNote(KV_PLUS_DECODE).rule).toEqual(['softmax sample at router_temperature 0.5']);
    const rr = parseNote('encode workers · next in rotation');
    expect(rr).toEqual({ scope: ['encode workers'], formula: null, rule: ['next in rotation'] });
    expect(parseNote(null)).toEqual({ scope: [], formula: null, rule: [] });
  });

  it('finds the knobs a note mentions, in order of appearance, as whole words', () => {
    const params = { overlap_score_credit: 1, prefill_load_scale: 2, decode_active_request_weight: 0, router_temperature: 0, ttl_secs: 120 };
    expect(knobsIn(parseNote(KV_AGG).formula, params).map(([k]) => k)).toEqual(['prefill_load_scale', 'overlap_score_credit', 'decode_active_request_weight']);
    expect(knobsIn('softmax sample at router_temperature 0.5', params)).toEqual([['router_temperature', 0]]);
    expect(knobsIn('x', null)).toEqual([]);
  });
});

describe('cost terms', () => {
  it('reads units from name suffixes', () => {
    expect(termUnit('incoming_prompt_blocks')).toBe('blocks');
    expect(termUnit('kv_transfer_s')).toBe('s');
    expect(termUnit('cached_images')).toBe('images');
    expect(termUnit('turns_until_due')).toBe('');
    expect(costUnit(KV_TERMS)).toBe('blocks');
    expect(costUnit(['active_prefill_s', 'incoming_prompt_s', 'overlap_credit_s', 'prefill_clamp_s', 'decode_s'])).toBe('s');
    expect(termLabel('incoming_prompt_blocks')).toBe('incoming prompt');
    expect(termLabel('overlap_credit_s')).toBe('overlap credit');
  });

  it('formats seconds as durations and negatives with a minus sign', () => {
    expect(fmtVal(-13, 'blocks')).toBe('−13');
    expect(fmtVal(0.0416, 's')).toMatch(/^41\.6\s?ms$/);
    expect(fmtVal(null, 's')).toBe('—');
  });

  it('colours terms by what they measure', () => {
    expect(termFamily('active_prefill_blocks')).toBe('prefill');
    expect(termFamily('incoming_prompt_s')).toBe('prefill');
    expect(termFamily('overlap_credit')).toBe('cache');
    expect(termFamily('cached_images_s')).toBe('cache');
    expect(termFamily('prefill_clamp')).toBe('clamp');
    expect(termFamily('incoming_active_blocks')).toBe('decode');
    expect(termFamily('active_request_blocks')).toBe('decode');
    expect(termFamily('decode_s')).toBe('decode');
    expect(termFamily('kv_transfer_s')).toBe('kv');
    expect(termFamily('active_encode_images')).toBe('encode');
    expect(termFamily('incoming_images')).toBe('encode');
    expect(termFamily('turns_until_due')).toBe('other');
    const c = termColors(KV_TERMS);
    expect(new Set(c.values()).size).toBe(KV_TERMS.length);
    expect(c.get('active_prefill_blocks')).toBe('var(--c-prefill)');
  });
});
