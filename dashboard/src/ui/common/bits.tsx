// Small presentational pieces reused across panels: phase chips, role
// badges, segmented bars, sparklines, legends.

import type { CSSProperties, ReactNode } from 'react';
import type { RequestPhase, Stage, TransferKind, WorkerRole } from '../../api/types';
import { PHASES, ROLE, STAGE, TRANSFER } from '../../lib/semantics';

export function PhaseChip({ phase, compact = false }: { phase: RequestPhase; compact?: boolean }) {
  const m = PHASES[phase];
  return (
    <span className={`chip ${m.queued ? 'chip-queued' : ''}`} title={m.help}>
      <span className="dot" style={m.queued ? { borderColor: m.stageVar } : { background: m.stageVar, borderColor: m.stageVar }} />
      {compact ? m.short : m.label}
    </span>
  );
}

export function StageChip({ stage }: { stage: Stage }) {
  const m = STAGE[stage];
  return (
    <span className="chip">
      <span className="dot" style={{ background: m.var, borderColor: m.var }} />
      {m.label}
    </span>
  );
}

export function RoleBadge({ role, compact = false }: { role: WorkerRole; compact?: boolean }) {
  const r = ROLE[role];
  const bg = r.vars.length > 1 ? `linear-gradient(90deg, ${r.vars[0]} 50%, ${r.vars[1]} 50%)` : r.vars[0];
  return (
    <span className="role" title={`${r.label}: ${r.help}`}>
      <span className="role-dot" style={{ background: bg }} />
      {compact ? null : r.short}
    </span>
  );
}

export function TransferSwatch({ kind }: { kind: TransferKind }) {
  return <span className="swatch-dot" style={{ background: TRANSFER[kind].var }} />;
}

export interface SegPart {
  value: number;
  color: string;
  label: string;
}

/** Thin segmented bar: parts of one whole (KV memory, batch slots, prompt). */
export function SegBar({ parts, total, height = 6, className, title }: { parts: SegPart[]; total: number; height?: number; className?: string; title?: string }) {
  const t = Math.max(total, 1e-9);
  return (
    <div className={`segbar ${className ?? ''}`} style={{ height }} title={title} role="img" aria-label={title ?? parts.map((p) => `${p.label} ${p.value}`).join(', ')}>
      {parts.map((p, i) =>
        p.value > 0 ? <span key={i} style={{ width: `${Math.min(100, (p.value / t) * 100)}%`, background: p.color }} /> : null,
      )}
    </div>
  );
}

/** A simple meter (0..1). */
export function Meter({ value, color = 'var(--ink-2)', height = 4, title }: { value: number | null; color?: string; height?: number; title?: string }) {
  const v = value === null || !Number.isFinite(value) ? 0 : Math.max(0, Math.min(1, value));
  return (
    <div className="meter" style={{ height }} title={title}>
      <span style={{ width: `${v * 100}%`, background: color }} />
    </div>
  );
}

/**
 * Tiny trend line. `spanGaps` (default) bridges intervals without samples
 * (e.g. no completions in that second), which are not missing data.
 */
export function Sparkline({
  values,
  color = 'var(--ink-2)',
  height = 22,
  refLine,
  spanGaps = true,
}: {
  values: (number | null)[];
  color?: string;
  height?: number;
  refLine?: number | null;
  spanGaps?: boolean;
}) {
  const w = 100;
  const finite = values.filter((v): v is number => v !== null && Number.isFinite(v));
  if (finite.length < 2) return <svg className="spark" viewBox={`0 0 ${w} ${height}`} preserveAspectRatio="none" style={{ height }} />;
  let max = Math.max(...finite, refLine ?? -Infinity);
  let min = Math.min(...finite, 0);
  if (max === min) max = min + 1;
  const pad = 2;
  const x = (i: number) => (values.length <= 1 ? 0 : (i / (values.length - 1)) * w);
  const y = (v: number) => height - pad - ((v - min) / (max - min)) * (height - 2 * pad);
  let d = '';
  let pen = false;
  values.forEach((v, i) => {
    if (v === null || !Number.isFinite(v)) {
      if (!spanGaps) pen = false;
      return;
    }
    d += `${pen ? 'L' : 'M'}${x(i).toFixed(2)},${y(v).toFixed(2)}`;
    pen = true;
  });
  return (
    <svg className="spark" viewBox={`0 0 ${w} ${height}`} preserveAspectRatio="none" style={{ height }} aria-hidden>
      {refLine !== null && refLine !== undefined && refLine <= max && (
        <line x1={0} x2={w} y1={y(refLine)} y2={y(refLine)} className="spark-ref" vectorEffect="non-scaling-stroke" />
      )}
      <path d={d} fill="none" stroke={color} strokeWidth={1.5} vectorEffect="non-scaling-stroke" strokeLinejoin="round" strokeLinecap="round" />
    </svg>
  );
}

export function LegendItem({ color, label, hollow = false, line = false }: { color: string; label: ReactNode; hollow?: boolean; line?: boolean }) {
  const style: CSSProperties = hollow ? { borderColor: color, background: 'transparent' } : { background: color, borderColor: color };
  return (
    <span className="legend-item">
      <span className={line ? 'legend-line' : 'legend-swatch'} style={line ? { background: color } : style} />
      {label}
    </span>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return <div className="empty">{children}</div>;
}

export function KV({ k, v, help }: { k: ReactNode; v: ReactNode; help?: ReactNode }) {
  return (
    <>
      <dt>
        {k}
        {help}
      </dt>
      <dd>{v}</dd>
    </>
  );
}
