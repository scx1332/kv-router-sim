import { describe, expect, it } from 'vitest';
import type { ClusterInfo } from '../api/types';
import { buildCluster } from '../mock/cluster';
import { TEST_SCENARIOS } from '../mock/scenarios';
import { layoutTopology, pointAlong, transferPolyline, type TopoLayout } from './layout';

const SIZES: [number, number][] = [
  [1200, 480],
  [1600, 700],
  [700, 320],
  [380, 300],
];

function overlap(a: { x: number; y: number; w: number; h: number }, b: { x: number; y: number; w: number; h: number }) {
  const e = 0.5;
  return a.x + a.w - e > b.x && b.x + b.w - e > a.x && a.y + a.h - e > b.y && b.y + b.h - e > a.y;
}

function check(cluster: ClusterInfo, lay: TopoLayout, w: number, h: number) {
  const e = 0.5;
  for (const n of lay.nodes) {
    expect(n.x).toBeGreaterThanOrEqual(-e);
    expect(n.y).toBeGreaterThanOrEqual(-e);
    expect(n.x + n.w).toBeLessThanOrEqual(w + e);
    expect(n.y + n.h).toBeLessThanOrEqual(h + e);
    for (const t of n.tiles) {
      expect(t.x).toBeGreaterThanOrEqual(n.x - e);
      expect(t.y).toBeGreaterThanOrEqual(n.y - e);
      expect(t.x + t.w).toBeLessThanOrEqual(n.x + n.w + e);
      expect(t.y + t.h).toBeLessThanOrEqual(n.y + n.h + e);
    }
    for (let i = 0; i < n.tiles.length; i++) for (let j = i + 1; j < n.tiles.length; j++) expect(overlap(n.tiles[i], n.tiles[j])).toBe(false);
  }
  for (let i = 0; i < lay.nodes.length; i++)
    for (let j = i + 1; j < lay.nodes.length; j++) {
      const hit = overlap(lay.nodes[i], lay.nodes[j]);
      if (hit) throw new Error(`${lay.nodes[i].name} overlaps ${lay.nodes[j].name}`);
    }
  // Every worker has exactly one tile.
  const tiled = lay.nodes.flatMap((n) => n.tiles.map((t) => t.worker)).filter((x) => x !== null);
  expect(new Set(tiled).size).toBe(cluster.workers.length);
  expect(lay.links.length).toBe(cluster.links.length);
}

describe('topology layout', () => {
  for (const { id, scenario } of TEST_SCENARIOS) {
    it(`fits ${id} without overlaps at several sizes`, () => {
      const cluster = buildCluster(scenario);
      for (const [w, h] of SIZES) check(cluster, layoutTopology(cluster, w, h), w, h);
    });
  }

  it('keeps 40 GPUs readable on a laptop-sized panel', () => {
    const cluster = buildCluster(TEST_SCENARIOS.find((s) => s.id === 'rack-40')!.scenario);
    expect(cluster.workers.length).toBe(40);
    const lay = layoutTopology(cluster, 1000, 420);
    // Big enough for the "mini" tile: name, util strip and two bars.
    expect(lay.tileW).toBeGreaterThanOrEqual(44);
    expect(lay.tileH).toBeGreaterThanOrEqual(24);
  });

  it('gives a 3-PC cluster large tiles', () => {
    const cluster = buildCluster(TEST_SCENARIOS.find((s) => s.id === 'homelab-agg')!.scenario);
    const lay = layoutTopology(cluster, 1200, 460);
    expect(lay.tileW).toBeGreaterThanOrEqual(118);
  });

  it('follows pos hints when every node has one', () => {
    const cluster = buildCluster(TEST_SCENARIOS.find((s) => s.id === 'disagg-pd')!.scenario);
    expect(cluster.nodes.every((n) => n.pos)).toBe(true);
    const lay = layoutTopology(cluster, 1400, 600);
    const centre = (id: number) => {
      const b = lay.byId.get(id)!;
      return [b.x + b.w / 2, b.y + b.h / 2];
    };
    for (const a of cluster.nodes)
      for (const b of cluster.nodes) {
        if (a.pos![0] < b.pos![0] - 1e-9) expect(centre(a.id)[0]).toBeLessThan(centre(b.id)[0]);
        if (a.pos![1] < b.pos![1] - 1e-9) expect(centre(a.id)[1]).toBeLessThan(centre(b.id)[1]);
      }
  });

  it('builds a tree from the gateway without hints', () => {
    const cluster = buildCluster(TEST_SCENARIOS.find((s) => s.id === 'homelab-agg')!.scenario);
    const lay = layoutTopology(cluster, 1200, 480);
    const gw = lay.byId.get(cluster.gateway)!;
    for (const n of lay.nodes) if (n.id !== cluster.gateway) expect(n.y).toBeGreaterThan(gw.y);
  });

  it('routes transfers hop by hop and interpolates along them', () => {
    const cluster = buildCluster(TEST_SCENARIOS.find((s) => s.id === 'homelab-agg')!.scenario);
    const lay = layoutTopology(cluster, 1200, 480);
    const from = cluster.nodes.find((n) => n.name === 'pc-1')!.id;
    const to = cluster.nodes.find((n) => n.name === 'pc-3')!.id;
    const path = cluster.paths.links[from * cluster.paths.n + to];
    expect(path.length).toBe(2);
    const pts = transferPolyline(lay, from, path);
    expect(pts.length).toBe(4);
    const start = pointAlong(pts, 0);
    const end = pointAlong(pts, 1);
    const a = lay.byId.get(from)!;
    const b = lay.byId.get(to)!;
    expect(start[0]).toBeGreaterThanOrEqual(a.x - 1);
    expect(start[0]).toBeLessThanOrEqual(a.x + a.w + 1);
    expect(end[0]).toBeGreaterThanOrEqual(b.x - 1);
    expect(end[0]).toBeLessThanOrEqual(b.x + b.w + 1);
    expect(pointAlong([], 0.5)).toEqual([0, 0]);
    expect(pointAlong([[3, 4]], 0.5)).toEqual([3, 4]);
    expect(pointAlong([[0, 0], [10, 0]], 0.25)).toEqual([2.5, 0]);
  });
});
