// Idle state: pick a scenario (with its hardware and workload at a glance),
// pick a router, start. Plus a primer on how a request flows.

import { useEffect, useState } from 'react';
import type { Scenario, ScenarioMeta } from '../api/types';
import * as f from '../lib/format';
import { actions, rememberedSpeed, useData } from '../state/app';
import { SpeedSelect, speedChoice } from './TopBar';
import { Help, Term } from './common/Help';
import { Icon } from './common/Icon';

export function StartScreen() {
  const meta = useData((s) => s.meta);
  const metaError = useData((s) => s.metaError);
  const loaded = useData((s) => s.loaded);
  const conn = useData((s) => s.conn);
  const [router, setRouter] = useState('');
  // The server keeps the speed across runs and cannot change it while idle,
  // so the start request carries it ('' = whatever the server last used).
  const [speed, setSpeed] = useState(() => speedChoice(rememberedSpeed()));

  return (
    <main className="start">
      <section className="start-hero">
        <h1>No simulation running</h1>
        <p>
          routerlab simulates a small GPU cluster serving an LLM: PCs with GPU cards, the network between them, inference workers and a stream of chat requests.
          A <Term id="routers">router</Term> at the <Term id="gateway">gateway</Term> decides where each request goes. Pick a scenario to start one.
        </p>
        {loaded === 'unknown' && <p className="muted small">Connecting to the backend… ({conn.state})</p>}
        {metaError && !meta && (
          <div className="error-line">
            <Icon name="alert" /> Cannot reach the routerlab server: {metaError}. Retrying. Start it with <code>routerlab serve</code> on port 7900, or open the{' '}
            <a href="?mock=1">demo mode</a>.
          </div>
        )}
      </section>

      {meta && (
        <section className="start-scenarios">
          <div className="start-row-head">
            <h2>Scenarios</h2>
            <label className="field inline">
              <span>Router</span>
              <select value={router} onChange={(e) => setRouter(e.target.value)}>
                <option value="">as the scenario says</option>
                {meta.routers.map((r) => (
                  <option key={r.kind} value={r.kind}>
                    {r.title}
                  </option>
                ))}
              </select>
              <Help term="routers" />
            </label>
            <label className="field inline">
              <span>Speed</span>
              <SpeedSelect value={speed} onChange={setSpeed} />
              <Help term="sim-time" />
            </label>
          </div>
          <div className="scenario-grid">
            {meta.scenarios.map((s) => (
              <ScenarioCard key={s.id} meta={s} router={router} speed={speed === '' ? null : Number(speed)} />
            ))}
          </div>
        </section>
      )}

      <section className="primer">
        <h2>How a request flows</h2>
        <ol className="flow">
          <li className="flow-step" style={{ ['--c' as string]: 'var(--c-net)' }}>
            <strong>Arrive</strong>
            <span>at the gateway; the router is asked where to send it.</span>
          </li>
          <li className="flow-step optional" style={{ ['--c' as string]: 'var(--c-encode)' }}>
            <strong>
              Encode <Help term="epd" />
            </strong>
            <span>VLM only: images → embeddings on an encode worker.</span>
          </li>
          <li className="flow-step" style={{ ['--c' as string]: 'var(--c-prefill)' }}>
            <strong>
              Prefill <Help term="prefill" />
            </strong>
            <span>compute the prompt's KV cache; cached prefix blocks are skipped.</span>
          </li>
          <li className="flow-step optional" style={{ ['--c' as string]: 'var(--c-kv)' }}>
            <strong>
              KV transfer <Help term="disaggregated" />
            </strong>
            <span>disaggregated only: copy the KV cache to a decode worker.</span>
          </li>
          <li className="flow-step" style={{ ['--c' as string]: 'var(--c-decode)' }}>
            <strong>
              Decode <Help term="decode" />
            </strong>
            <span>one token per engine step, streamed back through the gateway.</span>
          </li>
        </ol>
        <p className="small muted">
          <Term id="ttft">TTFT</Term> is measured from arrival to the first token at the gateway; <Term id="itl">ITL</Term> is the gap between tokens. A{' '}
          <Term id="kv-aware-routing">KV-aware router</Term> sends a request where its prompt prefix is already cached, trading that against load.
        </p>
        <h3>Things to try once it runs</h3>
        <ul className="tries small">
          <li>Switch the router between round robin and KV-aware and watch the cache hit ratio and TTFT.</li>
          <li>Freeze the decision feed and read one explanation: which worker cached the most prompt blocks, and what did that buy?</li>
          <li>Push the arrival scale to 2–3× and watch queues build and the SLA slip.</li>
          <li>Kill a worker, then revive it: its cache comes back empty.</li>
          <li>In the disaggregated scenario, divide a link's bandwidth by ten and watch the KV transfer segment of the request timelines grow.</li>
        </ul>
      </section>
    </main>
  );
}

function ScenarioCard({ meta, router, speed }: { meta: ScenarioMeta; router: string; speed: number | null }) {
  const [sc, setSc] = useState<Scenario | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    let live = true;
    actions.scenario(meta.id).then(
      (s) => live && setSc(s),
      () => {
        /* facts are optional */
      },
    );
    return () => {
      live = false;
    };
  }, [meta.id]);
  const facts = sc ? scenarioFacts(sc) : null;
  return (
    <article className="scenario-card">
      <h3>{meta.name}</h3>
      <p className="small">{meta.description}</p>
      {facts && (
        <dl className="facts small">
          <dt>Hardware</dt>
          <dd>{facts.hardware}</dd>
          <dt>Workers</dt>
          <dd>{facts.roles}</dd>
          <dt>Model</dt>
          <dd>{facts.model}</dd>
          <dt>Traffic</dt>
          <dd>{facts.traffic}</dd>
          <dt>SLA</dt>
          <dd>{facts.sla}</dd>
        </dl>
      )}
      <div className="card-actions">
        <button
          type="button"
          className="btn primary"
          disabled={busy}
          onClick={async () => {
            setBusy(true);
            await actions.start({ scenario_id: meta.id, router: router ? { kind: router, seed: 0, params: {} } : null, ...(speed !== null ? { speed } : {}) });
            setBusy(false);
          }}
        >
          <Icon name="play" /> Start
        </button>
        <span className="muted small mono">{meta.id}</span>
        {sc && <span className="muted small">router: {router || sc.router.kind}</span>}
      </div>
    </article>
  );
}

export function scenarioFacts(s: Scenario) {
  const hosts = s.nodes.filter((n) => (n.kind ?? 'host') === 'host' && (n.gpus?.length ?? 0) > 0);
  const gpus = hosts.flatMap((n) => n.gpus ?? []);
  const byCard = new Map<string, number>();
  for (const g of gpus) byCard.set(g, (byCard.get(g) ?? 0) + 1);
  const roles = new Map<string, number>();
  if (s.workers && s.workers.length) for (const w of s.workers) roles.set(w.role, (roles.get(w.role) ?? 0) + 1);
  else roles.set('aggregated', gpus.length);
  const a = s.workload.arrival;
  const rate =
    a.kind === 'poisson' || a.kind === 'constant'
      ? `${f.num(a.rate)} sessions/s (${a.kind})`
      : a.kind === 'ramp'
        ? `ramp ${f.num(a.from)}→${f.num(a.to)} sessions/s`
        : a.kind === 'bursty'
          ? `bursty ${f.num(a.base)}/${f.num(a.burst)} sessions/s`
          : 'stepped rate';
  return {
    hardware: `${hosts.length} host${hosts.length === 1 ? '' : 's'}, ${gpus.length} GPU${gpus.length === 1 ? '' : 's'}: ${[...byCard].map(([k, v]) => `${v}× ${k}`).join(', ')}`,
    roles: [...roles].map(([k, v]) => `${v} ${k}`).join(', '),
    model: `${s.model.name}${s.model.vision ? ' (vision)' : ''}`,
    traffic: `${rate}; ${s.workload.classes.map((c) => c.name).join(', ')}`,
    sla: `TTFT ≤ ${f.ms(s.sla?.ttft_ms ?? 500)}, ITL ≤ ${f.ms(s.sla?.itl_ms ?? 50)}`,
  };
}
