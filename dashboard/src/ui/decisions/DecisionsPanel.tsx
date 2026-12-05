// Live feed of LogEvent::Routed, newest first. Freeze it to study one
// decision while the simulation keeps running; select one to see its
// explanation in the inspector and its candidates highlighted in the topology.

import { useMemo, useState } from 'react';
import type { Stage } from '../../api/types';
import { decisionMargin } from '../../lib/explain';
import * as f from '../../lib/format';
import { actions, useData, useUi } from '../../state/app';
import { SampledNote } from '../common/SampledNote';
import { useHeld } from '../common/useHeld';
import { Help } from '../common/Help';
import { Icon } from '../common/Icon';
import { VirtualList } from '../common/VirtualList';
import { Empty, StageChip } from '../common/bits';
import { rowProps } from '../requests/RequestsPanel';

const ROW = 30;

export function DecisionsPanel() {
  const live = useData((s) => s.routed);
  const pinned = useUi((s) => s.feedFrozen);
  // The list also holds still while the pointer is over it, so a row can be
  // clicked even when decisions arrive many times a second.
  const [hover, setHover] = useState(false);
  const frozen = pinned || hover;
  const workers = useData((s) => s.session?.cluster.workers ?? []);
  const hasEncode = useData((s) => s.session?.hasEncode ?? false);
  const disagg = useData((s) => s.session?.disaggregated ?? false);
  const selected = useUi((s) => (s.selection?.kind === 'decision' ? s.selection.ev : null));
  const [stage, setStage] = useState<Stage | 'all'>('all');
  const runId = useData((s) => s.session?.runId ?? null);
  const source = useHeld(live, frozen, runId);
  const rows = useMemo(() => {
    const r = [...source].reverse();
    return stage === 'all' ? r : r.filter((e) => e.stage === stage);
  }, [source, stage]);
  const stages: Stage[] = [...(hasEncode ? (['encode'] as Stage[]) : []), 'prefill', ...(disagg ? (['decode'] as Stage[]) : [])];

  return (
    <div className="decisions">
      <div className="panel-toolbar">
        <div className="seg" role="group" aria-label="Filter by stage">
          <button type="button" className={`seg-btn ${stage === 'all' ? 'on' : ''}`} onClick={() => setStage('all')}>
            All stages
          </button>
          {stages.map((s) => (
            <button key={s} type="button" className={`seg-btn ${stage === s ? 'on' : ''}`} onClick={() => setStage(s)}>
              {s}
            </button>
          ))}
        </div>
        <button
          type="button"
          className={`btn small ${pinned ? 'active' : ''}`}
          onClick={() => actions.setFeedFrozen(!pinned)}
          title="Stop the list from moving (it also holds still while the pointer is over it)"
        >
          <Icon name={pinned ? 'play' : 'pause'} size={11} /> {pinned ? 'Resume feed' : 'Freeze feed'}
        </button>
        <span className="muted small">
          {f.int(rows.length)} decisions kept{hover && !pinned ? ' · held while the pointer is over the list' : ''}
        </span>
        <SampledNote what="decisions" />
        <Help term="cost-function" />
      </div>
      {rows.length === 0 ? (
        <Empty>No routing decisions yet.</Empty>
      ) : (
        <div className="rtable" onPointerEnter={() => setHover(true)} onPointerLeave={() => setHover(false)}>
          <div className="rhead rrow-dec">
            <span>Sim time</span>
            <span>Request</span>
            <span>Stage</span>
            <span>Chosen worker</span>
            <span>Policy</span>
            <span title="Cost of the next-best candidate minus the chosen one">Margin</span>
            <span>Overlap</span>
            <span>Candidates</span>
          </div>
          <VirtualList
            count={rows.length}
            rowHeight={ROW}
            height={Math.min(440, Math.max(ROW * 5, rows.length * ROW))}
            resetKey={stage}
            ariaLabel="Routing decisions"
            renderRow={(i) => {
              const e = rows[i];
              const m = decisionMargin(e);
              const chosen = e.explain?.candidates.find((c) => c.worker === e.worker);
              const isSel = selected === e || (selected && selected.request === e.request && selected.stage === e.stage && selected.at_us === e.at_us);
              return (
                <div {...rowProps(() => actions.select({ kind: 'decision', ev: e }))} className={`rrow rrow-dec ${isSel ? 'selected' : ''}`}>
                  <span className="num">{f.simClock(e.at_us, 3)}</span>
                  <span className="mono">{f.reqId(e.request)}</span>
                  <span>
                    <StageChip stage={e.stage} />
                  </span>
                  <span>{e.worker !== null ? (workers[e.worker]?.name ?? `w${e.worker}`) : <span className="status-tag status-critical">rejected</span>}</span>
                  <span className="muted">{e.explain?.policy ?? '—'}</span>
                  <span className="num">{m === null ? '—' : f.signed(m, 3)}</span>
                  <span className="num">{chosen ? chosen.overlap_blocks : '—'}</span>
                  <span className="num">{e.explain?.candidates.length ?? '—'}</span>
                </div>
              );
            }}
          />
        </div>
      )}
    </div>
  );
}
