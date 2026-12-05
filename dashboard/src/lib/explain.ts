// Arithmetic helpers for RouteExplain tables (pure, policy-agnostic).

import type { CandidateScore, RoutedEvent } from '../api/types';
import * as f from './format';

const EPS = 1e-6;

/** Union of term names over all candidates, in first-seen order. */
export function termNames(cands: readonly CandidateScore[]): string[] {
  const names: string[] = [];
  for (const c of cands) for (const t of c.terms) if (!names.includes(t.name)) names.push(t.name);
  return names;
}

export function termsSum(c: CandidateScore): number {
  return c.terms.reduce((a, t) => a + t.value, 0);
}

/** Do the reported terms add up to the cost for every candidate? */
export function termsAreAdditive(cands: readonly CandidateScore[]): boolean {
  return cands.length > 0 && cands.every((c) => c.terms.length > 0 && Math.abs(termsSum(c) - c.cost) <= Math.max(EPS, Math.abs(c.cost) * 1e-6));
}

export function termValue(c: CandidateScore, name: string): number | null {
  const t = c.terms.find((x) => x.name === name);
  return t ? t.value : null;
}

/** Cost of the best other candidate minus the chosen one (> 0: chosen was cheaper). */
export function decisionMargin(e: RoutedEvent): number | null {
  const c = e.explain?.candidates;
  if (!c || c.length < 2 || e.worker === null) return null;
  const chosen = c.find((x) => x.worker === e.worker);
  if (!chosen) return null;
  let best = Infinity;
  for (const x of c) if (x.worker !== e.worker) best = Math.min(best, x.cost);
  return Number.isFinite(best) ? best - chosen.cost : null;
}

/** The parts of a routerlab router note: "stage · candidates · cost = ... · rule". */
export interface NoteParts {
  /** Lines describing the stage and who was eligible. */
  scope: string[];
  /** The cost formula (a part starting with "cost"), if the policy gave one. */
  formula: string | null;
  /** Everything after the formula: how the winner was picked, extra remarks. */
  rule: string[];
}

export function parseNote(note: string | null | undefined): NoteParts {
  const parts = (note ?? '')
    .split(' · ')
    .map((p) => p.trim())
    .filter(Boolean);
  const i = parts.findIndex((p) => /^cost\b/.test(p));
  if (i < 0) return { scope: parts.slice(0, -1), formula: null, rule: parts.slice(-1) };
  return { scope: parts.slice(0, i), formula: parts[i], rule: parts.slice(i + 1) };
}

/** Router knobs whose names appear in a text (e.g. the cost formula), with their values. */
export function knobsIn(text: string | null | undefined, params: Record<string, number> | null | undefined): [string, number][] {
  if (!text || !params) return [];
  return Object.entries(params)
    .filter(([k]) => new RegExp(`\\b${k}\\b`).test(text))
    .sort((a, b) => text.indexOf(a[0]) - text.indexOf(b[0]));
}

/** Unit of a term from its name suffix (routerlab convention). */
export function termUnit(name: string): string {
  if (name.endsWith('_s')) return 's';
  if (name.endsWith('_blocks')) return 'blocks';
  if (name.endsWith('_images')) return 'images';
  return '';
}

/** Term name without its unit suffix, words spaced: "incoming_prompt_blocks" -> "incoming prompt". */
export function termLabel(name: string): string {
  return name.replace(/_(s|blocks)$/, '').replace(/_/g, ' ');
}

/** The unit most of a policy's terms are in ("blocks", "s", "images" or ""). */
export function costUnit(names: readonly string[]): string {
  const count = new Map<string, number>();
  for (const n of names) {
    const u = termUnit(n);
    if (u) count.set(u, (count.get(u) ?? 0) + 1);
  }
  let best = '';
  let bestN = 0;
  for (const [u, n] of count) if (n > bestN) [best, bestN] = [u, n];
  return best;
}

/** A term or cost value in its unit, with a real minus sign (seconds shown as ms/s). */
export function fmtVal(v: number | null, unit: string): string {
  if (v === null || !Number.isFinite(v)) return '—';
  const sign = v < 0 ? '−' : '';
  const a = Math.abs(v);
  if (unit === 's') return sign + f.ms(a * 1000);
  return sign + f.num(a, 4);
}
