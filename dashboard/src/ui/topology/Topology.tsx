// The cluster topology: gateway, switches, hosts with their GPU cards, links
// with bandwidth and live load, and animated transfers. Selections elsewhere
// (a routing decision, a request) are echoed here by highlighting cards.

import { memo, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { ClusterInfo, LinkInfo, LinkState, RequestBrief, RequestRecord } from '../../api/types';
import * as f from '../../lib/format';
import { layoutTopology, type LinkPath, type NodeBox, type TopoLayout } from '../../lib/layout';
import { STAGE } from '../../lib/semantics';
import { actions, useData, useUi, type Selection } from '../../state/app';
import { TransferCanvas } from './TransferCanvas';
import { WorkerTile, type Detail, type TileHighlight } from './WorkerTile';

export function Topology({ height }: { height: number }) {
  const cluster = useData((s) => s.session?.cluster ?? null);
  const theme = useUi((s) => s.theme);
  const wrap = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ w: 0, h: 0 });

  useLayoutEffect(() => {
    const el = wrap.current;
    if (!el) return;
    let t: ReturnType<typeof setTimeout> | null = null;
    const measure = () => {
      const r = el.getBoundingClientRect();
      setSize((s) => (Math.abs(s.w - r.width) < 1 && Math.abs(s.h - r.height) < 1 ? s : { w: Math.floor(r.width), h: Math.floor(r.height) }));
    };
    measure();
    const ro = new ResizeObserver(() => {
      if (t) clearTimeout(t);
      t = setTimeout(measure, 60);
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (t) clearTimeout(t);
    };
  }, []);

  const layout = useMemo(() => (cluster && size.w > 40 && size.h > 40 ? layoutTopology(cluster, size.w, size.h) : null), [cluster, size.w, size.h]);
  const detail: Detail = !layout ? 'full' : layout.tileW >= 118 && layout.tileH >= 66 ? 'full' : layout.tileW >= 74 && layout.tileH >= 38 ? 'mid' : 'mini';
  const highlights = useHighlights(cluster);

  return (
    <div
      className="topo"
      ref={wrap}
      style={{ height, ['--s' as string]: layout?.scale ?? 1 }}
      onClick={(e) => e.target === e.currentTarget && actions.select(null)}
    >
      {layout && cluster && (
        <>
          <LinkLayer layout={layout} cluster={cluster} />
          {layout.nodes.map((n) => (
            <NodeView key={n.id} box={n} />
          ))}
          {layout.nodes.flatMap((n) =>
            n.tiles.map((t) => (
              <WorkerTile key={`${n.id}:${t.slot}`} tile={t} hostName={n.name} detail={detail} hl={t.worker !== null ? highlights.get(t.worker) : undefined} />
            )),
          )}
          <TransferCanvas layout={layout} theme={theme} />
        </>
      )}
    </div>
  );
}

// -------------------------------------------------------------- highlights

function useHighlights(cluster: ClusterInfo | null): Map<number, TileHighlight> {
  const sel = useUi((s) => s.selection);
  const reqKey = sel?.kind === 'request' ? sel.id : null;
  // Only the workers of the selected request matter; compare them by value.
  const reqWorkers = useData(
    (s) => {
      if (reqKey === null) return null;
      const r: RequestBrief | RequestRecord | undefined = s.snap?.requests.find((x) => x.id === reqKey) ?? s.done.find((x) => x.id === reqKey);
      return r ? `${r.encode_worker ?? ''}|${r.prefill_worker ?? ''}|${r.decode_worker ?? ''}` : null;
    },
  );
  return useMemo(() => {
    const m = new Map<number, TileHighlight>();
    if (!cluster || !sel) return m;
    if (sel.kind === 'decision') {
      const ex = sel.ev.explain;
      const cands = ex ? [...ex.candidates].sort((a, b) => a.cost - b.cost) : [];
      for (const w of cluster.workers) m.set(w.id, { kind: 'dim' });
      cands.forEach((c, i) => m.set(c.worker, { kind: 'candidate', label: `#${i + 1}`, color: STAGE[sel.ev.stage].var }));
      if (sel.ev.worker !== null) {
        // Short enough not to cover the card name on small tiles.
        const rank = cands.findIndex((c) => c.worker === sel.ev.worker);
        m.set(sel.ev.worker, { kind: 'winner', label: rank >= 0 ? `✓ #${rank + 1}` : '✓', color: STAGE[sel.ev.stage].var });
      }
    } else if (sel.kind === 'request' && reqWorkers) {
      const [e, p, d] = reqWorkers.split('|').map((x) => (x === '' ? null : Number(x)));
      for (const w of cluster.workers) m.set(w.id, { kind: 'dim' });
      if (e !== null) m.set(e, { kind: 'role', label: 'E', color: STAGE.encode.var });
      // Aggregated requests report decode_worker = null: the prefill worker decodes too.
      const local = p !== null && (p === d || (d === null && cluster.workers[p]?.role !== 'prefill'));
      if (p !== null) m.set(p, { kind: 'role', label: local ? 'P+D' : 'P', color: STAGE.prefill.var });
      if (d !== null && d !== p) m.set(d, { kind: 'role', label: 'D', color: STAGE.decode.var });
    }
    return m;
  }, [cluster, sel, reqWorkers]);
}

// ------------------------------------------------------------------ nodes

const NodeView = memo(function NodeView({ box }: { box: NodeBox }) {
  const selected = useUi((s) => s.selection?.kind === 'node' && s.selection.id === box.id);
  const style = { left: box.x, top: box.y, width: box.w, height: box.h };
  const select = () => actions.select({ kind: 'node', id: box.id });
  if (box.kind === 'switch') {
    return (
      <button type="button" className={`node node-switch ${selected ? 'selected' : ''}`} style={style} onClick={select} title={`Switch ${box.name}`}>
        <span className="node-switch-ports" aria-hidden />
        {box.name}
      </button>
    );
  }
  if (box.kind === 'gateway') return <GatewayBox box={box} selected={selected} onSelect={select} />;
  return (
    <div className={`node node-host ${selected ? 'selected' : ''} ${box.isGateway ? 'is-gateway' : ''}`} style={style}>
      <button type="button" className="node-host-head" onClick={select}>
        <span className="node-host-name">{box.name}</span>
        {box.isGateway && <span className="node-tag">gateway</span>}
      </button>
    </div>
  );
});

function GatewayBox({ box, selected, onSelect }: { box: NodeBox; selected: boolean; onSelect: () => void }) {
  const router = useData((s) => s.snap?.router.kind ?? s.session?.scenario.router.kind ?? '');
  // Small boxes (dense clusters): one line, name + router.
  const compact = box.h < 34;
  return (
    <button
      type="button"
      className={`node node-gateway ${compact ? 'compact' : ''} ${selected ? 'selected' : ''}`}
      style={{ left: box.x, top: box.y, width: box.w, height: box.h }}
      onClick={onSelect}
      title={`Gateway: frontend + router (${router}). Every request enters and every token leaves here.`}
    >
      <span className="node-gw-name">{box.name}</span>
      {(!compact || box.w >= 130) && (
        <span className="node-gw-sub">
          router <strong>{router}</strong>
        </span>
      )}
    </button>
  );
}

// ------------------------------------------------------------------ links

function linkLabel(st: LinkState | undefined, info: LinkInfo) {
  const bw = st?.bandwidth_gbps ?? info.bandwidth_gbps;
  return f.gbps(bw);
}

interface LabelSpot {
  x: number;
  y: number;
}

/**
 * Place link labels without collisions: each label tries a few spots along
 * its line and is dropped (still available on hover) if every spot overlaps
 * a node or an already placed label. Unusual bandwidths and degraded links
 * are placed first, so the label that matters survives in dense clusters.
 */
export function placeLinkLabels(layout: TopoLayout, texts: string[], priority: number[]): (LabelSpot | null)[] {
  const CHAR = 6.1;
  const H = 14;
  const boxes = layout.nodes.map((n) => ({ x: n.x - 2, y: n.y - 2, w: n.w + 4, h: n.h + 4 }));
  const placed: { x: number; y: number; w: number; h: number }[] = [];
  const hit = (a: { x: number; y: number; w: number; h: number }, b: { x: number; y: number; w: number; h: number }) =>
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
  const out: (LabelSpot | null)[] = layout.links.map(() => null);
  const order = layout.links.map((_, i) => i).sort((a, b) => priority[a] - priority[b] || a - b);
  for (const i of order) {
    const lp = layout.links[i];
    const w = texts[i].length * CHAR + 8;
    for (const t of [0.5, 0.38, 0.62, 0.28, 0.72]) {
      const x = lp.x1 + (lp.x2 - lp.x1) * t;
      const y = lp.y1 + (lp.y2 - lp.y1) * t;
      const r = { x: x - w / 2, y: y - H / 2, w, h: H };
      if (r.x < 0 || r.y < 0 || r.x + r.w > layout.width || r.y + r.h > layout.height) continue;
      if (boxes.some((b) => hit(r, b)) || placed.some((b) => hit(r, b))) continue;
      placed.push(r);
      out[i] = { x, y };
      break;
    }
  }
  return out;
}

const LinkLayer = memo(function LinkLayer({ layout, cluster }: { layout: TopoLayout; cluster: ClusterInfo }) {
  const links = useData((s) => s.snap?.links ?? null);
  const sel = useUi((s) => (s.selection?.kind === 'link' ? s.selection.id : null));
  const maxBw = Math.max(...cluster.links.map((l) => l.bandwidth_gbps), 1);
  // Label text as it will render (degraded links get a longer label); only
  // re-place when that set changes, not on every snapshot.
  const textKey = cluster.links
    .map((l) => {
      const st = links?.[l.id];
      const degraded = st ? st.bandwidth_gbps < l.bandwidth_gbps - 1e-9 || st.latency_us > l.latency_us : false;
      return `${linkLabel(st, l)}${degraded ? ' (degraded)' : ''}`;
    })
    .join('|');
  const spots = useMemo(() => {
    const texts = textKey.split('|').map((t) => `${t} · 99`);
    const count = new Map<number, number>();
    for (const l of cluster.links) count.set(l.bandwidth_gbps, (count.get(l.bandwidth_gbps) ?? 0) + 1);
    const priority = cluster.links.map((l, i) => (texts[i].includes('degraded') ? -1 : (count.get(l.bandwidth_gbps) ?? 0)));
    return placeLinkLabels(layout, texts, priority);
  }, [layout, cluster, textKey]);
  return (
    <svg className="topo-links" width={layout.width} height={layout.height}>
      {layout.links.map((lp) => (
        <LinkLine
          key={lp.id}
          lp={lp}
          info={cluster.links[lp.id]}
          st={links?.[lp.id]}
          selected={sel === lp.id}
          spot={spots[lp.id]}
          maxBw={maxBw}
        />
      ))}
    </svg>
  );
});

function LinkLine({ lp, info, st, selected, spot, maxBw }: { lp: LinkPath; info: LinkInfo; st: LinkState | undefined; selected: boolean; spot: LabelSpot | null; maxBw: number }) {
  const bw = st?.bandwidth_gbps ?? info.bandwidth_gbps;
  const lat = st?.latency_us ?? info.latency_us;
  const degraded = bw < info.bandwidth_gbps - 1e-9 || lat > info.latency_us;
  const util = st?.util ?? 0;
  const width = 1 + 2.5 * (Math.log10(1 + bw) / Math.log10(1 + maxBw));
  const active = st?.active_transfers ?? 0;
  const label = linkLabel(st, info);
  const cls = ['link', degraded ? 'link-degraded' : '', selected ? 'link-selected' : '', util > 0.5 ? 'link-busy' : ''].join(' ');
  const select = (e: React.MouseEvent) => {
    e.stopPropagation();
    actions.select({ kind: 'link', id: lp.id } satisfies Selection);
  };
  return (
    <g className={cls} onClick={select}>
      <title>
        {`${label} · ${f.us(lat)} one-way${degraded ? ` (configured ${f.gbps(info.bandwidth_gbps)}, ${f.us(info.latency_us)})` : ''} · ${f.pct(util)} used · ${active} transfers`}
      </title>
      <line className="link-hit" x1={lp.x1} y1={lp.y1} x2={lp.x2} y2={lp.y2} />
      <line className="link-base" x1={lp.x1} y1={lp.y1} x2={lp.x2} y2={lp.y2} strokeWidth={width} />
      {util > 0.01 && (
        <line className="link-load" x1={lp.x1} y1={lp.y1} x2={lp.x2} y2={lp.y2} strokeWidth={width} style={{ opacity: 0.25 + 0.75 * Math.min(1, util) }} />
      )}
      {spot && (
        <text x={spot.x} y={spot.y} className="link-label" dy="0.32em" textAnchor="middle">
          {degraded ? `${label} (degraded)` : label}
          {active > 0 ? ` · ${active}` : ''}
        </text>
      )}
    </g>
  );
}
