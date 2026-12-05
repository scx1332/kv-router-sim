// Whole-run summary (GET /api/sim/summary): loaded automatically when a run
// finishes, on demand while it runs. Plus the banner that makes the finished
// state obvious and offers the next step.

import { useEffect } from 'react';
import type { RunSummary, StartRequest } from '../../api/types';
import * as f from '../../lib/format';
import { actions, useData } from '../../state/app';
import { Help } from '../common/Help';
import { Icon } from '../common/Icon';
import { Empty, RoleBadge } from '../common/bits';

/** Start the same scenario again with the router (kind + knobs) the run ended with. */
export function runAgainRequest(s: {
  meta: { scenarios: { id: string; name: string }[] } | null;
  scenario: StartRequest['scenario'];
  router: { kind: string; params: Record<string, number> } | null;
  routerSeed: number;
}): StartRequest {
  const id = s.meta?.scenarios.find((x) => x.name === s.scenario?.name)?.id ?? null;
  return {
    ...(id ? { scenario_id: id } : { scenario: s.scenario }),
    router: s.router ? { kind: s.router.kind, seed: s.routerSeed, params: { ...s.router.params } } : null,
  };
}

function useRunAgain() {
  const meta = useData((s) => s.meta);
  const scenario = useData((s) => s.session?.scenario ?? null);
  const router = useData((s) => s.snap?.router ?? null);
  const speed = useData((s) => s.run?.speed ?? null);
  return () => {
    if (!scenario) return;
    // Same seed, so the same requests: replaying at max would only reproduce
    // the summary, so a run that was at max is replayed at 20× to be watched.
    void actions.start({ ...runAgainRequest({ meta, scenario, router, routerSeed: scenario.router?.seed ?? 0 }), ...(speed === 0 ? { speed: 20 } : {}) });
  };
}

/** Switch tab and bring the tab panel into view (the banner sits above the topology). */
function showTab(tab: 'summary' | 'compare') {
  actions.setTab(tab);
  requestAnimationFrame(() => document.querySelector('.tabs')?.scrollIntoView({ behavior: 'smooth', block: 'start' }));
}

export function FinishedBanner() {
  const finished = useData((s) => s.run?.state === 'finished' || !!s.snap?.finished);
  const nowUs = useData((s) => s.snap?.now_us ?? 0);
  const totals = useData((s) => s.snap?.totals ?? null);
  const summary = useData((s) => (s.summary && s.summary.runId === s.session?.runId ? s.summary.data : null));
  const runAgain = useRunAgain();
  if (!finished) return null;
  return (
    <div className="finished-banner" role="status">
      <span className="fb-title">
        <Icon name="check" /> Run finished at {f.simClock(nowUs)}
      </span>
      <span className="fb-facts">
        {f.int(totals?.completed)} completed
        {totals && totals.failed + totals.rejected > 0 && (
          <>
            {' '}
            · <span className="critical-ink">{f.int(totals.failed + totals.rejected)} failed or rejected</span>
          </>
        )}
        {summary && (
          <>
            {' '}
            · TTFT p95 {f.ms(summary.ttft_ms.p95)} · SLA ok {f.pct(summary.sla_ok_ratio)} · cache hit {f.pct(summary.cache_hit_ratio)}
          </>
        )}
      </span>
      {/* Not "until you start one": an always-on server (serve --autostart) starts the next run by itself. */}
      <span className="fb-note muted small">Everything stays inspectable until the next run starts.</span>
      <span className="fb-actions">
        <button type="button" className="btn primary" onClick={() => showTab('summary')}>
          Run summary
        </button>
        <button type="button" className="btn" onClick={runAgain} title="Same scenario, router and knobs (same seed, so the same requests); a run that was at max is replayed at 20×">
          <Icon name="play" size={12} /> Run again
        </button>
        <button type="button" className="btn" onClick={() => showTab('compare')} title="Run this scenario headless under several routers">
          Compare routers
        </button>
        <button type="button" className="btn ghost" onClick={() => void actions.stop()} title="Unload the run and pick another scenario">
          New run…
        </button>
      </span>
    </div>
  );
}

export function SummaryPanel() {
  const runId = useData((s) => s.session?.runId ?? null);
  const finished = useData((s) => s.run?.state === 'finished' || !!s.snap?.finished);
  const entry = useData((s) => (s.summary && s.summary.runId === s.session?.runId ? s.summary : null));
  const nowUs = useData((s) => s.snap?.now_us ?? 0);
  const runAgain = useRunAgain();

  // Opening the tab mid-run fetches the summary so far.
  useEffect(() => {
    if (runId !== null && !entry) void actions.loadSummary();
  }, [runId, entry]);

  return (
    <div className="summary-panel">
      <div className="panel-toolbar">
        <span className="small">
          {finished ? (
            <strong>Whole run, finished</strong>
          ) : entry ? (
            <>
              Summary of the run so far, as of {f.simClock(entry.atUs)} <span className="muted">(now {f.simClock(nowUs)})</span>
            </>
          ) : (
            'Loading…'
          )}
        </span>
        {!finished && (
          <button type="button" className="btn" onClick={() => void actions.loadSummary()}>
            Refresh
          </button>
        )}
        {finished && (
          <button type="button" className="btn" onClick={runAgain}>
            <Icon name="play" size={12} /> Run again
          </button>
        )}
      </div>
      {entry ? <SummaryBody s={entry.data} /> : <Empty>No summary yet.</Empty>}
    </div>
  );
}

function Stat({ label, term, value, sub }: { label: string; term?: string; value: string; sub?: string }) {
  return (
    <div className="sum-stat">
      <span className="sum-label">
        {label} {term && <Help term={term} />}
      </span>
      <span className="sum-value">{value}</span>
      {sub && <span className="sum-sub muted">{sub}</span>}
    </div>
  );
}

function SummaryBody({ s }: { s: RunSummary }) {
  const workers = useData((st) => st.session?.cluster.workers ?? []);
  const descriptor = useData((st) => st.meta?.routers.find((r) => r.kind === s.router.kind) ?? null);
  const sla = useData((st) => st.session?.sla ?? null);
  const t = s.totals;
  const hit = t.prompt_tokens > 0 ? t.cached_tokens / t.prompt_tokens : null;
  const changed = descriptor ? descriptor.params.filter((p) => s.router.params[p.name] !== undefined && s.router.params[p.name] !== p.default) : [];
  const maxOut = Math.max(1, ...s.workers.map((w) => w.output_tokens));
  const maxPre = Math.max(1, ...s.workers.map((w) => w.prefill_tokens + w.cached_tokens));
  return (
    <div className="summary-body">
      <p className="small">
        <strong>{s.scenario}</strong> · router <code>{s.router.kind}</code>
        {changed.length > 0 ? (
          <>
            {' '}
            with{' '}
            {changed.map((p) => (
              <code key={p.name} className="knob-chip">
                {p.name} = {f.num(s.router.params[p.name], 4)}
              </code>
            ))}
          </>
        ) : (
          <span className="muted"> (default knobs)</span>
        )}{' '}
        · {f.num(s.sim_duration_s, 4)} simulated s
      </p>

      <div className="sum-grid">
        <Stat label="Completed" term="in-flight" value={f.int(t.completed)} sub={`of ${f.int(t.arrived)} arrived · ${f.int(t.sessions_started)} sessions`} />
        <Stat label="Failed / rejected" term="rejected" value={`${f.int(t.failed)} / ${f.int(t.rejected)}`} sub={t.in_flight ? `${f.int(t.in_flight)} still in flight` : undefined} />
        <Stat label="SLA ok" term="sla" value={f.pct(s.sla_ok_ratio)} sub={sla ? `TTFT ≤ ${f.ms(sla.ttft_ms)}, ITL ≤ ${f.ms(sla.itl_ms)}` : undefined} />
        <Stat label="Goodput" term="goodput" value={`${f.num(s.goodput_rps, 3)}/s`} sub={`of ${f.num(s.requests_per_s, 3)} completed/s`} />
        <Stat label="Output tok/s" term="throughput" value={f.compact(s.output_tps)} sub={`${f.compact(t.output_tokens)} tokens`} />
        <Stat label="Cache hit" term="cache-hit" value={f.pct(s.cache_hit_ratio)} sub={hit !== null ? `${f.compact(t.cached_tokens)} of ${f.compact(t.prompt_tokens)} prompt tok` : undefined} />
        {t.kv_transfer_bytes > 0 && <Stat label="KV transferred" term="kv-transfer" value={f.bytes(t.kv_transfer_bytes)} />}
      </div>

      <table className="table compact sum-lat">
        <thead>
          <tr>
            <th>Latency</th>
            <th className="num">mean</th>
            <th className="num">p50</th>
            <th className="num">p95</th>
            <th className="num">p99</th>
            <th className="num">max</th>
            <th className="num">samples</th>
          </tr>
        </thead>
        <tbody>
          {(
            [
              ['TTFT', 'ttft', s.ttft_ms, sla?.ttft_ms],
              ['ITL', 'itl', s.itl_ms, sla?.itl_ms],
              ['E2E', 'e2e', s.e2e_ms, undefined],
            ] as const
          ).map(([label, term, p, target]) => (
            <tr key={label}>
              <td>
                {label} <Help term={term} />
              </td>
              {(['mean', 'p50', 'p95', 'p99', 'max'] as const).map((k) => (
                <td key={k} className={`num ${target !== undefined && p.count > 0 && p[k] > target ? 'over' : ''}`}>
                  {p.count ? f.ms(p[k]) : '—'}
                </td>
              ))}
              <td className="num muted">{f.int(p.count)}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {sla && <p className="muted small">Red: above the scenario's SLA target. Percentiles here are exact over the whole run.</p>}

      <h3>
        Per worker <Help term="worker" />
      </h3>
      <table className="table compact sum-workers">
        <thead>
          <tr>
            <th>Worker</th>
            <th className="num">Completed</th>
            <th>Output tokens</th>
            <th>Prompt tokens: computed + cached</th>
            <th className="num" title="Fraction of the run the card spent stepping (not a saturation signal)">
              Busy <Help term="utilisation" />
            </th>
          </tr>
        </thead>
        <tbody>
          {s.workers.map((w) => {
            const info = workers[w.worker];
            const pre = w.prefill_tokens + w.cached_tokens;
            return (
              <tr key={w.worker} onClick={() => actions.select({ kind: 'worker', id: w.worker })} className="clickable">
                <td>
                  {info && <RoleBadge role={info.role} compact />} {w.name}
                </td>
                <td className="num">{info?.role === 'prefill' ? <span className="muted" title="Prefill-only workers hand requests to a decode worker, which counts the completion">—</span> : f.int(w.completed)}</td>
                <td>
                  <span className="sum-bar">
                    <span style={{ width: `${(w.output_tokens / maxOut) * 100}%`, background: 'var(--c-decode)' }} />
                  </span>
                  <span className="num small">{f.compact(w.output_tokens)}</span>
                </td>
                <td>
                  <span className="sum-bar">
                    <span style={{ width: `${(w.prefill_tokens / maxPre) * 100}%`, background: 'var(--c-prefill)' }} />
                    <span style={{ width: `${(w.cached_tokens / maxPre) * 100}%`, background: 'var(--c-cache)' }} />
                  </span>
                  <span className="num small">
                    {f.compact(w.prefill_tokens)} + {f.compact(w.cached_tokens)}
                    {pre > 0 && <span className="muted"> ({f.pct(w.cached_tokens / pre)} hit)</span>}
                  </span>
                </td>
                <td className="num">{f.pct(w.util)}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
