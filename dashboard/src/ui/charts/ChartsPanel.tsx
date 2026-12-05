// Time-series small multiples from MetricsPoints. One window filter above
// all charts; simulated time on every x axis; SLA targets as reference lines.

import { useMemo, useState, type ReactNode } from 'react';
import type { MetricsPoint } from '../../api/types';
import * as f from '../../lib/format';
import { actions, useData, useUi } from '../../state/app';
import { Help } from '../common/Help';
import { Empty } from '../common/bits';
import { TimeChart, type SeriesSpec } from './TimeChart';
import { WorkerHeatmap } from './WorkerHeatmap';

const WINDOWS: { s: number; label: string }[] = [
  { s: 60, label: '1 min' },
  { s: 300, label: '5 min' },
  { s: 900, label: '15 min' },
  { s: 0, label: 'all' },
];

function Card({ title, term, children, note }: { title: string; term?: string; children: ReactNode; note?: ReactNode }) {
  return (
    <figure className="chart-card">
      <figcaption>
        <span className="chart-title">{title}</span>
        {term && <Help term={term} />}
        {note && <span className="chart-note">{note}</span>}
      </figcaption>
      {children}
    </figure>
  );
}

function col(points: MetricsPoint[], fn: (p: MetricsPoint) => number | null) {
  return points.map(fn);
}

export function ChartsPanel() {
  const metrics = useData((s) => s.metrics);
  const session = useData((s) => s.session);
  const windowS = useUi((s) => s.chartWindowS);
  const [table, setTable] = useState(false);

  const pts = useMemo(() => {
    if (!metrics.length || windowS === 0) return metrics;
    const tEnd = metrics[metrics.length - 1].t_us;
    const from = tEnd - windowS * 1e6;
    let i = metrics.length - 1;
    while (i > 0 && metrics[i - 1].t_us > from) i--;
    return metrics.slice(i);
  }, [metrics, windowS]);

  const ivS = (session?.engine.sample_interval_us ?? 1e6) / 1e6;
  const x = useMemo(() => pts.map((p) => p.t_us / 1e6), [pts]);
  const sla = session?.sla;
  const showKv = !!session && (session.disaggregated || session.hasEncode);

  const d = useMemo(() => {
    const lat = (sel: (p: MetricsPoint) => MetricsPoint['ttft_ms'], k: 'p50' | 'p95') => col(pts, (p) => (sel(p).count > 0 ? sel(p)[k] : null));
    return {
      ttft: [x, lat((p) => p.ttft_ms, 'p50'), lat((p) => p.ttft_ms, 'p95')],
      itl: [x, lat((p) => p.itl_ms, 'p50'), lat((p) => p.itl_ms, 'p95')],
      e2e: [x, lat((p) => p.e2e_ms, 'p50'), lat((p) => p.e2e_ms, 'p95')],
      tps: [x, col(pts, (p) => p.output_tps)],
      ptps: [x, col(pts, (p) => p.prefill_tps)],
      rps: [x, col(pts, (p) => p.arrivals / ivS), col(pts, (p) => p.completions / ivS), col(pts, (p) => p.failures / ivS)],
      ratio: [x, col(pts, (p) => p.cache_hit_ratio), col(pts, (p) => p.sla_ok_ratio)],
      gauges: [x, col(pts, (p) => p.in_flight), col(pts, (p) => p.queued)],
      kv: [x, col(pts, (p) => p.kv_transfer_bytes / ivS)],
    };
  }, [pts, x, ivS]);

  const ttftRef = useMemo(() => (sla ? [{ value: sla.ttft_ms, label: `SLA ${f.ms(sla.ttft_ms)}` }] : []), [sla]);
  const itlRef = useMemo(() => (sla ? [{ value: sla.itl_ms, label: `SLA ${f.ms(sla.itl_ms)}` }] : []), [sla]);

  if (!session) return null;
  if (!metrics.length) {
    return <Empty>No metrics yet. The first point arrives after one sample interval ({f.us(session.engine.sample_interval_us)} of simulated time).</Empty>;
  }

  const S = (label: string, colorVar: string): SeriesSpec => ({ label, colorVar });
  return (
    <div className="charts">
      <div className="charts-head">
        <div className="seg" role="group" aria-label="Time window">
          {WINDOWS.map((w) => (
            <button key={w.s} type="button" className={`seg-btn ${windowS === w.s ? 'on' : ''}`} onClick={() => actions.setChartWindow(w.s)}>
              {w.label}
            </button>
          ))}
        </div>
        <span className="muted small">
          x axis: simulated time · one point per {f.us(session.engine.sample_interval_us)} · hover any chart to read all of them at that moment
        </span>
        <button type="button" className={`btn small ${table ? 'active' : ''}`} onClick={() => setTable((t) => !t)}>
          {table ? 'Charts' : 'Table view'}
        </button>
      </div>
      {table ? (
        <MetricsTable points={pts} ivS={ivS} />
      ) : (
        <div className="chart-grid">
          <Card title="Time to first token" term="ttft" note="ms, per interval">
            <TimeChart ariaLabel="TTFT p50 and p95" series={[S('p50', '--ttft-p50'), S('p95', '--ttft-p95')]} data={d.ttft} fmt={f.ms} refLines={ttftRef} />
          </Card>
          <Card title="Inter-token latency" term="itl" note="ms, per interval">
            <TimeChart ariaLabel="ITL p50 and p95" series={[S('p50', '--itl-p50'), S('p95', '--itl-p95')]} data={d.itl} fmt={f.ms} refLines={itlRef} />
          </Card>
          <Card title="Output tokens / s" term="throughput">
            <TimeChart ariaLabel="Output tokens per second" series={[S('output', '--c-decode')]} data={d.tps} fmt={(v) => f.compact(v)} />
          </Card>
          <Card title="Prefill tokens / s" term="prefill" note="computed, excludes cached">
            <TimeChart ariaLabel="Prefill tokens per second" series={[S('prefill', '--c-prefill')]} data={d.ptps} fmt={(v) => f.compact(v)} />
          </Card>
          <Card title="Requests / s" term="requests-per-s">
            <TimeChart
              ariaLabel="Arrivals, completions and failures per second"
              series={[S('arrived', '--ink-3'), S('completed', '--ink'), S('failed', '--critical')]}
              data={d.rps}
              fmt={(v) => f.num(v, 3)}
            />
          </Card>
          <Card title="Cache hit & SLA ok" term="cache-hit">
            <TimeChart
              ariaLabel="Cache hit ratio and SLA-ok ratio"
              series={[S('cache hit', '--c-cache'), S('SLA ok', '--good')]}
              data={d.ratio}
              fmt={(v) => f.pct(v)}
              yMax={1}
            />
          </Card>
          <Card title="In flight & queued" term="in-flight">
            <TimeChart ariaLabel="Requests in flight and queued" series={[S('in flight', '--ink-2'), S('queued', '--warning')]} data={d.gauges} fmt={(v) => f.int(v)} />
          </Card>
          <Card title="End-to-end latency" term="e2e" note="completions, per interval">
            <TimeChart ariaLabel="E2E p50 and p95" series={[S('p50', '--e2e-p50'), S('p95', '--e2e-p95')]} data={d.e2e} fmt={f.ms} />
          </Card>
          {showKv && (
            <Card title="KV transfer" term="kv-transfer" note="bytes / s prefill → decode">
              <TimeChart ariaLabel="KV transfer bytes per second" series={[S('KV', '--c-kv')]} data={d.kv} fmt={(v) => (v === null ? '—' : `${f.bytes(v)}/s`)} axisFmt={(v) => f.bytes(v)} />
            </Card>
          )}
          <figure className="chart-card chart-wide">
            <figcaption>
              <span className="chart-title">Per-worker load</span>
              <Help term="batch-fill" />
              <span className="chart-note">click a row to inspect the worker</span>
            </figcaption>
            <WorkerHeatmap cluster={session.cluster} points={pts} />
          </figure>
        </div>
      )}
    </div>
  );
}

function MetricsTable({ points, ivS }: { points: MetricsPoint[]; ivS: number }) {
  const rows = points.slice(-60).reverse();
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>t (sim)</th>
            <th>TTFT p50</th>
            <th>TTFT p95</th>
            <th>ITL p50</th>
            <th>ITL p95</th>
            <th>out tok/s</th>
            <th>prefill tok/s</th>
            <th>arrived/s</th>
            <th>done/s</th>
            <th>failed</th>
            <th>cache hit</th>
            <th>SLA ok</th>
            <th>in flight</th>
            <th>queued</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((p) => (
            <tr key={p.seq}>
              <td>{f.simClock(p.t_us, 0)}</td>
              <td>{p.ttft_ms.count ? f.ms(p.ttft_ms.p50) : '—'}</td>
              <td>{p.ttft_ms.count ? f.ms(p.ttft_ms.p95) : '—'}</td>
              <td>{p.itl_ms.count ? f.ms(p.itl_ms.p50) : '—'}</td>
              <td>{p.itl_ms.count ? f.ms(p.itl_ms.p95) : '—'}</td>
              <td>{f.compact(p.output_tps)}</td>
              <td>{f.compact(p.prefill_tps)}</td>
              <td>{f.num(p.arrivals / ivS, 3)}</td>
              <td>{f.num(p.completions / ivS, 3)}</td>
              <td>{p.failures}</td>
              <td>{f.pct(p.cache_hit_ratio)}</td>
              <td>{f.pct(p.sla_ok_ratio)}</td>
              <td>{p.in_flight}</td>
              <td>{p.queued}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <p className="muted small">Latest 60 points, newest first.</p>
    </div>
  );
}
