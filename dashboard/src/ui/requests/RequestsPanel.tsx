// In-flight requests (from the snapshot) and recently finished ones (Done
// events + GET /api/sim/records). Both lists are windowed.

import { useMemo, useState } from 'react';
import type { RequestBrief, RequestPhase, RequestRecord } from '../../api/types';
import * as f from '../../lib/format';
import { PHASES, PHASE_ORDER } from '../../lib/semantics';
import { actions, useData, useUi } from '../../state/app';
import { SampledNote } from '../common/SampledNote';
import { useHeld } from '../common/useHeld';
import { Help } from '../common/Help';
import { Icon } from '../common/Icon';
import { VirtualList } from '../common/VirtualList';
import { Empty, PhaseChip, SegBar } from '../common/bits';

const ROW = 30;

/** A clickable table row that can contain other buttons (a <button> cannot). */
export function rowProps(onActivate: () => void) {
  return {
    role: 'button' as const,
    tabIndex: 0,
    onClick: onActivate,
    onKeyDown: (e: React.KeyboardEvent) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        onActivate();
      }
    },
  };
}

export function promptParts(r: { prompt_tokens: number; cached_tokens: number | null; prefilled_tokens: number }) {
  const cached = r.cached_tokens ?? 0;
  return [
    { value: cached, color: 'var(--c-cache)', label: 'cached' },
    { value: r.prefilled_tokens, color: 'var(--c-prefill)', label: 'prefilled' },
    { value: Math.max(0, r.prompt_tokens - cached - r.prefilled_tokens), color: 'transparent', label: 'to prefill' },
  ];
}

export function WorkerRef({ id }: { id: number | null }) {
  const name = useData((s) => (id !== null ? (s.session?.cluster.workers[id]?.name ?? `w${id}`) : null));
  if (id === null || name === null) return <span className="muted">—</span>;
  return (
    <button
      type="button"
      className="linklike"
      onClick={(e) => {
        e.stopPropagation();
        actions.select({ kind: 'worker', id });
      }}
    >
      {name}
    </button>
  );
}

export function RouteCell({ e, p, d }: { e: number | null; p: number | null; d: number | null }) {
  const workers = useData((s) => s.session?.cluster.workers);
  const name = (id: number | null) => (id === null ? '—' : (workers?.[id]?.name ?? `w${id}`));
  const hops = [e !== null ? name(e) : null, name(p), d !== null && d !== p ? name(d) : null].filter((x) => x !== null);
  return (
    <span className="route-cell" title={hops.join(' → ')}>
      {e !== null && (
        <>
          <WorkerRef id={e} />
          <span className="arrow">→</span>
        </>
      )}
      <WorkerRef id={p} />
      {d !== null && d !== p && (
        <>
          <span className="arrow">→</span>
          <WorkerRef id={d} />
        </>
      )}
    </span>
  );
}

export function RequestsPanel() {
  const [view, setView] = useState<'live' | 'done'>('live');
  const inFlight = useData((s) => s.snap?.totals.in_flight ?? 0);
  const doneCount = useData((s) => s.done.length);
  return (
    <div className="requests">
      <div className="panel-toolbar">
        <div className="seg" role="group" aria-label="Which requests">
          <button type="button" className={`seg-btn ${view === 'live' ? 'on' : ''}`} onClick={() => setView('live')}>
            In flight <span className="count">{f.int(inFlight)}</span>
          </button>
          <button type="button" className={`seg-btn ${view === 'done' ? 'on' : ''}`} onClick={() => setView('done')}>
            Finished <span className="count">{f.int(doneCount)}</span>
          </button>
        </div>
        <span className="muted small">Select a request to see where its time went and why it was routed where it was.</span>
      </div>
      {view === 'live' ? <LiveRequests /> : <DoneRequests />}
    </div>
  );
}

function PhaseSummary({ reqs, filter, setFilter }: { reqs: RequestBrief[]; filter: RequestPhase | null; setFilter: (p: RequestPhase | null) => void }) {
  const counts = useMemo(() => {
    const c = new Map<RequestPhase, number>();
    for (const r of reqs) c.set(r.phase, (c.get(r.phase) ?? 0) + 1);
    return c;
  }, [reqs]);
  const present = PHASE_ORDER.filter((p) => (counts.get(p) ?? 0) > 0);
  return (
    <div className="phase-summary">
      <SegBar
        height={8}
        total={Math.max(1, reqs.length)}
        parts={PHASE_ORDER.map((p) => ({ value: counts.get(p) ?? 0, color: PHASES[p].queued ? 'var(--c-wait)' : PHASES[p].stageVar, label: PHASES[p].label }))}
      />
      <div className="phase-legend">
        {present.map((p) => (
          <button key={p} type="button" className={`phase-filter ${filter === p ? 'on' : ''}`} onClick={() => setFilter(filter === p ? null : p)} title="Filter by phase">
            <PhaseChip phase={p} />
            <span className="count">{counts.get(p)}</span>
          </button>
        ))}
        {filter && (
          <button type="button" className="btn small ghost" onClick={() => setFilter(null)}>
            <Icon name="close" size={11} /> clear filter
          </button>
        )}
      </div>
    </div>
  );
}

function LiveRequests() {
  const reqs = useData((s) => s.snap?.requests ?? []);
  const total = useData((s) => s.snap?.totals.in_flight ?? 0);
  const now = useData((s) => s.snap?.now_us ?? 0);
  const selected = useUi((s) => (s.selection?.kind === 'request' ? s.selection.id : null));
  const [filter, setFilter] = useState<RequestPhase | null>(null);
  const rows = filter ? reqs.filter((r) => r.phase === filter) : reqs;
  if (!reqs.length) return <Empty>Nothing in flight right now.</Empty>;
  return (
    <>
      <PhaseSummary reqs={reqs} filter={filter} setFilter={setFilter} />
      {total > reqs.length && (
        <p className="muted small capnote">
          Showing the {reqs.length} oldest of {f.int(total)} in-flight requests (the server caps the snapshot).
        </p>
      )}
      <div className="rtable">
        <div className="rhead rrow-live">
          <span>Request</span>
          <span>Class · turn</span>
          <span>Phase</span>
          <span>Age</span>
          <span>Workers</span>
          <span>
            Prompt <Help term="cached-tokens" />
          </span>
          <span>Output</span>
          <span>
            TTFT <Help term="ttft" />
          </span>
        </div>
        <VirtualList
          count={rows.length}
          rowHeight={ROW}
          height={Math.min(420, Math.max(ROW * 4, rows.length * ROW))}
          ariaLabel="In-flight requests"
          renderRow={(i) => {
            const r = rows[i];
            return (
              <div {...rowProps(() => actions.select({ kind: 'request', id: r.id }))} className={`rrow rrow-live ${selected === r.id ? 'selected' : ''}`}>
                <span className="mono">{f.reqId(r.id)}</span>
                <span>
                  {r.class} · {r.turn}
                </span>
                <span>
                  <PhaseChip phase={r.phase} />
                </span>
                <span className="num">{f.us(now - r.arrival_us)}</span>
                <span>
                  <RouteCell e={r.encode_worker} p={r.prefill_worker} d={r.decode_worker} />
                </span>
                <span className="bar-cell" title={`${r.prompt_tokens} prompt tokens: ${r.cached_tokens ?? 0} cached, ${r.prefilled_tokens} prefilled`}>
                  <SegBar parts={promptParts(r)} total={r.prompt_tokens} height={6} />
                  <span className="num small">
                    {f.compact(r.prompt_tokens)}
                    {r.cached_tokens !== null && r.prompt_tokens > 0 && <span className="muted"> · {f.pct(r.cached_tokens / r.prompt_tokens)} hit</span>}
                  </span>
                </span>
                <span className="bar-cell" title={`${r.generated_tokens} of ${r.output_tokens} output tokens`}>
                  <SegBar parts={[{ value: r.generated_tokens, color: 'var(--c-decode)', label: 'generated' }]} total={r.output_tokens} height={6} />
                  <span className="num small">
                    {r.generated_tokens}/{r.output_tokens}
                  </span>
                </span>
                <span className="num">{r.first_token_us !== null ? f.us(r.first_token_us - r.arrival_us) : '—'}</span>
              </div>
            );
          }}
        />
      </div>
    </>
  );
}

function StatusTag({ r }: { r: RequestRecord }) {
  if (r.status === 'completed')
    return (
      <span className={`status-tag ${r.sla_ok ? 'status-good' : 'status-warning'}`} title={r.sla_ok ? 'Completed within SLA' : 'Completed, missed SLA'}>
        {r.sla_ok ? <Icon name="check" size={11} /> : <Icon name="alert" size={11} />} {r.sla_ok ? 'ok' : 'slow'}
      </span>
    );
  return (
    <span className="status-tag status-critical" title={r.error ?? r.status}>
      <Icon name="alert" size={11} /> {r.status}
    </span>
  );
}

function DoneRequests() {
  const live = useData((s) => s.done);
  // Newest first and fast-moving: hold the list still under the pointer so a row can be clicked.
  const [hover, setHover] = useState(false);
  const runId = useData((s) => s.session?.runId ?? null);
  const done = useHeld(live, hover, runId);
  const sla = useData((s) => s.session?.sla ?? null);
  const selected = useUi((s) => (s.selection?.kind === 'request' ? s.selection.id : null));
  const [only, setOnly] = useState<'all' | 'slow' | 'failed'>('all');
  const rows = useMemo(() => {
    const r = [...done].reverse();
    if (only === 'failed') return r.filter((x) => x.status !== 'completed');
    if (only === 'slow') return r.filter((x) => x.status === 'completed' && !x.sla_ok);
    return r;
  }, [done, only]);
  if (!done.length) return <Empty>No finished requests yet.</Empty>;
  return (
    <>
      <div className="panel-toolbar">
        <div className="seg" role="group" aria-label="Filter finished requests">
          {(['all', 'slow', 'failed'] as const).map((k) => (
            <button key={k} type="button" className={`seg-btn ${only === k ? 'on' : ''}`} onClick={() => setOnly(k)}>
              {k === 'all' ? 'All' : k === 'slow' ? 'Missed SLA' : 'Failed / rejected'}
            </button>
          ))}
        </div>
        <span className="muted small">
          Newest first · last {f.int(done.length)} kept{hover ? ' · held while the pointer is over the list' : ''}
        </span>
        <SampledNote what="finished requests" />
      </div>
      <div className="rtable" onPointerEnter={() => setHover(true)} onPointerLeave={() => setHover(false)}>
        <div className="rhead rrow-done">
          <span>Request</span>
          <span>Class · turn</span>
          <span>Status</span>
          <span>TTFT</span>
          <span>ITL mean</span>
          <span>E2E</span>
          <span>Cache hit</span>
          <span title="Prompt tokens in, output tokens out">Tok in → out</span>
          <span>Workers</span>
        </div>
        <VirtualList
          count={rows.length}
          rowHeight={ROW}
          height={Math.min(420, Math.max(ROW * 4, rows.length * ROW))}
          resetKey={only}
          ariaLabel="Finished requests"
          renderRow={(i) => {
            const r = rows[i];
            const ttftBad = sla && r.ttft_us !== null && r.ttft_us > sla.ttft_ms * 1000;
            const itlBad = sla && r.itl_mean_us !== null && r.itl_mean_us > sla.itl_ms * 1000;
            return (
              <div {...rowProps(() => actions.select({ kind: 'request', id: r.id }))} className={`rrow rrow-done ${selected === r.id ? 'selected' : ''}`}>
                <span className="mono">{f.reqId(r.id)}</span>
                <span>
                  {r.class} · {r.turn}
                </span>
                <span>
                  <StatusTag r={r} />
                </span>
                <span className={`num ${ttftBad ? 'bad' : ''}`}>{f.us(r.ttft_us)}</span>
                <span className={`num ${itlBad ? 'bad' : ''}`}>{f.us(r.itl_mean_us)}</span>
                <span className="num">{f.us(r.e2e_us)}</span>
                <span className="num">{r.prompt_tokens > 0 ? f.pct(r.cached_tokens / r.prompt_tokens) : '—'}</span>
                <span className="num">
                  {f.compact(r.prompt_tokens)} → {f.compact(r.output_tokens)}
                </span>
                <span>
                  <RouteCell e={r.encode_worker} p={r.prefill_worker} d={r.decode_worker} />
                </span>
              </div>
            );
          }}
        />
      </div>
    </>
  );
}
