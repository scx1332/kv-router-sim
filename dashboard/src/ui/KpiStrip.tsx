// Headline tiles: value over the last 10 s of simulated time + a 60-point
// sparkline. Latency tiles compare against the scenario's SLA targets.
// Once the run has finished (and its summary is loaded) the tiles switch to
// whole-run values from GET /api/sim/summary: the last 10 s of a draining run
// say little about how the router did.

import { useMemo, type ReactNode } from 'react';
import type { MetricsPoint } from '../api/types';
import * as f from '../lib/format';
import { computeKpis, series } from '../lib/kpi';
import { useData } from '../state/app';
import { Help } from './common/Help';
import { Icon } from './common/Icon';
import { Sparkline } from './common/bits';

const SPARK_N = 60;

interface TileProps {
  label: string;
  term: string;
  value: string;
  sub?: ReactNode;
  spark?: (number | null)[];
  sparkColor?: string;
  refLine?: number | null;
  status?: 'good' | 'warning' | 'critical' | null;
  statusText?: string;
}

function Tile({ label, term, value, sub, spark, sparkColor, refLine, status, statusText }: TileProps) {
  return (
    <div className={`kpi ${status ? `kpi-${status}` : ''}`}>
      <div className="kpi-label">
        <span>{label}</span>
        <Help term={term} />
      </div>
      <div className="kpi-value">{value}</div>
      <div className="kpi-sub">
        {status && status !== 'good' && (
          <span className={`status-tag status-${status}`}>
            <Icon name="alert" size={11} /> {statusText}
          </span>
        )}
        {sub}
      </div>
      {spark && <Sparkline values={spark} color={sparkColor} refLine={refLine} height={20} />}
    </div>
  );
}

export function KpiStrip() {
  const metrics = useData((s) => s.metrics);
  const interval = useData((s) => s.session?.engine.sample_interval_us ?? 1_000_000);
  const sla = useData((s) => s.session?.sla ?? null);
  // After the scenario's duration no new sessions or turns start; the run drains.
  const drainingSince = useData((s) => {
    const d = s.session?.scenario.duration_s;
    return d && s.snap && s.snap.now_us > d * 1e6 ? d * 1e6 : null;
  });
  const inFlight = useData((s) => s.snap?.totals.in_flight ?? null);
  const queued = useData((s) => (s.snap ? s.snap.workers.reduce((a, w) => a + w.queue_len, 0) : null));
  const whole = useData((s) =>
    s.summary && s.session && s.summary.runId === s.session.runId && (s.run?.state === 'finished' || s.snap?.finished) ? s.summary.data : null,
  );
  const live = useMemo(() => computeKpis(metrics, interval, 10), [metrics, interval]);
  const k = whole
    ? {
        ...live,
        ttftP50: whole.ttft_ms.count ? whole.ttft_ms.p50 : null,
        ttftP95: whole.ttft_ms.count ? whole.ttft_ms.p95 : null,
        itlP50: whole.itl_ms.count ? whole.itl_ms.p50 : null,
        itlP95: whole.itl_ms.count ? whole.itl_ms.p95 : null,
        outputTps: whole.output_tps,
        completionsPerS: whole.requests_per_s,
        cacheHit: whole.cache_hit_ratio,
        slaOk: whole.totals.completed ? whole.sla_ok_ratio : null,
      }
    : live;
  const sp = (fn: (p: MetricsPoint) => number | null) => series(metrics, SPARK_N, fn);
  const pts = (p: MetricsPoint, v: number) => (p.ttft_ms.count > 0 ? v : null);
  const window = whole ? `whole run, ${f.num(whole.sim_duration_s, 4)} s` : metrics.length ? `last ${f.num(k.windowS, 2)} s` : 'no data yet';

  const over = (v: number | null, target: number | undefined) => (v !== null && target !== undefined && v > target ? 'critical' : null);

  return (
    <section className="kpis" aria-label="Headline metrics">
      <Tile
        label="TTFT p50"
        term="ttft"
        value={f.ms(k.ttftP50)}
        sub={<span>{window}</span>}
        spark={sp((p) => pts(p, p.ttft_ms.p50))}
        sparkColor="var(--ttft-p50)"
        refLine={sla?.ttft_ms}
        status={over(k.ttftP50, sla?.ttft_ms)}
        statusText="over SLA"
      />
      <Tile
        label="TTFT p95"
        term="ttft"
        value={f.ms(k.ttftP95)}
        sub={sla ? <span>SLA {f.ms(sla.ttft_ms)}</span> : null}
        spark={sp((p) => pts(p, p.ttft_ms.p95))}
        sparkColor="var(--ttft-p95)"
        refLine={sla?.ttft_ms}
        status={over(k.ttftP95, sla?.ttft_ms)}
        statusText="over SLA"
      />
      <Tile
        label="ITL p50"
        term="itl"
        value={f.ms(k.itlP50)}
        sub={<span>{window}</span>}
        spark={sp((p) => (p.itl_ms.count > 0 ? p.itl_ms.p50 : null))}
        sparkColor="var(--itl-p50)"
        refLine={sla?.itl_ms}
        status={over(k.itlP50, sla?.itl_ms)}
        statusText="over SLA"
      />
      <Tile
        label="ITL p95"
        term="itl"
        value={f.ms(k.itlP95)}
        sub={sla ? <span>SLA {f.ms(sla.itl_ms)}</span> : null}
        spark={sp((p) => (p.itl_ms.count > 0 ? p.itl_ms.p95 : null))}
        sparkColor="var(--itl-p95)"
        refLine={sla?.itl_ms}
        status={over(k.itlP95, sla?.itl_ms)}
        statusText="over SLA"
      />
      <Tile
        label="Output tok/s"
        term="throughput"
        value={f.compact(k.outputTps)}
        sub={whole ? <span>whole-run mean</span> : <span>prefill {f.compact(k.prefillTps)}/s</span>}
        spark={sp((p) => p.output_tps)}
        sparkColor="var(--c-decode)"
      />
      <Tile
        label="Requests/s"
        term="requests-per-s"
        value={f.num(k.completionsPerS, 3)}
        sub={
          whole ? (
            <span>goodput {f.num(whole.goodput_rps, 3)}/s</span>
          ) : drainingSince !== null ? (
            <span title="After the scenario's duration no new sessions or turns start; the run ends when nothing is in flight">
              draining: arrivals stopped at {f.simClock(drainingSince)}
            </span>
          ) : (
            <span>arriving {f.num(k.arrivalsPerS, 3)}/s</span>
          )
        }
        spark={sp((p) => p.completions)}
      />
      <Tile
        label="Cache hit"
        term="cache-hit"
        value={f.pct(k.cacheHit)}
        sub={<span>of prompt tokens</span>}
        spark={sp((p) => p.cache_hit_ratio)}
        sparkColor="var(--c-cache)"
      />
      <Tile
        label="SLA ok"
        term="sla"
        value={f.pct(k.slaOk)}
        sub={<span>of completions</span>}
        spark={sp((p) => p.sla_ok_ratio)}
        sparkColor="var(--good)"
        status={k.slaOk !== null && k.slaOk < 0.9 ? (k.slaOk < 0.5 ? 'critical' : 'warning') : null}
        statusText={k.slaOk !== null && k.slaOk < 0.5 ? 'most miss' : 'below 90%'}
      />
      {whole ? (
        <>
          <Tile label="Completed" term="in-flight" value={f.int(whole.totals.completed)} sub={<span>of {f.int(whole.totals.arrived)} arrived</span>} spark={sp((p) => p.completions)} />
          <Tile
            label="Failed / rejected"
            term="rejected"
            value={`${f.int(whole.totals.failed)} / ${f.int(whole.totals.rejected)}`}
            sub={<span>whole run</span>}
            spark={sp((p) => p.failures)}
            sparkColor="var(--critical)"
            status={whole.totals.failed + whole.totals.rejected > 0 ? 'warning' : null}
            statusText="some lost"
          />
        </>
      ) : (
        <>
          <Tile label="In flight" term="in-flight" value={f.int(inFlight)} sub={<span>now</span>} spark={sp((p) => p.in_flight)} />
          <Tile
            label="Queued"
            term="queue"
            value={f.int(queued)}
            sub={<span>waiting for admission</span>}
            spark={sp((p) => p.queued)}
            sparkColor="var(--warning)"
          />
        </>
      )}
    </section>
  );
}
