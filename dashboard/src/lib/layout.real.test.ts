import { describe, expect, it } from 'vitest';
import { buildCluster } from '../mock/cluster';
import { MOCK_SCENARIOS } from '../mock/scenarios';
import { layoutTopology, linkCrossings } from './layout';

describe('layout of the real presets', () => {
  for (const { id, scenario } of MOCK_SCENARIOS) {
    it(`${id}: no link runs through a box it does not connect`, () => {
      const cluster = buildCluster(scenario);
      for (const [w, h] of [
        [1000, 450],
        [1400, 420],
        [700, 600],
      ]) {
        const lay = layoutTopology(cluster, w, h);
        expect(linkCrossings(lay)).toBe(0);
      }
    });
  }
});
