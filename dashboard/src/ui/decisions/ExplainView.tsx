// Why the router chose what it chose: every candidate with its overlap, each
// named cost term, the total, the selection probability, and a side-by-side
// "why not this one?" against the chosen worker. Policy-agnostic: it renders
// whatever terms the router reports. The formula comes from the router's own
// note (routerlab routers state it there), with the live knob values beside it.

import { useMemo, useState } from 'react';
import type { CandidateScore, RoutedEvent, WorkerInfo } from '../../api/types';
import { costUnit, fmtVal, knobsIn, parseNote, termLabel, termNames, termUnit, termValue, termsAreAdditive } from '../../lib/explain';
import * as f from '../../lib/format';
import { termColors } from '../../lib/semantics';
import { actions, useData } from '../../state/app';
import { Help, Term } from '../common/Help';
import { Icon } from '../common/Icon';
import { Empty, RoleBadge, StageChip } from '../common/bits';

const EPS = 1e-9;

/** Table cells: seconds are shown as plain milliseconds (the unit is in the header). */
function cellUnit(u: string) {
  return u === 's' ? 'ms' : u;
}
function fmtCell(v: number | null, unit: string): string {
  if (unit !== 's' || v === null || !Number.isFinite(v)) return fmtVal(v, unit);
  const ms = v * 1000;
  const a = Math.abs(ms);
  return (ms < 0 ? '−' : '') + (a >= 100 ? f.int(Math.round(a)) : f.num(a, 3));
}

function fmtDelta(v: number, unit: string): string {
  if (Math.abs(v) <= EPS) return '±0';
  return (v > 0 ? '+' : '−') + fmtVal(Math.abs(v), unit);
}

export function ExplainView({ ev }: { ev: RoutedEvent }) {
  const cluster = useData((s) => s.session?.cluster ?? null);
  const params = useData((s) => s.snap?.router.params ?? null);
  const routerKind = useData((s) => s.snap?.router.kind ?? null);
  const promptTokens = useData((s) => s.snap?.requests.find((r) => r.id === ev.request)?.prompt_tokens ?? s.done.find((r) => r.id === ev.request)?.prompt_tokens ?? null);
  const ex = ev.explain;
  const sorted = useMemo(() => (ex ? [...ex.candidates].sort((a, b) => a.cost - b.cost) : []), [ex]);
  const chosen = sorted.find((c) => c.worker === ev.worker) ?? null;
  const runnerUp = sorted.find((c) => c.worker !== ev.worker) ?? null;
  const [compareTo, setCompareTo] = useState<number | null>(null);
  const other = sorted.find((c) => c.worker === compareTo) ?? runnerUp;

  if (!cluster) return null;
  const names = ex ? termNames(ex.candidates) : [];
  // Columns that are 0 for every candidate say nothing about this decision.
  const shown = ex ? names.filter((n) => ex.candidates.some((c) => Math.abs(termValue(c, n) ?? 0) > EPS)) : [];
  const hidden = names.filter((n) => !shown.includes(n));
  const colors = termColors(names);
  const unit = costUnit(names);
  const additive = ex ? termsAreAdditive(ex.candidates) : false;
  const blocks = promptTokens !== null ? Math.floor(promptTokens / cluster.kv_block_size) : null;
  const sampled = !!ex?.candidates.some((c) => c.probability !== null && c.probability !== undefined);
  const w = (id: number): WorkerInfo | undefined => cluster.workers[id];
  const minCost = sorted.length ? sorted[0].cost : 0;
  const chosenIsCheapest = chosen !== null && Math.abs(chosen.cost - minCost) <= 1e-6 * Math.max(1, Math.abs(minCost));
  const ties = chosen ? sorted.filter((c) => Math.abs(c.cost - chosen.cost) <= 1e-6 * Math.max(1, Math.abs(chosen.cost))).length : 0;
  const showOverlap = ev.stage === 'prefill' || sorted.some((c) => c.overlap_blocks > 0);
  const note = parseNote(ex?.note);
  const liveKnobs = ex && routerKind === ex.policy ? params : null;
  const knobs = knobsIn([note.formula, ...note.rule].join(' '), liveKnobs);

  return (
    <div className="detail explain">
      <header className="detail-head">
        <h2>
          Routing decision <Help term="route-stage" />
        </h2>
        <div className="detail-sub">
          <StageChip stage={ev.stage} /> for{' '}
          <button type="button" className="linklike mono" onClick={() => actions.select({ kind: 'request', id: ev.request })}>
            {f.reqId(ev.request)}
          </button>{' '}
          at {f.simClock(ev.at_us, 3)}
        </div>
      </header>

      <section className="verdict">
        {ev.worker === null ? (
          <p>
            <span className="status-tag status-critical">rejected</span> The router shed this request{ex?.note ? `: ${ex.note}` : '.'}
          </p>
        ) : (
          <p>
            <strong>{ex?.policy ?? 'router'}</strong> chose <WorkerName info={w(ev.worker)} />
            {chosen && names.length > 0 && (
              <>
                {' '}
                with cost <strong className="num">{fmtVal(chosen.cost, unit)}</strong>
                {unit && unit !== 's' ? ` ${unit}` : ''}
              </>
            )}
            {runnerUp && chosen && names.length > 0 && (
              <>
                ; next best <WorkerName info={w(runnerUp.worker)} /> at <span className="num">{fmtVal(runnerUp.cost, unit)}</span> (
                <span className="num">{fmtDelta(runnerUp.cost - chosen.cost, unit)}</span>)
              </>
            )}
            .{' '}
            {sampled && !chosenIsCheapest && names.length > 0 && (
              <span className="muted">This policy draws at random with the probabilities in the P(pick) column, so the pick is not necessarily the cheapest.</span>
            )}
            {!sampled && chosen && !chosenIsCheapest && names.length > 0 && (
              <span className="muted">Not the lowest cost: this policy does not choose by cost alone.</span>
            )}
            {!sampled && chosenIsCheapest && ties > 1 && <span className="muted">{ties} candidates tie at this cost; the router broke the tie.</span>}
          </p>
        )}
      </section>

      {ex && (note.scope.length > 0 || note.formula || note.rule.length > 0) && (
        <section className="detail-section how-box">
          <h3>
            How {ex.policy} decided <Help term={ex.policy.startsWith('kv') ? 'cost-function' : 'routers'} />
          </h3>
          {note.scope.length > 0 && <p className="small">{note.scope.join(' · ')}</p>}
          {note.formula && <pre className="formula">{note.formula}</pre>}
          {note.rule.length > 0 && <p className="small">{note.rule.join(' · ')}.</p>}
          {knobs.length > 0 && (
            <p className="knob-chips small">
              <span className="muted">Live knobs:</span>
              {knobs.map(([k, v]) => (
                <code key={k} className="knob-chip">
                  {k} = {f.num(v, 4)}
                </code>
              ))}
            </p>
          )}
          {ex && routerKind !== null && routerKind !== ex.policy && (
            <p className="muted small">The router has been switched to {routerKind} since this decision; its knob values are not shown.</p>
          )}
        </section>
      )}

      {!ex ? (
        <Empty>This router did not report an explanation for the decision.</Empty>
      ) : (
        <>
          <section className="detail-section">
            <h3>
              Candidates <span className="muted">({sorted.length})</span>
              {blocks !== null && showOverlap && (
                <span className="muted small h3-note">
                  prompt {f.int(promptTokens)} tok = {f.int(blocks)} full blocks of {cluster.kv_block_size}
                </span>
              )}
            </h3>
            <div className="explain-table-wrap">
              <table className="table explain-table">
                <thead>
                  <tr>
                    <th>Worker</th>
                    {showOverlap && (
                      <th className="num">
                        <Term id="overlap">Overlap</Term>
                      </th>
                    )}
                    {shown.map((n) => (
                      <th key={n} className="num" title={n}>
                        <span className="legend-swatch" style={{ background: colors.get(n), borderColor: colors.get(n) }} /> {termLabel(n)}
                        {termUnit(n) && <span className="th-unit"> ({cellUnit(termUnit(n))})</span>}
                      </th>
                    ))}
                    {names.length > 0 && (
                      <th className="num">
                        Cost{unit && <span className="th-unit"> ({cellUnit(unit)})</span>}
                      </th>
                    )}
                    {sampled && <th className="num">P(pick)</th>}
                  </tr>
                </thead>
                <tbody>
                  {sorted.map((c, i) => {
                    const isChosen = c.worker === ev.worker;
                    const isOther = other?.worker === c.worker && !isChosen;
                    return (
                      <tr
                        key={c.worker}
                        className={`${isChosen ? 'chosen' : ''} ${isOther ? 'compared' : ''}`}
                        onClick={() => !isChosen && setCompareTo(c.worker)}
                        title={isChosen ? 'Chosen worker' : 'Click to compare with the chosen worker'}
                      >
                        <td title={`#${i + 1} by cost`}>
                          <WorkerName info={w(c.worker)} />
                          {isChosen && (
                            <span className="chosen-mark" title="Chosen worker">
                              <Icon name="check" size={11} />
                            </span>
                          )}
                        </td>
                        {showOverlap && (
                          <td className="num">
                            <span className="overlap-cell">
                              <span className="num">
                                {c.overlap_blocks}
                                {blocks !== null && <span className="muted">/{blocks}</span>}
                              </span>
                              {blocks !== null && blocks > 0 && (
                                <span className="mini-meter">
                                  <span style={{ width: `${Math.min(100, (c.overlap_blocks / blocks) * 100)}%` }} />
                                </span>
                              )}
                            </span>
                          </td>
                        )}
                        {shown.map((n) => {
                          const v = termValue(c, n);
                          return (
                            <td key={n} className={`num ${v !== null && v < 0 ? 'neg' : ''} ${v === 0 ? 'zero' : ''}`} title={fmtVal(v, termUnit(n) || unit)}>
                              {fmtCell(v, termUnit(n) || unit)}
                            </td>
                          );
                        })}
                        {names.length > 0 && (
                          <td className="num cost-cell" title={fmtVal(c.cost, unit)}>
                            <strong>{fmtCell(c.cost, unit)}</strong>
                          </td>
                        )}
                        {sampled && <td className="num">{f.pct(c.probability ?? null, 1)}</td>}
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {chosen && names.length > 0 && (
              <div className="arith">
                <Arithmetic c={chosen} names={names} unit={unit} label={w(chosen.worker)?.name ?? `w${chosen.worker}`} additive={additive} />
                {other && other.worker !== chosen.worker && (
                  <Arithmetic c={other} names={names} unit={unit} label={w(other.worker)?.name ?? `w${other.worker}`} additive={additive} />
                )}
              </div>
            )}
            {hidden.length > 0 && (
              <p className="muted small">
                0 for every candidate (not shown):{' '}
                {hidden.map((n, i) => (
                  <span key={n}>
                    {i > 0 && ', '}
                    <code>{n}</code>
                  </span>
                ))}
                .
              </p>
            )}
            <p className="muted small">
              {names.length === 0
                ? 'This policy reports no cost terms: the candidates are listed for reference only.'
                : additive
                  ? 'Lower cost wins. Each row: the named terms add up to the cost (negative terms are credits).'
                  : 'Lower cost wins. The terms explain the cost but do not simply add up to it.'}
            </p>
          </section>

          {names.length > 0 && additive && <CostBars sorted={sorted} chosenId={ev.worker} names={names} colors={colors} unit={unit} w={w} />}

          {chosen && other && names.length > 0 && <WhyNot chosen={chosen} other={other} names={names} unit={unit} w={w} blocks={blocks} showOverlap={showOverlap} />}
        </>
      )}
    </div>
  );
}

/** "pc-1/gpu0: 33.41 incoming prompt − 20 overlap credit + 34 incoming active = 47.41" (zero terms omitted). */
function Arithmetic({ c, names, unit, label, additive }: { c: CandidateScore; names: string[]; unit: string; label: string; additive: boolean }) {
  const parts = names.map((n) => ({ n, v: termValue(c, n) ?? 0 })).filter((x) => Math.abs(x.v) > EPS);
  return (
    <p className="arith-line small">
      <span className="arith-who">{label}</span>{' '}
      {parts.length === 0 ? (
        <span className="muted">all terms 0</span>
      ) : (
        parts.map((x, i) => (
          <span key={x.n}>
            {i === 0 ? (x.v < 0 ? '−' : '') : x.v < 0 ? ' − ' : ' + '}
            <span className="num">{fmtVal(Math.abs(x.v), termUnit(x.n) || unit)}</span> <span className="muted">{termLabel(x.n)}</span>
          </span>
        ))
      )}{' '}
      {additive ? '=' : '→'} <strong className="num">{fmtVal(c.cost, unit)}</strong>
    </p>
  );
}

/**
 * Positive terms stack left to right; credits (negative terms) sit in a thin
 * hatched lane under the right end of the stack; the tick marks the net cost.
 */
function CostBars({
  sorted,
  chosenId,
  names,
  colors,
  unit,
  w,
}: {
  sorted: CandidateScore[];
  chosenId: number | null;
  names: string[];
  colors: Map<string, string>;
  unit: string;
  w: (id: number) => WorkerInfo | undefined;
}) {
  const rows = sorted.slice(0, 16);
  const pos = (c: CandidateScore) => c.terms.reduce((a, t) => a + Math.max(0, t.value), 0);
  const max = Math.max(EPS, ...rows.map(pos));
  const hasCredit = rows.some((c) => c.terms.some((t) => t.value < 0));
  return (
    <section className="detail-section">
      <h3>Cost, term by term</h3>
      <div className="costbars">
        {rows.map((c) => {
          const P = pos(c);
          const neg = c.terms.filter((t) => t.value < 0);
          const N = neg.reduce((a, t) => a - t.value, 0);
          return (
            <div key={c.worker} className={`costbar-row ${c.worker === chosenId ? 'chosen' : ''}`}>
              <span className="costbar-name">{w(c.worker)?.name ?? `w${c.worker}`}</span>
              <span className="costbar-track">
                <span className="costbar-lane">
                  {c.terms
                    .filter((t) => t.value > 0)
                    .map((t) => (
                      <span
                        key={t.name}
                        className="costbar-seg"
                        style={{ width: `${(t.value / max) * 100}%`, background: colors.get(t.name) }}
                        title={`${termLabel(t.name)}: ${fmtVal(t.value, termUnit(t.name) || unit)}`}
                      />
                    ))}
                </span>
                {hasCredit && (
                  <span className="costbar-credit-lane">
                    {N > EPS && (
                      <span
                        className="costbar-credit"
                        style={{ left: `${(Math.max(0, P - N) / max) * 100}%`, width: `${(Math.min(N, P) / max) * 100}%` }}
                        title={neg.map((t) => `${termLabel(t.name)}: ${fmtVal(t.value, termUnit(t.name) || unit)}`).join(', ')}
                      />
                    )}
                  </span>
                )}
                {N > EPS && <span className="costbar-tick" style={{ left: `${(Math.max(0, c.cost) / max) * 100}%` }} title={`net cost ${fmtVal(c.cost, unit)}`} />}
              </span>
              <span className="costbar-val num">{fmtVal(c.cost, unit)}</span>
            </div>
          );
        })}
        {sorted.length > 16 && <p className="muted small">+ {sorted.length - 16} more in the table above</p>}
      </div>
      <div className="legend-row">
        {names.map((n) => (
          <span key={n} className="legend-item">
            <span className={`legend-swatch ${rows.some((c) => (termValue(c, n) ?? 0) < 0) ? 'hatched' : ''}`} style={{ background: colors.get(n), borderColor: colors.get(n) }} />
            {termLabel(n)}
          </span>
        ))}
        {hasCredit && <span className="muted small">hatched lane = credits subtracted; tick = net cost</span>}
      </div>
    </section>
  );
}

function WorkerName({ info }: { info: WorkerInfo | undefined }) {
  if (!info) return <span className="muted">?</span>;
  return (
    <button
      type="button"
      className="linklike worker-name"
      onClick={(e) => {
        e.stopPropagation();
        actions.select({ kind: 'worker', id: info.id });
      }}
      title={`${info.name} · ${info.gpu.name}`}
    >
      <RoleBadge role={info.role} compact />
      {info.name}
    </button>
  );
}

function WhyNot({
  chosen,
  other,
  names,
  unit,
  w,
  blocks,
  showOverlap,
}: {
  chosen: CandidateScore;
  other: CandidateScore;
  names: string[];
  unit: string;
  w: (id: number) => WorkerInfo | undefined;
  blocks: number | null;
  showOverlap: boolean;
}) {
  const dCost = other.cost - chosen.cost;
  const dOverlap = other.overlap_blocks - chosen.overlap_blocks;
  const tol = 1e-6 * Math.max(1, Math.abs(chosen.cost));
  const biggest = names
    .map((n) => ({ n, d: (termValue(other, n) ?? 0) - (termValue(chosen, n) ?? 0) }))
    .filter((x) => Math.abs(x.d) > EPS)
    .sort((a, b) => b.d - a.d)[0];
  return (
    <section className="detail-section whynot">
      <h3>Why not {w(other.worker)?.name ?? `w${other.worker}`}?</h3>
      <table className="table compact">
        <thead>
          <tr>
            <th />
            <th className="num">{w(other.worker)?.name}</th>
            <th className="num">{w(chosen.worker)?.name} (chosen)</th>
            <th className="num">difference</th>
          </tr>
        </thead>
        <tbody>
          {showOverlap && (
            <tr>
              <td>overlap blocks</td>
              <td className="num">{other.overlap_blocks}</td>
              <td className="num">{chosen.overlap_blocks}</td>
              <td className="num">{f.signed(dOverlap)}</td>
            </tr>
          )}
          {names.map((n) => {
            const a = termValue(other, n);
            const b = termValue(chosen, n);
            const d = a !== null && b !== null ? a - b : null;
            const u = termUnit(n) || unit;
            return (
              <tr key={n}>
                <td>{termLabel(n)}</td>
                <td className="num">{fmtVal(a, u)}</td>
                <td className="num">{fmtVal(b, u)}</td>
                <td className={`num ${d !== null && d > EPS ? 'worse' : d !== null && d < -EPS ? 'better' : ''}`}>{d === null ? '—' : fmtDelta(d, u)}</td>
              </tr>
            );
          })}
        </tbody>
        <tfoot>
          <tr>
            <td>
              <strong>cost</strong>
            </td>
            <td className="num">{fmtVal(other.cost, unit)}</td>
            <td className="num">{fmtVal(chosen.cost, unit)}</td>
            <td className={`num ${dCost > tol ? 'worse' : dCost < -tol ? 'better' : ''}`}>
              <strong>{fmtDelta(dCost, unit)}</strong>
            </td>
          </tr>
        </tfoot>
      </table>
      <p className="small">
        {dCost > tol ? (
          <>
            It costs <strong>{fmtVal(dCost, unit)}</strong> more.{' '}
            {showOverlap && dOverlap < 0 && (
              <>
                It caches {Math.abs(dOverlap)} fewer prompt block{Math.abs(dOverlap) === 1 ? '' : 's'}
                {blocks !== null ? ` (${other.overlap_blocks} of ${blocks})` : ''}, so more of the prompt would have to be prefilled there.{' '}
              </>
            )}
            {biggest && biggest.d > 0 && (
              <>
                The biggest difference is <code>{biggest.n}</code> ({fmtDelta(biggest.d, termUnit(biggest.n) || unit)}).
              </>
            )}
          </>
        ) : dCost < -tol ? (
          <>It was actually cheaper by {fmtVal(-dCost, unit)}: the policy picked by sampling or by a rule other than lowest cost.</>
        ) : (
          <>Same cost: a tie, broken by the policy.</>
        )}
      </p>
      <p className="muted small">Click another row in the table to compare it instead.</p>
    </section>
  );
}
