// Right-hand inspector: details and actions for whatever is selected
// (worker, link, node, request, routing decision). With nothing selected it
// is the legend: how to read the cluster view.

import { useMemo, useState } from 'react';
import * as f from '../../lib/format';
import { PHASES, PHASE_ORDER, TRANSFER } from '../../lib/semantics';
import { actions, useData, useUi } from '../../state/app';
import { ExplainView } from '../decisions/ExplainView';
import { Help } from '../common/Help';
import { Icon } from '../common/Icon';
import { KV, LegendItem, PhaseChip, RoleBadge, SegBar, Sparkline } from '../common/bits';
import { RequestDetail } from '../requests/RequestDetail';
import { batchParts, kvParts } from '../topology/WorkerTile';

export function Inspector() {
  const sel = useUi((s) => s.selection);
  const open = useUi((s) => s.inspectorOpen);
  return (
    <aside className={`inspector ${open ? 'open' : ''}`} aria-label="Inspector">
      <div className="inspector-bar">
        <span className="eyebrow">{sel ? `Inspect · ${sel.kind}` : 'Legend'}</span>
        <div className="inspector-bar-actions">
          {sel && (
            <button type="button" className="btn small ghost" onClick={() => actions.select(null)} title="Clear selection (Esc)">
              <Icon name="close" size={11} /> Clear
            </button>
          )}
          <button type="button" className="btn small ghost only-narrow" onClick={() => actions.closeInspector()} aria-label="Close inspector">
            <Icon name="close" size={11} />
          </button>
        </div>
      </div>
      <div className="inspector-body">
        {!sel && <Legend />}
        {sel?.kind === 'worker' && <WorkerDetail id={sel.id} />}
        {sel?.kind === 'link' && <LinkDetail id={sel.id} />}
        {sel?.kind === 'node' && <NodeDetail id={sel.id} />}
        {sel?.kind === 'request' && <RequestDetail id={sel.id} />}
        {sel?.kind === 'decision' && <ExplainView ev={sel.ev} />}
      </div>
    </aside>
  );
}

// ------------------------------------------------------------------ worker

function WorkerDetail({ id }: { id: number }) {
  const info = useData((s) => s.session?.cluster.workers[id] ?? null);
  const host = useData((s) => (info ? (s.session?.cluster.nodes[info.node] ?? null) : null));
  const st = useData((s) => s.snap?.workers[id] ?? null);
  const block = useData((s) => s.session?.cluster.kv_block_size ?? 0);
  const kvPerTok = useData((s) => s.session?.cluster.model.kv_bytes_per_token ?? 0);
  const metrics = useData((s) => s.metrics);
  const reqs = useData((s) => s.snap?.requests);
  const mine = useMemo(
    () => (reqs ?? []).filter((r) => r.prefill_worker === id || r.decode_worker === id || r.encode_worker === id),
    [reqs, id],
  );
  if (!info) return null;
  const alive = st ? st.alive : info.alive;
  const fill = metrics.slice(-120).map((p) => {
    const w = p.workers[id];
    if (!w) return null;
    return info.role === 'encode' ? w.util : info.max_batch_size > 0 ? w.running / info.max_batch_size : null;
  });
  const queue = metrics.slice(-120).map((p) => p.workers[id]?.queue_len ?? null);
  const isEnc = info.role === 'encode';
  const free = st ? Math.max(0, st.kv_capacity_blocks - st.kv_active_blocks - st.kv_cached_blocks) : 0;
  const hitRate = st && st.prefill_tokens_total + st.cached_tokens_total > 0 ? st.cached_tokens_total / (st.prefill_tokens_total + st.cached_tokens_total) : null;

  return (
    <div className="detail">
      <header className="detail-head">
        <h2>
          <RoleBadge role={info.role} /> {info.name}
        </h2>
        <div className="detail-sub">
          {info.gpu.name} in{' '}
          {host && (
            <button type="button" className="linklike" onClick={() => actions.select({ kind: 'node', id: host.id })}>
              {host.name}
            </button>
          )}{' '}
          · slot {info.gpu_index}
          {alive ? <span className="status-tag status-good">alive</span> : <span className="status-tag status-critical">dead</span>}
        </div>
      </header>

      <section className="detail-section actions-row">
        {alive ? (
          <button type="button" className="btn danger" onClick={() => void actions.setWorkerAlive(id, false)}>
            <Icon name="skull" /> Kill worker
          </button>
        ) : (
          <button type="button" className="btn primary" onClick={() => void actions.setWorkerAlive(id, true)}>
            Revive worker
          </button>
        )}
        <p className="muted small">
          {alive
            ? 'Killing fails every request it holds (and transfers to or from it), clears its KV cache and tells the router.'
            : 'Reviving brings it back with an empty KV cache: watch the cache hit ratio and how the router re-learns it.'}
        </p>
      </section>

      {st && (
        <section className="detail-section">
          <h3>Now</h3>
          <dl className="kv-list">
            <KV k="Busy" help={<Help term="utilisation" />} v={`${f.pct(st.util)} of the last interval stepping`} />
            <KV k="Queue" help={<Help term="queue" />} v={`${st.queue_len} waiting${st.pending_prefill_tokens ? ` · ${f.compact(st.pending_prefill_tokens)} prompt tok pending` : ''}`} />
            {!isEnc && (
              <>
                <KV
                  k="Batch"
                  help={<Help term="continuous-batching" />}
                  v={
                    <span className="bar-inline wide">
                      <SegBar parts={batchParts(st)} total={info.max_batch_size} height={8} />
                      <span className="small">
                        {st.prefilling} prefilling · {st.awaiting_kv} awaiting KV · {st.decoding} decoding · {info.max_batch_size} slots
                      </span>
                    </span>
                  }
                />
                <KV
                  k="KV memory"
                  help={<Help term="kv-cache" />}
                  v={
                    <span className="bar-inline wide">
                      <SegBar parts={kvParts(st)} total={st.kv_capacity_blocks} height={8} className="kvbar" />
                      <span className="small">
                        {f.int(st.kv_active_blocks)} pinned · {f.int(st.kv_cached_blocks)} cached · {f.int(free)} free of {f.int(st.kv_capacity_blocks)} blocks
                      </span>
                    </span>
                  }
                />
              </>
            )}
            <KV
              k="Last step"
              help={<Help term="step" />}
              v={`${f.us(st.last_step_us)}${isEnc ? '' : ` · ${st.last_step_prefill_tokens} prefill tok · ${st.last_step_decode_seqs} decoding`}`}
            />
            <KV k="Throughput" v={`${f.compact(st.output_tps)} out tok/s · ${f.compact(st.prefill_tps)} prefill tok/s`} />
          </dl>
          <div className="spark-pair">
            <div>
              <span className="eyebrow">{isEnc ? 'Busy' : 'Batch fill'}, last {fill.length} samples</span>
              <Sparkline values={fill} height={30} />
            </div>
            <div>
              <span className="eyebrow">Queue</span>
              <Sparkline values={queue} height={30} color="var(--warning)" />
            </div>
          </div>
        </section>
      )}

      {st && (
        <section className="detail-section">
          <h3>Lifetime</h3>
          <dl className="kv-list">
            {info.role === 'prefill' ? (
              <KV k="Completed" v={<span className="muted">counted on the decode worker</span>} />
            ) : (
              <KV k={isEnc ? 'Encode jobs' : 'Completed'} v={f.int(st.completed)} />
            )}
            {!isEnc && <KV k="Output tokens" v={f.int(st.output_tokens_total)} />}
            {!isEnc && <KV k="Prompt tokens computed" v={f.int(st.prefill_tokens_total)} />}
            {!isEnc && <KV k="Prompt tokens from cache" help={<Help term="cached-tokens" />} v={`${f.int(st.cached_tokens_total)}${hitRate !== null ? ` (${f.pct(hitRate)})` : ''}`} />}
          </dl>
        </section>
      )}

      <section className="detail-section">
        <h3>Card</h3>
        <dl className="kv-list">
          <KV k="VRAM" v={`${f.num(info.gpu.vram_gb)} GB`} />
          {!isEnc && <KV k="Prefill" help={<Help term="prefill" />} v={`${f.compact(info.gpu.prefill_tps)} tok/s`} />}
          {!isEnc && <KV k="Decode (batch of 1)" help={<Help term="decode" />} v={`${f.num(info.gpu.decode_tps)} tok/s · slope ${f.num(info.gpu.decode_batch_slope)}`} />}
          {isEnc && <KV k="Encoder" help={<Help term="epd" />} v={`${f.num(info.gpu.encode_ips)} images/s`} />}
          {!isEnc && (
            <KV
              k="KV capacity"
              v={`${f.int(info.kv_capacity_blocks)} blocks = ${f.compact(info.kv_capacity_blocks * block)} tokens = ${f.bytes(info.kv_capacity_blocks * block * kvPerTok)}`}
            />
          )}
          {!isEnc && <KV k="Max batch" v={info.max_batch_size} />}
        </dl>
      </section>

      <section className="detail-section">
        <h3>
          Requests here <span className="muted">({mine.length})</span>
        </h3>
        {mine.length === 0 ? (
          <p className="muted small">None in flight.</p>
        ) : (
          <ul className="req-mini">
            {mine.slice(0, 40).map((r) => (
              <li key={r.id}>
                <button type="button" className="linklike mono" onClick={() => actions.select({ kind: 'request', id: r.id })}>
                  {f.reqId(r.id)}
                </button>
                <PhaseChip phase={r.phase} />
                <span className="muted small">
                  {r.generated_tokens}/{r.output_tokens} out
                </span>
              </li>
            ))}
            {mine.length > 40 && <li className="muted small">+ {mine.length - 40} more</li>}
          </ul>
        )}
      </section>
    </div>
  );
}

// -------------------------------------------------------------------- link

function LinkDetail({ id }: { id: number }) {
  const info = useData((s) => s.session?.cluster.links[id] ?? null);
  const nodes = useData((s) => s.session?.cluster.nodes ?? []);
  const st = useData((s) => s.snap?.links[id] ?? null);
  const [bw, setBw] = useState<string>('');
  const [lat, setLat] = useState<string>('');
  if (!info) return null;
  const curBw = st?.bandwidth_gbps ?? info.bandwidth_gbps;
  const curLat = st?.latency_us ?? info.latency_us;
  const degraded = curBw < info.bandwidth_gbps - 1e-9 || curLat > info.latency_us;
  const a = nodes[info.a];
  const b = nodes[info.b];
  const apply = () => {
    const nb = bw.trim() === '' ? null : Number(bw);
    const nl = lat.trim() === '' ? null : Math.round(Number(lat));
    if (nb === null && nl === null) return;
    void actions.setLink(id, nb, nl);
    setBw('');
    setLat('');
  };
  return (
    <div className="detail">
      <header className="detail-head">
        <h2>
          Link {a?.name} ↔ {b?.name}
        </h2>
        <div className="detail-sub">
          {degraded ? (
            <span className="status-tag status-serious">
              <Icon name="alert" size={11} /> degraded
            </span>
          ) : (
            <span className="status-tag status-good">as configured</span>
          )}
          <Help term="link" />
        </div>
      </header>
      <section className="detail-section">
        <dl className="kv-list">
          <KV k="Bandwidth" v={`${f.gbps(curBw)}${degraded ? ` (configured ${f.gbps(info.bandwidth_gbps)})` : ''}`} />
          <KV k="Latency (one-way)" v={`${f.us(curLat)}${degraded ? ` (configured ${f.us(info.latency_us)})` : ''}`} />
          <KV k="Used" help={<Help term="kv-transfer" />} v={st ? f.pct(st.util) : '—'} />
          <KV k="Active transfers" v={st?.active_transfers ?? '—'} />
          <KV k="Bytes moved" v={st ? f.bytes(st.bytes_total) : '—'} />
          <KV k="1 GB takes" v={f.ms(curLat / 1000 + (8 / curBw) * 1000)} />
        </dl>
      </section>
      <section className="detail-section">
        <h3>Change the link</h3>
        <div className="actions-row">
          <button type="button" className="btn" onClick={() => void actions.setLink(id, Math.max(0.01, curBw / 10), null)}>
            Bandwidth ÷10
          </button>
          <button type="button" className="btn" onClick={() => void actions.setLink(id, null, curLat + 5000)}>
            +5 ms latency
          </button>
          <button type="button" className="btn" disabled={!degraded} onClick={() => void actions.setLink(id, info.bandwidth_gbps, info.latency_us)}>
            Restore
          </button>
        </div>
        <div className="link-form">
          <label className="field narrow">
            <span>Bandwidth Gb/s</span>
            <input type="number" min={0.001} step="any" placeholder={String(curBw)} value={bw} onChange={(e) => setBw(e.target.value)} />
          </label>
          <label className="field narrow">
            <span>Latency µs</span>
            <input type="number" min={0} step={1} placeholder={String(curLat)} value={lat} onChange={(e) => setLat(e.target.value)} />
          </label>
          <button type="button" className="btn primary" onClick={apply} disabled={bw.trim() === '' && lat.trim() === ''}>
            Apply
          </button>
        </div>
        <p className="muted small">
          Only transfers that start after the change are affected. Bulk transfers take path latency + bytes × 8 / effective bandwidth, where effective bandwidth is shared
          with transfers already on the link.
        </p>
      </section>
    </div>
  );
}

// -------------------------------------------------------------------- node

function NodeDetail({ id }: { id: number }) {
  const cluster = useData((s) => s.session?.cluster ?? null);
  const router = useData((s) => s.snap?.router ?? null);
  if (!cluster) return null;
  const node = cluster.nodes[id];
  const links = cluster.links.filter((l) => l.a === id || l.b === id);
  const isGw = cluster.gateway === id;
  return (
    <div className="detail">
      <header className="detail-head">
        <h2>{node.name}</h2>
        <div className="detail-sub">
          {node.kind === 'switch' ? 'Network switch (forwards traffic, no GPUs)' : `Host with ${node.gpus.length} GPU card${node.gpus.length === 1 ? '' : 's'}`}
          {isGw && <span className="status-tag">gateway</span>}
        </div>
      </header>
      {isGw && (
        <section className="detail-section">
          <p className="small">
            The gateway hosts the frontend and the router <Help term="gateway" />. Every request enters here and every output token leaves here, so TTFT and ITL are
            measured here, including network latency from the workers.
          </p>
          {router && (
            <dl className="kv-list">
              <KV k="Router" v={router.kind} />
              {Object.entries(router.params).map(([k, v]) => (
                <KV key={k} k={<code>{k}</code>} v={f.num(v, 4)} />
              ))}
            </dl>
          )}
        </section>
      )}
      {node.gpus.length > 0 && (
        <section className="detail-section">
          <h3>Cards</h3>
          <ul className="req-mini">
            {node.gpus.map((g) => (
              <li key={g.index}>
                <span className="muted">slot {g.index}</span> {g.gpu}{' '}
                {g.worker !== null ? (
                  <button type="button" className="linklike" onClick={() => actions.select({ kind: 'worker', id: g.worker! })}>
                    {cluster.workers[g.worker].name} ({cluster.workers[g.worker].role})
                  </button>
                ) : (
                  <span className="muted">unused</span>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}
      <section className="detail-section">
        <h3>Links</h3>
        <ul className="req-mini">
          {links.map((l) => {
            const other = cluster.nodes[l.a === id ? l.b : l.a];
            return (
              <li key={l.id}>
                <button type="button" className="linklike" onClick={() => actions.select({ kind: 'link', id: l.id })}>
                  ↔ {other.name}
                </button>
                <span className="muted small">
                  {f.gbps(l.bandwidth_gbps)} · {f.us(l.latency_us)}
                </span>
              </li>
            );
          })}
        </ul>
      </section>
    </div>
  );
}

// ------------------------------------------------------------------ legend

function Legend() {
  const log = useData((s) => s.log);
  const dropped = useData((s) => s.dropped);
  const hasEncode = useData((s) => s.session?.hasEncode ?? false);
  const disagg = useData((s) => s.session?.disaggregated ?? false);
  return (
    <div className="detail legend">
      <p className="small">Select a card, link, request or routing decision to inspect it here. Everything on screen has a <span className="help-btn static">?</span> explaining it.</p>

      <section className="detail-section">
        <h3>A GPU card tile</h3>
        <div className="anatomy">
          <div className="anatomy-tile" aria-hidden>
            <span className="tile-util queued" style={{ height: '50%' }} />
            <span className="tile-head">
              <RoleBadge role="aggregated" />
              <span className="tile-name">gpu0</span>
              <span className="tile-q">Q 2</span>
            </span>
            <span className="tile-sub">
              <span className="tile-gpu">rtx-4090</span>
              <span className="tile-utiltext">12/24</span>
            </span>
            <span className="tile-bars">
              <span className="tile-bar">
                <span className="tile-bar-label">KV</span>
                <SegBar parts={kvParts({ kv_active_blocks: 35, kv_cached_blocks: 40, kv_capacity_blocks: 100 })} total={100} height={5} className="kvbar" />
              </span>
              <span className="tile-bar">
                <span className="tile-bar-label">batch</span>
                <SegBar parts={batchParts({ prefilling: 2, awaiting_kv: 1, decoding: 9 })} total={24} height={5} className="batchbar" />
              </span>
            </span>
          </div>
          <ul className="anatomy-notes small">
            <li>
              Left edge: <strong>batch fill</strong> (sequences in batch ÷ max batch); it turns <span style={{ color: 'var(--serious)' }}>orange</span> while requests queue.
              Utilisation is not shown here: a card with any work steps ~100% of the time. <Help term="utilisation" />
            </li>
            <li>
              <strong>Q n</strong>: requests waiting for admission.
            </li>
            <li>
              <strong>KV</strong>: <LegendItem color="var(--c-pinned)" label="pinned" /> <LegendItem color="var(--c-cache)" label="cached" /> <LegendItem color="var(--track)" label="free" />{' '}
              <Help term="kv-cache" />
            </li>
            <li>
              <strong>batch</strong>: <LegendItem color="var(--c-prefill)" label="prefilling" /> <LegendItem color="var(--c-kv)" label="awaiting KV" />{' '}
              <LegendItem color="var(--c-decode)" label="decoding" /> <Help term="continuous-batching" />
            </li>
          </ul>
        </div>
        <div className="legend-row">
          {(['aggregated', 'prefill', 'decode', 'encode'] as const).map((r) => (
            <span key={r} className="legend-item">
              <RoleBadge role={r} /> <span className="muted small">{r}</span>
            </span>
          ))}
          <Help term="worker" />
        </div>
      </section>

      <section className="detail-section">
        <h3>Request phases</h3>
        <ul className="phase-list">
          {PHASE_ORDER.filter((p) => (hasEncode || (!p.startsWith('enc') && p !== 'embedding_transfer')) && (disagg || (p !== 'decode_queued' && p !== 'kv_transfer'))).map((p) => (
            <li key={p}>
              <PhaseChip phase={p} />
              <span className="muted small">{PHASES[p].help}</span>
            </li>
          ))}
        </ul>
        <p className="muted small">Hollow dot = waiting for that stage. In timelines, grey = waiting, light grey = network/dispatch.</p>
      </section>

      <section className="detail-section">
        <h3>
          Transfers on links <Help term="kv-transfer" />
        </h3>
        <ul className="phase-list">
          {(Object.keys(TRANSFER) as (keyof typeof TRANSFER)[]).map((k) => (
            <li key={k}>
              <LegendItem color={TRANSFER[k].var} label={TRANSFER[k].label} />
              <span className="muted small">{TRANSFER[k].help}</span>
            </li>
          ))}
        </ul>
        <p className="muted small">At high speed, transfers shorter than a blink are replayed slowly so they stay visible. Link labels: bandwidth · transfers in flight.</p>
      </section>

      <section className="detail-section">
        <h3>Events</h3>
        {dropped > 0 && (
          <p className="muted small">
            Worker deaths, revivals and notes are always delivered; {f.int(dropped)} routine events (completions, decisions, transfers) were sampled away at high speed.
          </p>
        )}
        {log.length === 0 ? (
          <p className="muted small">Worker deaths, revivals and notes appear here.</p>
        ) : (
          <ul className="event-log">
            {[...log]
              .reverse()
              .slice(0, 30)
              .map((e, i) => (
                <li key={i}>
                  <span className="muted mono">{f.simClock(e.at_us, 1)}</span>{' '}
                  {e.type === 'note' ? e.text : <WorkerStatusLine worker={e.worker} alive={e.alive} />}
                </li>
              ))}
          </ul>
        )}
      </section>

      <section className="detail-section">
        <h3>Keyboard</h3>
        <dl className="kv-list small">
          <KV k={<kbd>space</kbd>} v="run / pause" />
          <KV k={<kbd>.</kbd>} v="step 100 ms" />
          <KV k={<><kbd>[</kbd> <kbd>]</kbd></>} v="slower / faster" />
          <KV k={<><kbd>1</kbd>–<kbd>5</kbd></>} v="charts, requests, decisions, compare, summary" />
          <KV k={<kbd>g</kbd>} v="glossary" />
          <KV k={<kbd>Esc</kbd>} v="clear selection / close" />
        </dl>
      </section>
    </div>
  );
}

function WorkerStatusLine({ worker, alive }: { worker: number; alive: boolean }) {
  const name = useData((s) => s.session?.cluster.workers[worker]?.name ?? `w${worker}`);
  return (
    <>
      <button type="button" className="linklike" onClick={() => actions.select({ kind: 'worker', id: worker })}>
        {name}
      </button>{' '}
      {alive ? 'revived' : <span className="status-tag status-critical">died</span>}
    </>
  );
}
