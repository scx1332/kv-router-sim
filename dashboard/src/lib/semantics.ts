// One meaning, one colour, everywhere: request phases, timeline segments,
// transfer kinds and worker roles map to the CSS custom properties defined in
// styles.css (validated with the dataviz palette checker, dark and light).
//
//   encode / image upload   violet      prefill      blue
//   embedding transfer      magenta     KV transfer  amber
//   decode                  aqua        waiting      neutral grey
//   network / dispatch      light grey  cached KV    slate

import type { RequestPhase, Stage, TransferKind, WorkerRole } from '../api/types';

export type SegKind = 'wait' | 'net' | 'encode' | 'embedding' | 'prefill' | 'kv' | 'decode' | 'fail' | 'past';

export const SEG_VAR: Record<SegKind, string> = {
  wait: 'var(--c-wait)',
  net: 'var(--c-net)',
  encode: 'var(--c-encode)',
  embedding: 'var(--c-embed)',
  prefill: 'var(--c-prefill)',
  kv: 'var(--c-kv)',
  decode: 'var(--c-decode)',
  fail: 'var(--critical)',
  past: 'var(--c-past)',
};

export interface PhaseMeta {
  label: string;
  short: string;
  /** Colour of the work this phase does or waits for. */
  stageVar: string;
  /** Waiting phases draw hollow/grey; working phases draw solid. */
  queued: boolean;
  seg: SegKind;
  help: string;
}

export const PHASES: Record<RequestPhase, PhaseMeta> = {
  encode_queued: {
    label: 'Encode queued',
    short: 'enc-q',
    stageVar: 'var(--c-encode)',
    queued: true,
    seg: 'wait',
    help: 'Images travelling to, or waiting at, the encode worker.',
  },
  encoding: {
    label: 'Encoding',
    short: 'enc',
    stageVar: 'var(--c-encode)',
    queued: false,
    seg: 'encode',
    help: 'The vision encoder turns the images into embeddings (images in its embedding cache are free).',
  },
  embedding_transfer: {
    label: 'Embedding transfer',
    short: 'emb',
    stageVar: 'var(--c-embed)',
    queued: false,
    seg: 'embedding',
    help: 'Embeddings travelling encode worker → prefill worker.',
  },
  prefill_queued: {
    label: 'Prefill queued',
    short: 'pre-q',
    stageVar: 'var(--c-prefill)',
    queued: true,
    seg: 'wait',
    help: 'Waiting at the prefill worker for a batch slot / KV memory.',
  },
  prefilling: {
    label: 'Prefilling',
    short: 'pre',
    stageVar: 'var(--c-prefill)',
    queued: false,
    seg: 'prefill',
    help: 'Computing the KV cache of the prompt tokens that were not already cached.',
  },
  decode_queued: {
    label: 'Decode queued',
    short: 'dec-q',
    stageVar: 'var(--c-decode)',
    queued: true,
    seg: 'wait',
    help: 'Waiting at the decode worker for a batch slot / KV memory (disaggregated only).',
  },
  kv_transfer: {
    label: 'KV transfer',
    short: 'kv',
    stageVar: 'var(--c-kv)',
    queued: false,
    seg: 'kv',
    help: 'KV cache travelling prefill worker → decode worker; the sequence already holds its decode batch slot.',
  },
  decoding: {
    label: 'Decoding',
    short: 'dec',
    stageVar: 'var(--c-decode)',
    queued: false,
    seg: 'decode',
    help: 'Generating output tokens, one per engine step.',
  },
};

export const PHASE_ORDER: RequestPhase[] = [
  'encode_queued',
  'encoding',
  'embedding_transfer',
  'prefill_queued',
  'prefilling',
  'decode_queued',
  'kv_transfer',
  'decoding',
];

export const TRANSFER: Record<TransferKind, { label: string; var: string; help: string }> = {
  image: { label: 'Image upload', var: 'var(--c-encode)', help: 'Raw images, gateway → encode worker.' },
  embedding: { label: 'Embeddings', var: 'var(--c-embed)', help: 'Image embeddings, encode worker → prefill worker.' },
  kv: { label: 'KV cache', var: 'var(--c-kv)', help: 'Prompt KV blocks the decode worker lacks, prefill worker → decode worker.' },
};

export const STAGE: Record<Stage, { label: string; var: string }> = {
  encode: { label: 'Encode', var: 'var(--c-encode)' },
  prefill: { label: 'Prefill', var: 'var(--c-prefill)' },
  decode: { label: 'Decode', var: 'var(--c-decode)' },
};

export const ROLE: Record<WorkerRole, { label: string; short: string; vars: string[]; help: string }> = {
  aggregated: {
    label: 'Aggregated',
    short: 'AGG',
    vars: ['var(--c-prefill)', 'var(--c-decode)'],
    help: 'Prefill + decode on the same card.',
  },
  prefill: { label: 'Prefill', short: 'PRE', vars: ['var(--c-prefill)'], help: 'Computes the prompt KV cache, then hands it off.' },
  decode: {
    label: 'Decode',
    short: 'DEC',
    vars: ['var(--c-decode)'],
    help: 'Generates tokens from KV received from a prefill worker (can also prefill locally).',
  },
  encode: { label: 'Encode', short: 'ENC', vars: ['var(--c-encode)'], help: 'Vision encoder only: images → embeddings.' },
};

export type TermFamily = 'prefill' | 'decode' | 'cache' | 'kv' | 'encode' | 'clamp' | 'other';

/**
 * What a router cost term measures, from its name. Covers the names the
 * routerlab routers emit (kv: active_prefill_blocks, incoming_prompt_blocks,
 * overlap_credit, prefill_clamp, active_decode_blocks, incoming_active_blocks,
 * active_request_blocks; kv-plus: the same in seconds plus decode_s and
 * kv_transfer_s; encode: active_encode_images, incoming_images,
 * cached_images) and falls back to neutral for anything else
 * (turns_until_due, active_requests, eligible_rank, ...).
 */
export function termFamily(name: string): TermFamily {
  const n = name.toLowerCase();
  if (n.includes('clamp')) return 'clamp';
  if (n.includes('overlap') || n.includes('cached') || n.includes('cache')) return 'cache';
  if (n.includes('kv_transfer') || n.includes('network')) return 'kv';
  if (n.includes('encode') || n.includes('image')) return 'encode';
  if (n.includes('prefill') || n.includes('prompt')) return 'prefill';
  if (n.includes('decode') || n.includes('incoming_active') || n.includes('active_request_blocks')) return 'decode';
  return 'other';
}

const FAMILY_VAR: Record<TermFamily, string> = {
  prefill: 'var(--c-prefill)',
  decode: 'var(--c-decode)',
  cache: 'var(--c-cache)',
  kv: 'var(--c-kv)',
  encode: 'var(--c-encode)',
  clamp: 'var(--ink-3)',
  other: 'var(--term-1)',
};

/**
 * One colour per term of an explanation: the family hue for the first term
 * of a family, then lighter steps of it, so stacked segments and the legend
 * stay distinguishable (identity is also carried by the legend text).
 */
export function termColors(names: readonly string[]): Map<string, string> {
  const seen = new Map<TermFamily, number>();
  const out = new Map<string, string>();
  const others = ['var(--term-1)', 'var(--term-2)', 'var(--term-3)'];
  for (const name of names) {
    const fam = termFamily(name);
    const k = seen.get(fam) ?? 0;
    seen.set(fam, k + 1);
    if (fam === 'other') out.set(name, others[k % others.length]);
    else out.set(name, k === 0 ? FAMILY_VAR[fam] : `color-mix(in srgb, ${FAMILY_VAR[fam]} ${k === 1 ? 62 : 38}%, var(--panel))`);
  }
  return out;
}

/** Colour for a single named term (first of its family). */
export function termVar(name: string, index: number): string {
  const fam = termFamily(name);
  if (fam !== 'other') return FAMILY_VAR[fam];
  return ['var(--term-1)', 'var(--term-2)', 'var(--term-3)'][index % 3];
}
