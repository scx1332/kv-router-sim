// One GPU card: role, model, batch fill, KV memory (pinned / cached / free),
// batch occupancy by phase, queue, alive/dead. Detail level follows the tile's
// rendered size so 3 cards or 40 cards both stay readable.
//
// The left-edge strip is batch fill (sequences in the batch / max batch size),
// not utilisation: under continuous batching any loaded card is busy ~100% of
// the time, so utilisation does not tell a quiet card from a saturated one.
// The strip turns warm when requests are also queueing.

import { memo } from 'react';
import type { WorkerInfo, WorkerState } from '../../api/types';
import * as f from '../../lib/format';
import type { TileBox } from '../../lib/layout';
import { actions, useData, useUi } from '../../state/app';
import { RoleBadge, SegBar, type SegPart } from '../common/bits';
import { Tip } from '../common/Tip';

export type Detail = 'full' | 'mid' | 'mini';

export interface TileHighlight {
  kind: 'winner' | 'candidate' | 'dim' | 'role';
  label?: string;
  color?: string;
}

export function kvParts(st: Pick<WorkerState, 'kv_active_blocks' | 'kv_cached_blocks' | 'kv_capacity_blocks'>): SegPart[] {
  const free = Math.max(0, st.kv_capacity_blocks - st.kv_active_blocks - st.kv_cached_blocks);
  return [
    { value: st.kv_active_blocks, color: 'var(--c-pinned)', label: 'pinned' },
    { value: st.kv_cached_blocks, color: 'var(--c-cache)', label: 'cached' },
    { value: free, color: 'transparent', label: 'free' },
  ];
}

export function batchParts(st: Pick<WorkerState, 'prefilling' | 'awaiting_kv' | 'decoding'>): SegPart[] {
  return [
    { value: st.prefilling, color: 'var(--c-prefill)', label: 'prefilling' },
    { value: st.awaiting_kv, color: 'var(--c-kv)', label: 'awaiting KV' },
    { value: st.decoding, color: 'var(--c-decode)', label: 'decoding' },
  ];
}

/** Sequences in the batch as a fraction of the card's batch limit (encoders: busy or not). */
export function batchFill(info: WorkerInfo, st: WorkerState): number {
  if (info.role === 'encode') return st.prefilling > 0 ? 1 : 0;
  const running = st.prefilling + st.awaiting_kv + st.decoding;
  return info.max_batch_size > 0 ? Math.min(1, running / info.max_batch_size) : 0;
}

function shortName(info: WorkerInfo, hostName: string) {
  return info.name.startsWith(`${hostName}/`) ? info.name.slice(hostName.length + 1) : info.name;
}

export function WorkerTip({ info, st }: { info: WorkerInfo; st: WorkerState | null }) {
  if (!st) return <div className="help-pop">{info.name}: no state yet</div>;
  const free = Math.max(0, st.kv_capacity_blocks - st.kv_active_blocks - st.kv_cached_blocks);
  return (
    <div className="help-pop tile-tip">
      <div className="help-pop-title">
        {info.name} · {info.gpu.name} · {info.role}
        {!st.alive && <span className="status-tag status-critical">dead</span>}
      </div>
      <dl className="kv-list">
        {info.role !== 'encode' && (
          <>
            <dt>Batch fill</dt>
            <dd>
              {f.pct(batchFill(info, st))} ({st.prefilling + st.awaiting_kv + st.decoding} of {info.max_batch_size})
            </dd>
          </>
        )}
        <dt>Busy</dt>
        <dd>{f.pct(st.util)} of the last interval stepping</dd>
        <dt>Queue</dt>
        <dd>
          {st.queue_len} waiting{st.pending_prefill_tokens > 0 ? ` · ${f.compact(st.pending_prefill_tokens)} prompt tok to prefill` : ''}
        </dd>
        {info.role !== 'encode' && (
          <>
            <dt>Batch</dt>
            <dd>
              {st.prefilling} prefilling · {st.awaiting_kv} awaiting KV · {st.decoding} decoding / {info.max_batch_size}
            </dd>
            <dt>KV blocks</dt>
            <dd>
              {f.int(st.kv_active_blocks)} pinned · {f.int(st.kv_cached_blocks)} cached · {f.int(free)} free / {f.int(st.kv_capacity_blocks)}
            </dd>
          </>
        )}
        {info.role === 'encode' && (
          <>
            <dt>Encoding</dt>
            <dd>{st.prefilling > 0 ? 'busy' : 'idle'}</dd>
          </>
        )}
        <dt>Last step</dt>
        <dd>
          {f.us(st.last_step_us)}
          {info.role !== 'encode' && ` · ${st.last_step_prefill_tokens} prefill tok · ${st.last_step_decode_seqs} decoding`}
        </dd>
        <dt>Rates</dt>
        <dd>
          {f.compact(st.output_tps)} out tok/s · {f.compact(st.prefill_tps)} prefill tok/s
        </dd>
        {info.role !== 'prefill' && (
          <>
            <dt>{info.role === 'encode' ? 'Encode jobs' : 'Completed'}</dt>
            <dd>{f.int(st.completed)}</dd>
          </>
        )}
      </dl>
      <div className="muted small">Click for details and actions.</div>
    </div>
  );
}

interface Props {
  tile: TileBox;
  hostName: string;
  detail: Detail;
  hl?: TileHighlight;
}

export const WorkerTile = memo(function WorkerTile({ tile, hostName, detail, hl }: Props) {
  const wid = tile.worker;
  const info = useData((s) => (wid !== null ? (s.session?.cluster.workers[wid] ?? null) : null));
  const st = useData((s) => (wid !== null ? (s.snap?.workers[wid] ?? null) : null));
  const selected = useUi((s) => s.selection?.kind === 'worker' && s.selection.id === wid);
  const style = { left: tile.x, top: tile.y, width: tile.w, height: tile.h };

  if (!info) {
    return (
      <div className={`tile tile-${detail} tile-unused`} style={style} title={`${tile.gpu}: no worker bound to this card`}>
        <span className="tile-name">{tile.gpu}</span>
        {detail !== 'mini' && <span className="tile-sub">unused</span>}
      </div>
    );
  }

  const alive = st ? st.alive : info.alive;
  const fill = st ? batchFill(info, st) : 0;
  const isEnc = info.role === 'encode';
  const cls = [
    'tile',
    `tile-${detail}`,
    alive ? '' : 'tile-dead',
    selected ? 'tile-selected' : '',
    hl ? `tile-hl-${hl.kind}` : '',
  ].join(' ');
  const queue = st?.queue_len ?? 0;
  const running = st ? st.prefilling + st.awaiting_kv + st.decoding : 0;
  // The card/util line needs room; short "mid" tiles keep only name + bars.
  const showSub = detail === 'full' || (detail === 'mid' && tile.h >= 52);
  const kvUsed = st && st.kv_capacity_blocks > 0 ? (st.kv_active_blocks + st.kv_cached_blocks) / st.kv_capacity_blocks : 0;

  return (
    <Tip as="div" content={() => <WorkerTip info={info} st={st} />} placement="right" delay={350} maxWidth={360}>
      <button
        type="button"
        className={cls}
        style={{ ...style, ...(hl?.color ? { ['--hl' as string]: hl.color } : {}) }}
        onClick={() => actions.select({ kind: 'worker', id: info.id })}
        aria-label={`${info.name}, ${info.role}, ${alive ? `batch ${running} of ${info.max_batch_size}, queue ${queue}` : 'dead'}`}
      >
        <span className={`tile-util ${queue > 0 ? 'queued' : ''}`} style={{ height: `${Math.round(fill * 100)}%` }} aria-hidden />
        <span className="tile-head">
          <RoleBadge role={info.role} compact={detail !== 'full'} />
          <span className="tile-name">{shortName(info, hostName)}</span>
          {queue > 0 && (
            <span className={`tile-q ${queue >= info.max_batch_size / 2 ? 'hot' : ''}`} title={`${queue} waiting in queue`}>
              {detail === 'mini' ? queue : `Q ${queue}`}
            </span>
          )}
        </span>
        {showSub && (
          <span className="tile-sub">
            <span className="tile-gpu">{info.gpu.name}</span>
            {!isEnc && (
              <span className="tile-utiltext" title="Sequences in the batch / max batch size">
                {running}/{info.max_batch_size}
              </span>
            )}
          </span>
        )}
        {st && !isEnc && (
          <span className="tile-bars">
            <span className="tile-bar">
              {detail === 'full' && <span className="tile-bar-label">KV</span>}
              <SegBar parts={kvParts(st)} total={st.kv_capacity_blocks} height={detail === 'mini' ? 3 : 5} className="kvbar" />
              {detail === 'full' && <span className="tile-bar-val">{f.pct(kvUsed)}</span>}
            </span>
            <span className="tile-bar">
              {detail === 'full' && <span className="tile-bar-label">batch</span>}
              <SegBar parts={batchParts(st)} total={info.max_batch_size} height={detail === 'mini' ? 3 : 5} className="batchbar" />
              {detail === 'full' && (
                <span className="tile-bar-val">
                  {running}/{info.max_batch_size}
                </span>
              )}
            </span>
          </span>
        )}
        {st && isEnc && detail !== 'mini' && (
          <span className="tile-bars">
            <span className="tile-enc">{st.prefilling > 0 ? 'encoding' : 'idle'}</span>
          </span>
        )}
        {!alive && <span className="tile-dead-tag">DEAD</span>}
        {hl?.label && <span className="tile-hl-label">{hl.label}</span>}
      </button>
    </Tip>
  );
});
