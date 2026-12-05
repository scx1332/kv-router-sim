// Streaming time-series chart on uPlot (canvas): created once per theme /
// series set, then fed with setData as metrics arrive. Simulated time on x,
// one y axis with units, SLA reference lines, crosshair synced across charts
// and a values-first readout instead of a floating tooltip.

import { useEffect, useLayoutEffect, useRef } from 'react';
import uPlot from 'uplot';
import 'uplot/dist/uPlot.min.css';
import * as f from '../../lib/format';
import { useUi } from '../../state/app';

export interface SeriesSpec {
  label: string;
  /** CSS custom property holding the colour, e.g. '--ttft-p95'. */
  colorVar: string;
  width?: number;
}

export interface RefLine {
  value: number;
  label: string;
}

interface Props {
  series: SeriesSpec[];
  /** [x seconds, ...series] */
  data: (number | null)[][];
  fmt: (v: number | null) => string;
  axisFmt?: (v: number) => string;
  refLines?: RefLine[];
  height?: number;
  yMin?: number;
  yMax?: number;
  ariaLabel: string;
}

function cssVar(el: Element, name: string, fallback: string) {
  return getComputedStyle(el).getPropertyValue(name).trim() || fallback;
}

export function TimeChart({ series, data, fmt, axisFmt, refLines, height = 168, yMin = 0, yMax, ariaLabel }: Props) {
  const wrap = useRef<HTMLDivElement>(null);
  const plotEl = useRef<HTMLDivElement>(null);
  const chart = useRef<uPlot | null>(null);
  const readout = useRef<(HTMLSpanElement | null)[]>([]);
  const dataRef = useRef(data);
  const refsRef = useRef(refLines);
  dataRef.current = data;
  refsRef.current = refLines;
  const theme = useUi((s) => s.theme);
  const seriesKey = series.map((s) => s.label + s.colorVar).join('|');

  const writeReadout = (u: uPlot | null, idx: number | null | undefined) => {
    const d = dataRef.current;
    const n = d[0]?.length ?? 0;
    const i = idx ?? n - 1;
    series.forEach((_, k) => {
      const el = readout.current[k];
      if (!el) return;
      const v = i >= 0 && i < n ? (d[k + 1]?.[i] ?? null) : null;
      el.textContent = fmt(v);
    });
    const tEl = readout.current[series.length];
    if (tEl) {
      const t = i >= 0 && i < n ? d[0][i] : null;
      tEl.textContent = t === null || t === undefined ? '' : `t = ${f.simClock(t * 1e6, 0)}${idx === null || idx === undefined ? ' (latest)' : ''}`;
    }
    void u;
  };

  useLayoutEffect(() => {
    const el = plotEl.current;
    const root = wrap.current;
    if (!el || !root) return;
    const ink3 = cssVar(root, '--ink-3', '#6e7682');
    const grid = cssVar(root, '--grid', '#262b33');
    const axis = cssVar(root, '--axis', '#4a515c');
    const fontFamily = getComputedStyle(root).fontFamily;
    const font = `11px ${fontFamily}`;
    const width = Math.max(200, root.clientWidth);
    const opts: uPlot.Options = {
      width,
      height,
      pxAlign: 1,
      legend: { show: false },
      cursor: {
        sync: { key: 'routerlab' },
        drag: { x: false, y: false, setScale: false },
        points: { size: 7, width: 2 },
      },
      scales: {
        x: { time: false },
        y: {
          range: (_u, min, max) => {
            const refMax = Math.max(0, ...(refsRef.current ?? []).map((r) => r.value * 1.15));
            const lo = Math.min(yMin, min ?? 0);
            let hi = yMax ?? Math.max(max ?? 1, refMax, lo + 1e-9);
            if (!(hi > lo)) hi = lo + 1;
            return [lo, hi * (yMax === undefined ? 1.05 : 1)];
          },
        },
      },
      axes: [
        {
          stroke: ink3,
          font,
          grid: { stroke: grid, width: 1 },
          ticks: { stroke: axis, width: 1, size: 4 },
          values: (_u, splits) => splits.map((s) => f.simTick(s)),
          space: 60,
        },
        {
          stroke: ink3,
          font,
          grid: { stroke: grid, width: 1 },
          ticks: { show: false },
          size: 52,
          values: (_u, splits) => splits.map((s) => (axisFmt ? axisFmt(s) : fmt(s))),
          space: 32,
        },
      ],
      series: [
        {},
        ...series.map((s) => ({
          label: s.label,
          stroke: cssVar(root, s.colorVar, '#888'),
          width: s.width ?? 2,
          spanGaps: false,
          points: { show: false },
        })),
      ],
      hooks: {
        setCursor: [(u) => writeReadout(u, u.cursor.idx)],
        draw: [
          (u) => {
            const refs = refsRef.current;
            if (!refs?.length) return;
            const ctx = u.ctx;
            const dpr = uPlot.pxRatio;
            ctx.save();
            for (const r of refs) {
              const y = Math.round(u.valToPos(r.value, 'y', true));
              if (y < u.bbox.top || y > u.bbox.top + u.bbox.height) continue;
              ctx.strokeStyle = cssVar(root, '--critical', '#dc3c3d');
              ctx.globalAlpha = 0.85;
              ctx.lineWidth = 1 * dpr;
              ctx.beginPath();
              ctx.moveTo(u.bbox.left, y);
              ctx.lineTo(u.bbox.left + u.bbox.width, y);
              ctx.stroke();
              ctx.globalAlpha = 1;
              ctx.font = `${10 * dpr}px ${fontFamily}`;
              ctx.fillStyle = cssVar(root, '--ink-2', '#a3aab5');
              ctx.textAlign = 'right';
              ctx.textBaseline = 'bottom';
              ctx.fillText(r.label, u.bbox.left + u.bbox.width - 4 * dpr, y - 3 * dpr);
            }
            ctx.restore();
          },
        ],
      },
    };
    const u = new uPlot(opts, dataRef.current as uPlot.AlignedData, el);
    chart.current = u;
    writeReadout(u, null);
    const ro = new ResizeObserver(() => {
      const w = Math.max(200, root.clientWidth);
      if (Math.abs(w - u.width) > 1) u.setSize({ width: w, height });
    });
    ro.observe(root);
    return () => {
      ro.disconnect();
      u.destroy();
      chart.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [theme, seriesKey, height]);

  // New data: one setData per animation frame at most.
  const raf = useRef(0);
  useEffect(() => {
    cancelAnimationFrame(raf.current);
    raf.current = requestAnimationFrame(() => {
      const u = chart.current;
      if (!u) return;
      u.setData(dataRef.current as uPlot.AlignedData, true);
      if (u.cursor.idx === null || u.cursor.idx === undefined) writeReadout(u, null);
    });
    return () => cancelAnimationFrame(raf.current);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, refLines]);

  return (
    <div className="tchart" ref={wrap} aria-label={ariaLabel} role="img">
      <div className="tchart-readout">
        {series.map((s, k) => (
          <span key={s.label} className="readout-item">
            <span className="legend-line" style={{ background: `var(${s.colorVar})` }} />
            <span className="readout-val" ref={(el) => void (readout.current[k] = el)}>
              —
            </span>
            <span className="readout-label">{s.label}</span>
          </span>
        ))}
        <span className="readout-time" ref={(el) => void (readout.current[series.length] = el)} />
      </div>
      <div ref={plotEl} />
    </div>
  );
}
