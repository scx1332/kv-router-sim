// Inspector view of one request: its stage timeline (where the time went),
// token accounting and every routing decision taken for it.

import { useMemo } from 'react';
import type { RoutedEvent } from '../../api/types';
import * as f from '../../lib/format';
import { liveTimeline, recordTimeline } from '../../lib/timeline';
import { actions, useData } from '../../state/app';
import { Help } from '../common/Help';
import { Empty, KV, PhaseChip, SegBar, StageChip } from '../common/bits';
import { RouteCell, WorkerRef, promptParts } from './RequestsPanel';
import { StageTimelineView } from './StageTimeline';

export function RequestDetail({ id }: { id: number }) {
  const live = useData((s) => s.snap?.requests.find((r) => r.id === id) ?? null);
  const rec = useData((s) => s.done.find((r) => r.id === id) ?? null);
  const now = useData((s) => s.snap?.now_us ?? 0);
  const sla = useData((s) => s.session?.sla ?? null);
  const blockSize = useData((s) => s.session?.cluster.kv_block_size ?? 0);
  const routedAll = useData((s) => s.routed);
  const routed = useMemo(() => routedAll.filter((e) => e.request === id), [routedAll, id]);
  const tl = useMemo(() => (rec ? recordTimeline(rec) : live ? liveTimeline(live, now) : null), [rec, live, now]);

  if (!live && !rec) {
    return (
      <Empty>
        Request {f.reqId(id)} is no longer in view: it finished before the dashboard kept a record of it, or it is beyond the snapshot cap.
      </Empty>
    );
  }
  const prompt = rec?.prompt_tokens ?? live!.prompt_tokens;
  const cached = rec ? rec.cached_tokens : live!.cached_tokens;

  return (
    <div className="detail">
      <header className="detail-head">
        <h2>
          Request <span className="mono">{f.reqId(id)}</span>
        </h2>
        <div className="detail-sub">
          {(rec ?? live)!.class} · session s{(rec ?? live)!.session} · turn {(rec ?? live)!.turn}
          {live && !rec && (
            <>
              {' '}
              · <PhaseChip phase={live.phase} />
            </>
          )}
          {rec && (
            <span className={`status-tag ${rec.status === 'completed' ? (rec.sla_ok ? 'status-good' : 'status-warning') : 'status-critical'}`}>
              {rec.status}
              {rec.status === 'completed' ? (rec.sla_ok ? ' · SLA ok' : ' · missed SLA') : ''}
            </span>
          )}
        </div>
        {rec?.error && <div className="error-line">{rec.error}</div>}
      </header>

      <section className="detail-section">
        <h3>
          Where the time went <Help term="ttft" />
        </h3>
        {tl && <StageTimelineView tl={tl} slaTtftMs={sla?.ttft_ms} />}
        {live && !rec && <p className="muted small">In flight: only the current phase is known until the request finishes and its full timeline arrives.</p>}
      </section>

      <section className="detail-section">
        <h3>Tokens & workers</h3>
        <dl className="kv-list">
          <KV
            k="Prompt"
            help={<Help term="cached-tokens" />}
            v={
              <>
                {f.int(prompt)} tok
                {blockSize > 0 && <span className="muted"> = {f.int(Math.floor(prompt / blockSize))} full blocks</span>}
                {cached !== null && (
                  <>
                    {' '}
                    · <strong>{f.int(cached)}</strong> cached ({f.pct(prompt ? cached / prompt : null)})
                  </>
                )}
              </>
            }
          />
          {live && !rec && (
            <KV
              k="Prefill progress"
              v={
                <span className="bar-inline">
                  <SegBar parts={promptParts(live)} total={live.prompt_tokens} height={6} />
                  <span className="small">{f.int(live.prefilled_tokens)} computed</span>
                </span>
              }
            />
          )}
          <KV
            k="Output"
            v={
              live && !rec ? (
                <span className="bar-inline">
                  <SegBar parts={[{ value: live.generated_tokens, color: 'var(--c-decode)', label: 'generated' }]} total={live.output_tokens} height={6} />
                  <span className="small">
                    {live.generated_tokens} / {live.output_tokens} tok
                  </span>
                </span>
              ) : (
                `${f.int(rec!.output_tokens)} tok`
              )
            }
          />
          {rec && rec.images > 0 && <KV k="Images" v={rec.images} />}
          <KV k="Route" v={<RouteCell e={(rec ?? live)!.encode_worker} p={(rec ?? live)!.prefill_worker} d={(rec ?? live)!.decode_worker} />} />
          {rec && rec.kv_transfer_bytes > 0 && <KV k="KV transferred" help={<Help term="disaggregated" />} v={f.bytes(rec.kv_transfer_bytes)} />}
          {rec && (
            <>
              <KV
                k="TTFT"
                v={
                  <>
                    {f.us(rec.ttft_us)}
                    {sla && <span className="muted"> (SLA {f.ms(sla.ttft_ms)})</span>}
                  </>
                }
              />
              <KV
                k="ITL mean / max"
                help={<Help term="itl" />}
                v={
                  <>
                    {f.us(rec.itl_mean_us)} / {f.us(rec.itl_max_us)}
                    {sla && <span className="muted"> (SLA {f.ms(sla.itl_ms)} mean)</span>}
                  </>
                }
              />
              <KV k="End-to-end" v={f.us(rec.e2e_us)} />
            </>
          )}
        </dl>
      </section>

      <section className="detail-section">
        <h3>
          Routing decisions <Help term="route-stage" />
        </h3>
        {routed.length === 0 ? (
          <p className="muted small">None kept for this request (the decision feed holds the most recent {f.int(1500)} decisions).</p>
        ) : (
          <ul className="decision-mini">
            {routed.map((e) => (
              <DecisionMini key={`${e.stage}:${e.at_us}`} e={e} />
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}

function DecisionMini({ e }: { e: RoutedEvent }) {
  const n = e.explain?.candidates.length ?? 0;
  return (
    <li>
      <StageChip stage={e.stage} />
      <span className="muted">{f.simClock(e.at_us, 3)}</span>
      <span>
        → {e.worker !== null ? <WorkerRef id={e.worker} /> : <span className="status-tag status-critical">rejected</span>}
      </span>
      <span className="muted small">
        {e.explain?.policy ?? ''} · {n} candidate{n === 1 ? '' : 's'}
      </span>
      {e.explain && (
        <button type="button" className="btn small" onClick={() => actions.select({ kind: 'decision', ev: e })}>
          Why?
        </button>
      )}
    </li>
  );
}
