// At high speed the server sends a sample of each update's events (failed /
// rejected requests and worker status changes are always kept; completed
// requests, routing decisions and transfers are reservoir-sampled). Feeds built
// from events must say so; totals, KPIs and charts come from snapshots and
// metrics and stay exact.

import * as f from '../../lib/format';
import { useData } from '../../state/app';

/** Drops reported in the last few seconds of wall time = the feed is being sampled now. */
const RECENT_MS = 3000;

export function SampledNote({ what }: { what: 'decisions' | 'finished requests' | 'events' }) {
  const dropped = useData((s) => s.dropped);
  const recent = useData((s) => s.lastDropWallMs !== null && performance.now() - s.lastDropWallMs < RECENT_MS);
  if (dropped <= 0) return null;
  return (
    <span
      className={`sampled-note ${recent ? 'on' : ''}`}
      title={`The server sends at most ~100 ${what} per update when the run is fast and drops the rest (failures and worker status changes are always kept). ${f.int(dropped)} events have not been sent this run. Totals, KPIs and charts are exact.`}
    >
      {recent ? `Sampled: the server sends a sample of ${what} at this speed` : `Sample: ${f.int(dropped)} events were not sent while the run was fast`}
    </span>
  );
}
