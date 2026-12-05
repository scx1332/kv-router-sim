// Per-worker metric over time as a heatmap (rows = workers, columns = time).
// Scales to dozens of workers where a line per worker would be spaghetti.
// One neutral sequential ramp: brighter = more.

import { useEffect, useMemo, useRef, useState } from 'react';
import type { ClusterInfo, MetricsPoint, WorkerPoint } from '../../api/types';
import * as f from '../../lib/format';
import { actions, useUi } from '../../state/app';

export type HeatMetric = 'fill' | 'kv_used_frac' | 'queue_len' | 'util';

interface MetricDef {
  label: string;
  title: string;
  frac: boolean;
  fmt: (v: number) => string;
  get: (p: WorkerPoint, maxBatch: number) => number;
}

// Batch fill leads: utilisation reads ~100% on any loaded card under
// continuous batching, so it cannot tell busy from saturated.
const METRICS: Record<HeatMetric, MetricDef> = {
  fill: {
    label: 'Batch fill',
    title: 'Sequences in the batch ÷ max batch size',
    frac: true,
    fmt: (v) => f.pct(v),
    get: (p, mb) => (mb > 0 ? Math.min(1, p.running / mb) : 0),
  },
  kv_used_frac: { label: 'KV used', title: 'KV memory in use (pinned + cached)', frac: true, fmt: (v) => f.pct(v), get: (p) => p.kv_used_frac },
  queue_len: { label: 'Queue', title: 'Requests waiting for admission', frac: false, fmt: (v) => f.num(v, 2), get: (p) => p.queue_len },
  util: {
    label: 'Busy',
    title: 'Utilisation: fraction of the interval spent stepping (~100% on any loaded card; not a saturation signal)',
    frac: true,
    fmt: (v) => f.pct(v),
    get: (p) => p.util,
  },
};

interface Props {
  cluster: ClusterInfo;
  points: MetricsPoint[];
}

const ROW_H = 14;
const LABEL_W = 116;

export function WorkerHeatmap({ cluster, points }: Props) {
  const [metric, setMetric] = useState<HeatMetric>('fill');
  const canvas = useRef<HTMLCanvasElement>(null);
  const wrap = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(600);
  const [hover, setHover] = useState<{ w: number; i: number; x: number; y: number } | null>(null);
  const theme = useUi((s) => s.theme);
  const m = METRICS[metric];
  const nW = cluster.workers.length;
  const plotW = Math.max(50, width - LABEL_W - 8);
  const height = nW * ROW_H;

  useEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setWidth(el.clientWidth));
    ro.observe(el);
    setWidth(el.clientWidth);
    return () => ro.disconnect();
  }, []);

  // Bucket points into at most one column per 2 px.
  const cols = useMemo(() => {
    const n = points.length;
    const maxCols = Math.max(1, Math.floor(plotW / 2));
    const per = Math.max(1, Math.ceil(n / maxCols));
    const out: { t: number; vals: number[] }[] = [];
    for (let s = 0; s < n; s += per) {
      const chunk = points.slice(s, s + per);
      const vals = new Array(nW).fill(0);
      for (const p of chunk)
        for (let w = 0; w < nW; w++) {
          const wp = p.workers[w];
          if (wp) vals[w] += m.get(wp, cluster.workers[w]?.max_batch_size ?? 0);
        }
      out.push({ t: chunk[chunk.length - 1].t_us, vals: vals.map((v) => v / chunk.length) });
    }
    return out;
  }, [points, plotW, nW, m, cluster]);

  const max = useMemo(() => {
    if (m.frac) return 1;
    let mx = 1;
    for (const c of cols) for (const v of c.vals) mx = Math.max(mx, v);
    return mx;
  }, [cols, m.frac]);

  useEffect(() => {
    const c = canvas.current;
    if (!c) return;
    const dpr = window.devicePixelRatio || 1;
    c.width = Math.round(plotW * dpr);
    c.height = Math.round(height * dpr);
    const ctx = c.getContext('2d');
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    const css = getComputedStyle(c);
    const lo = css.getPropertyValue('--heat-lo').trim() || '#1b1f26';
    const hi = css.getPropertyValue('--heat-hi').trim() || '#f0f2f5';
    const parse = (hex: string) => [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
    const a = parse(lo);
    const b = parse(hi);
    ctx.clearRect(0, 0, plotW, height);
    const cw = cols.length ? plotW / cols.length : plotW;
    cols.forEach((col, i) => {
      for (let w = 0; w < nW; w++) {
        const t = Math.max(0, Math.min(1, col.vals[w] / max));
        const g = Math.pow(t, 0.8);
        ctx.fillStyle = `rgb(${a.map((x, k) => Math.round(x + (b[k] - x) * g)).join(',')})`;
        ctx.fillRect(i * cw, w * ROW_H, Math.ceil(cw), ROW_H - 2);
      }
    });
  }, [cols, plotW, height, nW, max, theme]);

  const hv = hover && cols[hover.i] ? { col: cols[hover.i], w: hover.w } : null;
  const t0 = cols.length ? cols[0].t : 0;
  const t1 = cols.length ? cols[cols.length - 1].t : 0;

  return (
    <div className="heat" ref={wrap}>
      <div className="heat-head">
        <div className="seg" role="group" aria-label="Heatmap metric">
          {(Object.keys(METRICS) as HeatMetric[]).map((k) => (
            <button key={k} type="button" className={`seg-btn ${metric === k ? 'on' : ''}`} onClick={() => setMetric(k)} title={METRICS[k].title}>
              {METRICS[k].label}
            </button>
          ))}
        </div>
        <div className="heat-scale">
          <span>0</span>
          <span className="heat-ramp" />
          <span>{m.fmt(max)}</span>
        </div>
      </div>
      <div className="heat-body" style={{ height }}>
        <div className="heat-labels" style={{ width: LABEL_W }}>
          {cluster.workers.map((w) => (
            <button key={w.id} type="button" className="heat-label" style={{ height: ROW_H }} onClick={() => actions.select({ kind: 'worker', id: w.id })} title={w.name}>
              {w.name}
            </button>
          ))}
        </div>
        <canvas
          ref={canvas}
          className="heat-canvas"
          style={{ width: plotW, height }}
          onPointerMove={(e) => {
            const r = (e.target as HTMLCanvasElement).getBoundingClientRect();
            const x = e.clientX - r.left;
            const y = e.clientY - r.top;
            const i = Math.floor((x / plotW) * cols.length);
            const w = Math.floor(y / ROW_H);
            if (i >= 0 && i < cols.length && w >= 0 && w < nW) setHover({ w, i, x, y });
            else setHover(null);
          }}
          onPointerLeave={() => setHover(null)}
          onClick={() => hover && actions.select({ kind: 'worker', id: hover.w })}
          role="img"
          aria-label={`${m.label} per worker over simulated time`}
        />
        {hv && hover && (
          <div className="heat-tip" style={{ left: LABEL_W + Math.min(hover.x + 12, plotW - 150), top: Math.max(0, hover.y - 30) }}>
            <strong>{m.fmt(hv.col.vals[hv.w])}</strong> {cluster.workers[hv.w].name}
            <span className="muted"> · t = {f.simClock(hv.col.t, 0)}</span>
          </div>
        )}
      </div>
      <div className="heat-axis" style={{ marginLeft: LABEL_W }}>
        <span>{cols.length ? f.simClock(t0, 0) : ''}</span>
        <span className="muted">simulated time</span>
        <span>{cols.length ? f.simClock(t1, 0) : ''}</span>
      </div>
    </div>
  );
}
