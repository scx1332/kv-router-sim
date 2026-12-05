// Animated bulk transfers (image / embedding / KV) on a canvas over the
// topology. Runs its own requestAnimationFrame loop over the transfer buffer,
// so React never re-renders for animation.
//
// Timing: when a transfer lasts long enough in wall time at the current
// speed, its dot follows the simulated clock exactly. When the simulation
// runs fast (a 40 ms KV copy at 100× would last 0.4 ms on screen), the
// transfer is replayed over a short visible time (MIN_VISIBLE_MS, shorter at
// high speed) so it can still be seen. Many concurrent transfers draw smaller
// and fainter dots so the cards underneath stay readable; at high speed the
// server sends only a sample of transfers anyway.

import { useEffect, useRef } from 'react';
import type { RequestBrief, TransferKind } from '../../api/types';
import { pointAlong, transferPolyline, type TopoLayout } from '../../lib/layout';
import { data, simNowEstimate } from '../../state/app';
import { transfers } from '../../state/transfers';

export const MIN_VISIBLE_MS = 650;
const MAX_DRAWN = 180;

/** Replay time for transfers too fast to see in real time: shorter when the run is fast. */
export function visibleMs(speed: number): number {
  return speed <= 5 ? MIN_VISIBLE_MS : speed <= 20 ? 450 : 300;
}

type Pt = [number, number];

function tileCenter(lay: TopoLayout, worker: number | null | undefined): Pt | null {
  if (worker === null || worker === undefined) return null;
  for (const n of lay.nodes)
    for (const t of n.tiles) if (t.worker === worker) return [t.x + t.w / 2, t.y + t.h / 2];
  return null;
}

function endpoints(kind: TransferKind, r: RequestBrief | undefined): [number | null, number | null] {
  if (!r) return [null, null];
  if (kind === 'image') return [null, r.encode_worker];
  if (kind === 'embedding') return [r.encode_worker, r.prefill_worker];
  return [r.prefill_worker, r.decode_worker];
}

export function TransferCanvas({ layout, theme }: { layout: TopoLayout; theme: string }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const layRef = useRef(layout);
  layRef.current = layout;

  useEffect(() => {
    const canvas = ref.current;
    if (!canvas) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    const css = getComputedStyle(canvas);
    const color: Record<TransferKind, string> = {
      image: css.getPropertyValue('--c-encode').trim() || '#9887ef',
      embedding: css.getPropertyValue('--c-embed').trim() || '#e24d8b',
      kv: css.getPropertyValue('--c-kv').trim() || '#d28e05',
    };
    const ring = css.getPropertyValue('--panel').trim() || '#14171c';

    let raf = 0;
    let lastSnap: unknown = null;
    let reqById = new Map<number, RequestBrief>();
    const polyCache = new Map<string, Pt[]>();
    let polyLayout: TopoLayout | null = null;
    let lastDrawn = 0;

    const loop = () => {
      raf = requestAnimationFrame(loop);
      const lay = layRef.current;
      const dpr = window.devicePixelRatio || 1;
      const w = lay.width;
      const h = lay.height;
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
        canvas.width = Math.round(w * dpr);
        canvas.height = Math.round(h * dpr);
      }
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);
      if (polyLayout !== lay) {
        polyCache.clear();
        polyLayout = lay;
      }

      const d = data().get();
      if (d.snap !== lastSnap) {
        lastSnap = d.snap;
        reqById = new Map((d.snap?.requests ?? []).map((r) => [r.id, r]));
      }
      const now = performance.now();
      const simNow = simNowEstimate(d, now);
      const run = d.run;
      const running = run?.state === 'running';
      const speed = running ? (run!.achieved_speed > 0 ? run!.achieved_speed : run!.speed > 0 ? run!.speed : 1000) : 0;

      const items = transfers.items;
      const minVis = visibleMs(speed);
      const crowd = lastDrawn > 80 ? 0.6 : lastDrawn > 30 ? 0.8 : 1;
      let keep = 0;
      let drawn = 0;
      for (let i = 0; i < items.length; i++) {
        const it = items[i];
        const ev = it.ev;
        const simDur = Math.max(1, ev.end_us - ev.at_us);
        const wallDur = speed > 0 ? simDur / 1000 / speed : Number.POSITIVE_INFINITY;
        let p: number;
        if (!running || wallDur >= minVis) p = (simNow - ev.at_us) / simDur;
        else p = (now - it.seen) / minVis;
        if (p >= 1) continue;
        items[keep++] = it;
        if (p < 0 || drawn >= MAX_DRAWN) continue;
        drawn++;

        const r = reqById.get(ev.request);
        const key = `${ev.request}:${ev.kind}:${ev.at_us}`;
        let pts = polyCache.get(key);
        if (!pts) {
          const [wa, wb] = endpoints(ev.kind, r);
          const a = tileCenter(lay, wa);
          const b = tileCenter(lay, wb);
          pts = transferPolyline(lay, ev.from, ev.links);
          if (pts.length === 0) {
            // Intra-node copy: arc between the two cards, or around the host.
            const host = lay.byId.get(ev.from);
            if (a && b) pts = intraArc(a, b);
            else if (host) pts = [[host.x + 6, host.y + 6], [host.x + host.w - 6, host.y + 6]];
          } else {
            if (a) pts = [a, ...pts];
            if (b) pts = [...pts, b];
          }
          polyCache.set(key, pts);
        }
        if (pts.length < 2) continue;
        const [x, y] = pointAlong(pts, p);
        const [tx, ty] = pointAlong(pts, Math.max(0, p - 0.14));
        const c = color[ev.kind];
        const rad = crowd * Math.max(2.5, Math.min(5.5, 2 + Math.log10(Math.max(1, ev.bytes) / 1e5) * 1.2));
        const fade = (p < 0.06 ? p / 0.06 : p > 0.94 ? (1 - p) / 0.06 : 1) * (crowd < 1 ? 0.8 : 1);
        ctx.globalAlpha = 0.45 * fade;
        ctx.strokeStyle = c;
        ctx.lineWidth = rad * 0.9;
        ctx.lineCap = 'round';
        ctx.beginPath();
        ctx.moveTo(tx, ty);
        ctx.lineTo(x, y);
        ctx.stroke();
        ctx.globalAlpha = fade;
        ctx.beginPath();
        ctx.arc(x, y, rad + 1.5, 0, Math.PI * 2);
        ctx.fillStyle = ring;
        ctx.fill();
        ctx.beginPath();
        ctx.arc(x, y, rad, 0, Math.PI * 2);
        ctx.fillStyle = c;
        ctx.fill();
      }
      items.length = keep;
      lastDrawn = drawn;
      ctx.globalAlpha = 1;
      if (polyCache.size > 2000) polyCache.clear();
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [theme]);

  return <canvas ref={ref} className="topo-canvas" style={{ width: layout.width, height: layout.height }} aria-hidden />;
}

/**
 * Curved path between two cards of one host: a quadratic bulge perpendicular
 * to the line between them (upwards for side-by-side cards, to the right for
 * stacked ones), so the copy is visible even between adjacent cards.
 */
function intraArc(a: [number, number], b: [number, number]): [number, number][] {
  const dx = b[0] - a[0];
  const dy = b[1] - a[1];
  const len = Math.hypot(dx, dy) || 1;
  let nx = -dy / len;
  let ny = dx / len;
  if (ny > 0 || (ny === 0 && nx < 0)) {
    nx = -nx;
    ny = -ny;
  }
  // Prefer bulging up (side by side) or right (stacked).
  if (Math.abs(dx) < Math.abs(dy) && nx < 0) {
    nx = -nx;
    ny = -ny;
  }
  const k = Math.max(18, len * 0.45);
  const c: [number, number] = [(a[0] + b[0]) / 2 + nx * k, (a[1] + b[1]) / 2 + ny * k];
  const out: [number, number][] = [];
  for (let i = 0; i <= 10; i++) {
    const t = i / 10;
    const u = 1 - t;
    out.push([u * u * a[0] + 2 * u * t * c[0] + t * t * b[0], u * u * a[1] + 2 * u * t * c[1] + t * t * b[1]]);
  }
  return out;
}
