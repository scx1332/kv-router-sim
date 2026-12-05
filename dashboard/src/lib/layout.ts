// Topology layout: places the gateway, switches and hosts (with their GPU
// tiles) inside a container of a given pixel size. Uses `NodeInfo.pos` hints
// when every node has one, otherwise a layered tree rooted at the gateway.
// Several tile-grid shapes are tried and the one giving the largest tiles
// wins, so the same code reads well from 3 GPUs to ~40.

import type { ClusterInfo, LinkId, NodeId, WorkerId } from '../api/types';

export const BASE = {
  tileW: 136,
  tileH: 80,
  tileGap: 6,
  pad: 8,
  header: 22,
  switchW: 104,
  switchH: 28,
  gatewayW: 148,
  gatewayH: 40,
  hgap: 28,
  vgap: 64,
  margin: 16,
} as const;

export type BoxKind = 'gateway' | 'switch' | 'host';

export interface TileBox {
  slot: number;
  gpu: string;
  worker: WorkerId | null;
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface NodeBox {
  id: NodeId;
  name: string;
  kind: BoxKind;
  /** Gateway that also hosts GPUs is drawn as a host and flagged. */
  isGateway: boolean;
  x: number;
  y: number;
  w: number;
  h: number;
  tiles: TileBox[];
}

export interface LinkPath {
  id: LinkId;
  a: NodeId;
  b: NodeId;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
}

export interface TopoLayout {
  width: number;
  height: number;
  scale: number;
  tileW: number;
  tileH: number;
  nodes: NodeBox[];
  links: LinkPath[];
  /** Box index by node id. */
  byId: Map<NodeId, NodeBox>;
}

interface Size {
  w: number;
  h: number;
}

interface Params {
  cols: number;
  perRow: number;
}

function hostSize(gpus: number, cols: number): Size {
  if (gpus === 0) return { w: BASE.switchW, h: BASE.switchH + 6 };
  const c = Math.max(1, Math.min(cols, gpus));
  const r = Math.ceil(gpus / c);
  return {
    w: c * BASE.tileW + (c - 1) * BASE.tileGap + 2 * BASE.pad,
    h: BASE.header + r * BASE.tileH + (r - 1) * BASE.tileGap + BASE.pad,
  };
}

function nodeSize(cluster: ClusterInfo, id: NodeId, cols: number): { size: Size; kind: BoxKind } {
  const n = cluster.nodes[id];
  if (n.kind === 'switch') return { size: { w: BASE.switchW, h: BASE.switchH }, kind: 'switch' };
  if (id === cluster.gateway && n.gpus.length === 0) return { size: { w: BASE.gatewayW, h: BASE.gatewayH }, kind: 'gateway' };
  return { size: hostSize(n.gpus.length, cols), kind: 'host' };
}

interface Placed {
  cx: number;
  cy: number;
  size: Size;
  kind: BoxKind;
}

/** Layered tree from the gateway (BFS over links); unreachable nodes go last. */
function treePositions(cluster: ClusterInfo, p: Params): Map<NodeId, Placed> {
  const n = cluster.nodes.length;
  const adj: NodeId[][] = Array.from({ length: n }, () => []);
  for (const l of cluster.links) {
    adj[l.a].push(l.b);
    adj[l.b].push(l.a);
  }
  for (const a of adj) a.sort((x, y) => x - y);
  const parent = new Array<number>(n).fill(-2);
  const children: NodeId[][] = Array.from({ length: n }, () => []);
  const order: NodeId[] = [];
  const roots: NodeId[] = [];
  const visit = (root: NodeId) => {
    parent[root] = -1;
    roots.push(root);
    const q = [root];
    while (q.length) {
      const v = q.shift()!;
      order.push(v);
      for (const u of adj[v]) {
        if (parent[u] !== -2) continue;
        parent[u] = v;
        children[v].push(u);
        q.push(u);
      }
    }
  };
  visit(cluster.gateway);
  for (let i = 0; i < n; i++) if (parent[i] === -2) visit(i);

  const sizes = cluster.nodes.map((node) => nodeSize(cluster, node.id, p.cols));

  // Bottom-up block sizes: a node above the row(s) of its children.
  interface Block {
    w: number;
    h: number;
    rows: NodeId[][];
  }
  const blocks = new Map<NodeId, Block>();
  // Gap above each row: a single wide row gets a deeper gap so the links to
  // its outer boxes clear the boxes next to them.
  const gaps = new Map<NodeId, number>();
  const rowGap = (v: NodeId, rows: NodeId[][], w: number): number => {
    if (rows.length !== 1 || rows[0].length < 3) return BASE.vgap;
    const own = sizes[v].size;
    const row = rows[0];
    const bs = row.map(blockOf);
    const rw = bs.reduce((a, c) => a + c.w, 0) + (row.length - 1) * BASE.hgap;
    const boxes: { cx: number; w: number; h: number }[] = [];
    let x = (w - rw) / 2;
    row.forEach((k, i) => {
      boxes.push({ cx: x + bs[i].w / 2, w: sizes[k].size.w, h: sizes[k].size.h });
      x += bs[i].w + BASE.hgap;
    });
    const px = w / 2;
    const py = own.h / 2;
    const crosses = (gap: number) => {
      const top = own.h + gap;
      for (let i = 0; i < boxes.length; i++) {
        const c = boxes[i];
        const [x1, y1] = clipToBox(px, py, own.w, own.h, c.cx, top + c.h / 2);
        const [x2, y2] = clipToBox(c.cx, top + c.h / 2, c.w, c.h, px, py);
        for (let j = 0; j < boxes.length; j++) {
          if (j === i) continue;
          const o = boxes[j];
          // Grown by a few units: clear the neighbour visibly, at any scale.
          if (segHitsRect(x1, y1, x2, y2, { x: o.cx - o.w / 2, y: top, w: o.w, h: o.h }, -6)) return true;
        }
      }
      return false;
    };
    let gap = BASE.vgap;
    while (crosses(gap) && gap < BASE.vgap * 5) gap *= 1.15;
    return gap;
  };
  const blockOf = (v: NodeId): Block => {
    const cached = blocks.get(v);
    if (cached) return cached;
    const own = sizes[v].size;
    const kids = children[v];
    if (!kids.length) {
      const b = { w: own.w, h: own.h, rows: [] };
      blocks.set(v, b);
      return b;
    }
    const allLeaves = kids.every((k) => children[k].length === 0);
    const rows: NodeId[][] = [];
    if (allLeaves && kids.length > p.perRow) {
      for (let i = 0; i < kids.length; i += p.perRow) rows.push(kids.slice(i, i + p.perRow));
    } else rows.push(kids);
    let w = own.w;
    for (const row of rows) {
      const bs = row.map(blockOf);
      w = Math.max(w, bs.reduce((a, b) => a + b.w, 0) + (row.length - 1) * BASE.hgap);
    }
    const gap = rowGap(v, rows, w);
    gaps.set(v, gap);
    let h = own.h;
    for (const row of rows) h += gap + Math.max(...row.map((k) => blockOf(k).h));
    const b = { w, h, rows };
    blocks.set(v, b);
    return b;
  };

  const out = new Map<NodeId, Placed>();
  const place = (v: NodeId, x0: number, y0: number) => {
    const b = blockOf(v);
    const own = sizes[v];
    out.set(v, { cx: x0 + b.w / 2, cy: y0 + own.size.h / 2, size: own.size, kind: own.kind });
    const gap = gaps.get(v) ?? BASE.vgap;
    let y = y0 + own.size.h + gap;
    for (const row of b.rows) {
      const bs = row.map(blockOf);
      const rw = bs.reduce((a, c) => a + c.w, 0) + (row.length - 1) * BASE.hgap;
      let x = x0 + (b.w - rw) / 2;
      // Align the tops of a row's own boxes so the hosts line up.
      for (let i = 0; i < row.length; i++) {
        place(row[i], x, y);
        x += bs[i].w + BASE.hgap;
      }
      y += Math.max(...bs.map((c) => c.h)) + gap;
    }
  };
  let x = 0;
  for (const r of roots) {
    place(r, x, 0);
    x += blockOf(r).w + BASE.hgap * 2;
  }
  return out;
}

/**
 * Scale the hint coordinates until no two boxes overlap, keeping their
 * arrangement (left/right and above/below relations). The two axes may be
 * stretched by different amounts: of a few stretch ratios, the one whose
 * drawing fits `width × height` with the biggest tiles wins.
 */
function hintPositions(cluster: ClusterInfo, p: Params, width: number, height: number): Map<NodeId, Placed> {
  const items = cluster.nodes.map((node) => {
    const s = nodeSize(cluster, node.id, p.cols);
    return { id: node.id, hx: node.pos![0], hy: node.pos![1], size: s.size, kind: s.kind };
  });
  const byIndex = new Map(items.map((it, i) => [it.id, i]));

  const solve = (sx: number, sy: number) => {
    const pts = items.map((it) => ({ x: it.hx * sx, y: it.hy * sy }));
    let k = 0;
    for (let i = 0; i < items.length; i++)
      for (let j = i + 1; j < items.length; j++) {
        const a = items[i];
        const b = items[j];
        const dx = Math.abs(pts[i].x - pts[j].x);
        const dy = Math.abs(pts[i].y - pts[j].y);
        const needX = (a.size.w + b.size.w) / 2 + BASE.hgap;
        const needY = (a.size.h + b.size.h) / 2 + BASE.vgap * 0.75;
        const kx = dx > 1e-9 ? needX / dx : Number.POSITIVE_INFINITY;
        const ky = dy > 1e-9 ? needY / dy : Number.POSITIVE_INFINITY;
        const need = Math.min(kx, ky);
        if (Number.isFinite(need)) k = Math.max(k, need);
      }
    if (!(k > 0)) k = 1;
    const rect = (i: number, kk: number) => {
      const it = items[i];
      return { x: pts[i].x * kk - it.size.w / 2, y: pts[i].y * kk - it.size.h / 2, w: it.size.w, h: it.size.h };
    };
    const crossingsAt = (kk: number) => {
      let n = 0;
      for (const l of cluster.links) {
        const ia = byIndex.get(l.a)!;
        const ib = byIndex.get(l.b)!;
        const ra = rect(ia, kk);
        const rb = rect(ib, kk);
        const [x1, y1] = clipToBox(pts[ia].x * kk, pts[ia].y * kk, ra.w, ra.h, pts[ib].x * kk, pts[ib].y * kk);
        const [x2, y2] = clipToBox(pts[ib].x * kk, pts[ib].y * kk, rb.w, rb.h, pts[ia].x * kk, pts[ia].y * kk);
        for (let i = 0; i < items.length; i++) if (i !== ia && i !== ib && segHitsRect(x1, y1, x2, y2, rect(i, kk), 2)) n++;
      }
      return n;
    };
    // Spread further (up to 2.5×) if a link would otherwise run through a box
    // it does not connect: boxes keep their size, gaps grow.
    let crossings = crossingsAt(k);
    if (crossings > 0) {
      for (let kk = k * 1.08; kk <= k * 2.5; kk *= 1.08) {
        const c = crossingsAt(kk);
        if (c === 0) {
          k = kk;
          crossings = 0;
          break;
        }
      }
    }
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (let i = 0; i < items.length; i++) {
      const r = rect(i, k);
      minX = Math.min(minX, r.x);
      minY = Math.min(minY, r.y);
      maxX = Math.max(maxX, r.x + r.w);
      maxY = Math.max(maxY, r.y + r.h);
    }
    const fit = Math.min(width / (maxX - minX + 2 * BASE.margin), height / (maxY - minY + 2 * BASE.margin));
    return { pts, k, crossings, fit };
  };

  let best: ReturnType<typeof solve> | null = null;
  for (const r of [1, 1.25, 1.6, 2, 0.8, 0.625, 0.5]) {
    const cand = solve(Math.sqrt(r), 1 / Math.sqrt(r));
    const better =
      !best ||
      (cand.crossings === 0 && best.crossings > 0) ||
      ((cand.crossings === 0) === (best.crossings === 0) && cand.fit > best.fit * 1.03);
    if (better) best = cand;
  }
  const out = new Map<NodeId, Placed>();
  items.forEach((it, i) => out.set(it.id, { cx: best!.pts[i].x * best!.k, cy: best!.pts[i].y * best!.k, size: it.size, kind: it.kind }));
  return out;
}

function clipToBox(cx: number, cy: number, w: number, h: number, tx: number, ty: number): [number, number] {
  const dx = tx - cx;
  const dy = ty - cy;
  if (dx === 0 && dy === 0) return [cx, cy];
  const sx = dx !== 0 ? w / 2 / Math.abs(dx) : Number.POSITIVE_INFINITY;
  const sy = dy !== 0 ? h / 2 / Math.abs(dy) : Number.POSITIVE_INFINITY;
  const s = Math.min(sx, sy, 1);
  return [cx + dx * s, cy + dy * s];
}

function hasHints(cluster: ClusterInfo): boolean {
  return cluster.nodes.length > 0 && cluster.nodes.every((n) => Array.isArray(n.pos) && n.pos.length === 2);
}

/** Does segment (x1,y1)-(x2,y2) pass through the rectangle (shrunk by `inset`)? */
function segHitsRect(x1: number, y1: number, x2: number, y2: number, r: { x: number; y: number; w: number; h: number }, inset: number): boolean {
  const rx0 = r.x + inset;
  const ry0 = r.y + inset;
  const rx1 = r.x + r.w - inset;
  const ry1 = r.y + r.h - inset;
  if (rx1 <= rx0 || ry1 <= ry0) return false;
  // Liang–Barsky clip.
  let t0 = 0;
  let t1 = 1;
  const dx = x2 - x1;
  const dy = y2 - y1;
  const edges: [number, number][] = [
    [-dx, x1 - rx0],
    [dx, rx1 - x1],
    [-dy, y1 - ry0],
    [dy, ry1 - y1],
  ];
  for (const [pp, q] of edges) {
    if (pp === 0) {
      if (q < 0) return false;
    } else {
      const t = q / pp;
      if (pp < 0) t0 = Math.max(t0, t);
      else t1 = Math.min(t1, t);
      if (t0 > t1) return false;
    }
  }
  return true;
}

/** Links drawn through a box they do not connect (the drawing would lie about the topology). */
export function linkCrossings(lay: TopoLayout): number {
  let n = 0;
  for (const l of lay.links)
    for (const b of lay.nodes) if (b.id !== l.a && b.id !== l.b && segHitsRect(l.x1, l.y1, l.x2, l.y2, b, 2)) n++;
  return n;
}

function build(cluster: ClusterInfo, p: Params, width: number, height: number, maxScale: number, useHints = hasHints(cluster)): TopoLayout {
  const pos = useHints ? hintPositions(cluster, p, width, height) : treePositions(cluster, p);

  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const v of pos.values()) {
    minX = Math.min(minX, v.cx - v.size.w / 2);
    maxX = Math.max(maxX, v.cx + v.size.w / 2);
    minY = Math.min(minY, v.cy - v.size.h / 2);
    maxY = Math.max(maxY, v.cy + v.size.h / 2);
  }
  const bw = maxX - minX + 2 * BASE.margin;
  const bh = maxY - minY + 2 * BASE.margin;
  const scale = Math.max(0.05, Math.min(width / bw, height / bh, maxScale));
  const ox = (width - bw * scale) / 2 + (BASE.margin - minX) * scale;
  const oy = (height - bh * scale) / 2 + (BASE.margin - minY) * scale;

  const nodes: NodeBox[] = [];
  const byId = new Map<NodeId, NodeBox>();
  for (const node of cluster.nodes) {
    const v = pos.get(node.id)!;
    const w = v.size.w * scale;
    const h = v.size.h * scale;
    const x = ox + v.cx * scale - w / 2;
    const y = oy + v.cy * scale - h / 2;
    const tiles: TileBox[] = [];
    if (v.kind === 'host' && node.gpus.length) {
      const c = Math.max(1, Math.min(p.cols, node.gpus.length));
      node.gpus.forEach((slot, i) => {
        const col = i % c;
        const row = Math.floor(i / c);
        tiles.push({
          slot: slot.index,
          gpu: slot.gpu,
          worker: slot.worker,
          x: x + (BASE.pad + col * (BASE.tileW + BASE.tileGap)) * scale,
          y: y + (BASE.header + row * (BASE.tileH + BASE.tileGap)) * scale,
          w: BASE.tileW * scale,
          h: BASE.tileH * scale,
        });
      });
    }
    const box: NodeBox = { id: node.id, name: node.name, kind: v.kind, isGateway: node.id === cluster.gateway, x, y, w, h, tiles };
    nodes.push(box);
    byId.set(node.id, box);
  }

  const links: LinkPath[] = cluster.links.map((l) => {
    const A = byId.get(l.a)!;
    const B = byId.get(l.b)!;
    const ac = [A.x + A.w / 2, A.y + A.h / 2];
    const bc = [B.x + B.w / 2, B.y + B.h / 2];
    const [x1, y1] = clipToBox(ac[0], ac[1], A.w, A.h, bc[0], bc[1]);
    const [x2, y2] = clipToBox(bc[0], bc[1], B.w, B.h, ac[0], ac[1]);
    return { id: l.id, a: l.a, b: l.b, x1, y1, x2, y2 };
  });

  return { width, height, scale, tileW: BASE.tileW * scale, tileH: BASE.tileH * scale, nodes, links, byId };
}

/**
 * Lay out `cluster` in a `width × height` px box, choosing the tile grid that
 * maximises tile size. The scenario's position hints are followed unless, at
 * this size, they make a link run through a box it does not connect (then the
 * automatic tree layout is used if it has fewer such crossings), or they only
 * fit with tiles much smaller than the tree layout's.
 */
export function layoutTopology(cluster: ClusterInfo, width: number, height: number, maxScale = 1.15): TopoLayout {
  const maxG = Math.max(1, ...cluster.nodes.map((n) => n.gpus.length));
  const colOpts = [...new Set([1, 2, 3, 4, 6, 8, Math.ceil(Math.sqrt(maxG))].filter((c) => c <= maxG))];
  const leafCount = cluster.nodes.length;
  const rowOpts = [...new Set([leafCount, 3, 4, 5, 6, 8, 10].filter((r) => r <= leafCount && r > 0))];
  const pick = (hints: boolean): TopoLayout | null => {
    const all: TopoLayout[] = [];
    let best: TopoLayout | null = null;
    for (const cols of colOpts)
      for (const perRow of rowOpts) {
        const lay = build(cluster, { cols, perRow }, width, height, maxScale, hints);
        all.push(lay);
        // Prefer bigger tiles; break ties towards fewer rows (more readable links).
        if (!best || lay.scale > best.scale * 1.02) best = lay;
      }
    if (!best || linkCrossings(best) === 0) return best;
    // A slightly smaller drawing whose links do not run through other boxes reads better.
    let clean: TopoLayout | null = null;
    for (const lay of all) if (lay.scale >= best.scale * 0.8 && linkCrossings(lay) === 0 && (!clean || lay.scale > clean.scale * 1.02)) clean = lay;
    return clean ?? best;
  };
  if (hasHints(cluster)) {
    const hinted = pick(true);
    const tree = pick(false);
    if (hinted && tree) {
      const hx = linkCrossings(hinted);
      const tx = linkCrossings(tree);
      if (hx > 0 && tx < hx) return tree;
      // Hints that only fit with tiny, unreadable tiles: the tree draws the
      // same links with tiles almost twice as wide.
      if (tx === 0 && hinted.scale < tree.scale * 0.55) return tree;
    }
    if (hinted) return hinted;
  }
  return pick(false) ?? build(cluster, { cols: 2, perRow: 6 }, width, height, maxScale, false);
}

/** Polyline (box-edge to box-edge per hop) for a transfer along `links` from `from`. */
export function transferPolyline(lay: TopoLayout, from: NodeId, links: readonly LinkId[]): [number, number][] {
  const pts: [number, number][] = [];
  let cur = from;
  for (const id of links) {
    const lp = lay.links[id];
    if (!lp) break;
    if (lp.a === cur) {
      pts.push([lp.x1, lp.y1], [lp.x2, lp.y2]);
      cur = lp.b;
    } else {
      pts.push([lp.x2, lp.y2], [lp.x1, lp.y1]);
      cur = lp.a;
    }
  }
  return pts;
}

/** Point at fraction `f` (0..1) of the polyline's length. */
export function pointAlong(pts: readonly [number, number][], f: number): [number, number] {
  if (pts.length === 0) return [0, 0];
  if (pts.length === 1) return pts[0];
  let total = 0;
  const seg: number[] = [];
  for (let i = 1; i < pts.length; i++) {
    const d = Math.hypot(pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]);
    seg.push(d);
    total += d;
  }
  let target = Math.max(0, Math.min(1, f)) * total;
  for (let i = 0; i < seg.length; i++) {
    if (target <= seg[i] || i === seg.length - 1) {
      const t = seg[i] > 0 ? Math.min(1, target / seg[i]) : 1;
      return [pts[i][0] + (pts[i + 1][0] - pts[i][0]) * t, pts[i][1] + (pts[i + 1][1] - pts[i][1]) * t];
    }
    target -= seg[i];
  }
  return pts[pts.length - 1];
}
