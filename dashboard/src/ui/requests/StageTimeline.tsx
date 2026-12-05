// "Where did the time go?" — one horizontal bar of a request's stages plus a
// table of the same segments with durations and shares.

import * as f from '../../lib/format';
import { SEG_VAR } from '../../lib/semantics';
import type { StageTimeline } from '../../lib/timeline';

export function StageTimelineView({ tl, slaTtftMs }: { tl: StageTimeline; slaTtftMs?: number }) {
  const total = Math.max(1, tl.end - tl.start);
  const pos = (t: number) => `${((t - tl.start) / total) * 100}%`;
  const ttft = tl.ttftAt !== null ? tl.ttftAt - tl.start : null;
  const segs = tl.segments.filter((s) => s.end > s.start || s.kind !== 'wait');
  return (
    <div className="stl">
      <div className="stl-bar" role="img" aria-label={`Stage timeline, total ${f.us(total)}`}>
        {segs.map((s) => (
          <span
            key={s.key}
            className={`stl-seg stl-${s.kind}`}
            style={{ left: pos(s.start), width: `${Math.max(0, ((s.end - s.start) / total) * 100)}%`, background: SEG_VAR[s.kind] }}
            title={`${s.label}: ${f.us(s.end - s.start)}`}
          />
        ))}
        {tl.ttftAt !== null && tl.ttftAt >= tl.start && tl.ttftAt <= tl.end && (
          <span className={`stl-marker ${(tl.ttftAt - tl.start) / total > 0.75 ? 'flip' : ''}`} style={{ left: pos(tl.ttftAt) }}>
            <span className="stl-marker-label">first token{ttft !== null ? ` · ${f.us(ttft)}` : ''}</span>
          </span>
        )}
      </div>
      <div className="stl-axis">
        <span>arrival</span>
        <span>
          {tl.inFlight ? 'now' : 'finish'} · {f.us(total)}
        </span>
      </div>
      <table className="stl-table">
        <tbody>
          {segs.map((s) => {
            const dur = s.end - s.start;
            return (
              <tr key={s.key}>
                <td>
                  <span className="legend-swatch" style={{ background: SEG_VAR[s.kind], borderColor: SEG_VAR[s.kind] }} />
                </td>
                <td className="stl-label">{s.label}</td>
                <td className="num">{f.us(dur)}</td>
                <td className="num muted">{f.pct(dur / total)}</td>
              </tr>
            );
          })}
        </tbody>
        {ttft !== null && (
          <tfoot>
            <tr>
              <td />
              <td>
                <strong>TTFT</strong> (arrival → first token)
              </td>
              <td className="num">
                <strong>{f.us(ttft)}</strong>
              </td>
              <td className="num">
                {slaTtftMs !== undefined && (
                  <span className={`status-tag ${ttft <= slaTtftMs * 1000 ? 'status-good' : 'status-critical'}`}>
                    {ttft <= slaTtftMs * 1000 ? 'within SLA' : 'over SLA'}
                  </span>
                )}
              </td>
            </tr>
          </tfoot>
        )}
      </table>
    </div>
  );
}
