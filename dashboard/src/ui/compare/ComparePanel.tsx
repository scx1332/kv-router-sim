// Router comparison: the same scenario (and seed) run headless once per
// router via POST /api/compare, summaries side by side.

import { useState } from 'react';
import type { CompareResponse, RouterConfig, RunSummary } from '../../api/types';
import { ApiRequestError } from '../../api/backend';
import * as f from '../../lib/format';
import { actions, useData } from '../../state/app';
import { createStore, useSelector } from '../../state/store';
import { Help } from '../common/Help';
import { Icon } from '../common/Icon';
import { Empty } from '../common/bits';

interface MetricDef {
  key: string;
  label: string;
  term: string;
  get: (r: RunSummary) => number;
  fmt: (v: number) => string;
  better: 'lower' | 'higher';
}

export const COMPARE_METRICS: MetricDef[] = [
  { key: 'ttft95', label: 'TTFT p95', term: 'ttft', get: (r) => r.ttft_ms.p95, fmt: (v) => f.ms(v), better: 'lower' },
  { key: 'ttft50', label: 'TTFT p50', term: 'ttft', get: (r) => r.ttft_ms.p50, fmt: (v) => f.ms(v), better: 'lower' },
  { key: 'itl95', label: 'ITL p95', term: 'itl', get: (r) => r.itl_ms.p95, fmt: (v) => f.ms(v), better: 'lower' },
  { key: 'tps', label: 'Output tok/s', term: 'throughput', get: (r) => r.output_tps, fmt: (v) => f.compact(v), better: 'higher' },
  { key: 'goodput', label: 'Goodput', term: 'goodput', get: (r) => r.goodput_rps, fmt: (v) => `${f.num(v, 3)} req/s`, better: 'higher' },
  { key: 'hit', label: 'Cache hit', term: 'cache-hit', get: (r) => r.cache_hit_ratio, fmt: (v) => f.pct(v), better: 'higher' },
];

export function bestIndex(runs: RunSummary[], m: MetricDef): number {
  let best = -1;
  runs.forEach((r, i) => {
    const v = m.get(r);
    if (!Number.isFinite(v)) return;
    if (best < 0) best = i;
    else if (m.better === 'lower' ? v < m.get(runs[best]) : v > m.get(runs[best])) best = i;
  });
  return best;
}

/** Server limits for POST /api/compare. */
export const MAX_DURATION_S = 3600;
export const MAX_ROUTERS = 12;

interface CompareRun {
  busy: boolean;
  error: string | null;
  result: { res: CompareResponse; ms: number; scenario: string; duration: number } | null;
}

/** Survives tab switches: a comparison can take a while and should not be lost. */
const compareStore = createStore<CompareRun>({ busy: false, error: null, result: null });

export function ComparePanel() {
  const meta = useData((s) => s.meta);
  const currentName = useData((s) => s.session?.scenario.name ?? null);
  const liveRouter = useData((s) => s.snap?.router ?? null);
  const defaultScenario = meta?.scenarios.find((s) => s.name === currentName)?.id ?? meta?.scenarios[0]?.id ?? '';
  const [scenarioId, setScenarioId] = useState<string>(defaultScenario);
  const [kinds, setKinds] = useState<string[]>(() => {
    const avail = meta?.routers.map((r) => r.kind) ?? [];
    const want = ['round-robin', 'least-loaded', 'kv'].filter((k) => avail.includes(k));
    return want.length ? want : avail.slice(0, 3);
  });
  const [duration, setDuration] = useState(60);
  const [seed, setSeed] = useState<string>('');
  const { busy, error, result } = useSelector(compareStore, (s) => s);

  if (!meta) return <Empty>Loading routers…</Empty>;

  const run = async () => {
    compareStore.set({ ...compareStore.get(), busy: true, error: null });
    const t0 = performance.now();
    const routers: RouterConfig[] = kinds.map((k) => {
      const d = meta.routers.find((r) => r.kind === k);
      const params: Record<string, number> = {};
      for (const p of d?.params ?? []) params[p.name] = p.default;
      // The live router's tuned knobs are compared as-is.
      if (liveRouter && liveRouter.kind === k) Object.assign(params, liveRouter.params);
      return { kind: k, seed: 0, params };
    });
    try {
      const res = await actions.compare({
        scenario_id: scenarioId,
        routers,
        duration_s: duration,
        seed: seed.trim() === '' ? null : Number(seed),
      });
      const result = { res, ms: performance.now() - t0, scenario: meta.scenarios.find((s) => s.id === scenarioId)?.name ?? scenarioId, duration };
      compareStore.set({ busy: false, error: null, result });
    } catch (e) {
      const status = e instanceof ApiRequestError ? e.status : 0;
      const msg = e instanceof Error ? e.message : String(e);
      const error = status === 503 ? `The server gave up on this comparison: ${msg}` : msg;
      compareStore.set({ ...compareStore.get(), busy: false, error });
    }
  };

  return (
    <div className="compare">
      <div className="compare-form">
        <label className="field">
          <span>Scenario</span>
          <select value={scenarioId} onChange={(e) => setScenarioId(e.target.value)}>
            {meta.scenarios.map((s) => (
              <option key={s.id} value={s.id}>
                {s.name}
              </option>
            ))}
          </select>
        </label>
        <fieldset className="field routers-pick">
          <legend>Routers</legend>
          {meta.routers.map((r) => (
            <label key={r.kind} className="check" title={r.description}>
              <input
                type="checkbox"
                checked={kinds.includes(r.kind)}
                disabled={!kinds.includes(r.kind) && kinds.length >= MAX_ROUTERS}
                onChange={(e) => setKinds((ks) => (e.target.checked ? [...ks, r.kind] : ks.filter((k) => k !== r.kind)))}
              />
              {r.title}
            </label>
          ))}
        </fieldset>
        <label className="field narrow">
          <span>Duration (sim s)</span>
          <input
            type="number"
            min={5}
            max={MAX_DURATION_S}
            step={5}
            value={duration}
            onChange={(e) => setDuration(Math.min(MAX_DURATION_S, Math.max(1, Number(e.target.value) || 60)))}
          />
        </label>
        <label className="field narrow">
          <span>Seed</span>
          <input type="number" placeholder="scenario" value={seed} onChange={(e) => setSeed(e.target.value)} />
        </label>
        <button type="button" className="btn primary" disabled={busy || kinds.length === 0} onClick={run}>
          {busy ? 'Running…' : `Compare ${kinds.length} router${kinds.length === 1 ? '' : 's'}`}
        </button>
      </div>
      <p className="muted small">
        Runs the scenario headless once per router with the same seed, so every router sees exactly the same arrivals (arrivals stop after the duration, then
        in-flight requests drain). Knobs: descriptor defaults, or the live values for the router currently running. The server runs one comparison at a time
        (others wait), at most {MAX_ROUTERS} routers and {MAX_DURATION_S} simulated seconds, each run within a wall-clock budget.
      </p>
      {error && (
        <div className="error-line">
          <Icon name="alert" /> {error}
        </div>
      )}
      {result && <CompareResults {...result} />}
    </div>
  );
}

function CompareResults({ res, ms, scenario, duration }: { res: CompareResponse; ms: number; scenario: string; duration: number }) {
  const runs = res.runs;
  if (!runs.length) return <Empty>No runs returned.</Empty>;
  return (
    <div className="compare-results">
      <p className="small">
        <strong>{scenario}</strong> · {duration} s of arrivals per router · computed in {f.ms(ms)} of wall time
      </p>
      <div className="compare-bars">
        {COMPARE_METRICS.map((m) => {
          const vals = runs.map(m.get);
          const max = Math.max(...vals.filter(Number.isFinite), 1e-9);
          const best = bestIndex(runs, m);
          return (
            <figure key={m.key} className="cbar-card">
              <figcaption>
                {m.label} <Help term={m.term} />
                <span className="muted small"> · {m.better} is better</span>
              </figcaption>
              {runs.map((r, i) => (
                <div key={i} className={`cbar-row ${i === best ? 'best' : ''}`}>
                  <span className="cbar-name">{r.router.kind}</span>
                  <span className="cbar-track">
                    <span style={{ width: `${Math.max(0, (vals[i] / max) * 100)}%` }} />
                  </span>
                  <span className="cbar-val num">
                    {m.fmt(vals[i])}
                    {i === best && (
                      <span className="best-tag" title="Best of this comparison">
                        <Icon name="check" size={10} /> best
                      </span>
                    )}
                  </span>
                </div>
              ))}
            </figure>
          );
        })}
      </div>
      <div className="table-wrap">
        <table className="table">
          <thead>
            <tr>
              <th>Router</th>
              <th className="num">Completed</th>
              <th className="num">Failed + rejected</th>
              <th className="num">TTFT p50</th>
              <th className="num">TTFT p95</th>
              <th className="num">ITL p50</th>
              <th className="num">ITL p95</th>
              <th className="num">E2E p50</th>
              <th className="num">Out tok/s</th>
              <th className="num">Req/s</th>
              <th className="num">Goodput</th>
              <th className="num">Cache hit</th>
              <th className="num">SLA ok</th>
            </tr>
          </thead>
          <tbody>
            {runs.map((r, i) => (
              <tr key={i}>
                <td>
                  <strong>{r.router.kind}</strong>
                  {Object.keys(r.router.params).length > 0 && (
                    <div className="muted small params-line">
                      {Object.entries(r.router.params)
                        .map(([k, v]) => `${k}=${f.num(v, 3)}`)
                        .join(' ')}
                    </div>
                  )}
                </td>
                <td className="num">{f.int(r.totals.completed)}</td>
                <td className="num">{f.int(r.totals.failed + r.totals.rejected)}</td>
                <td className="num">{f.ms(r.ttft_ms.p50)}</td>
                <td className="num">{f.ms(r.ttft_ms.p95)}</td>
                <td className="num">{f.ms(r.itl_ms.p50)}</td>
                <td className="num">{f.ms(r.itl_ms.p95)}</td>
                <td className="num">{f.ms(r.e2e_ms.p50)}</td>
                <td className="num">{f.compact(r.output_tps)}</td>
                <td className="num">{f.num(r.requests_per_s, 3)}</td>
                <td className="num">{f.num(r.goodput_rps, 3)}</td>
                <td className="num">{f.pct(r.cache_hit_ratio)}</td>
                <td className="num">{f.pct(r.sla_ok_ratio)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
