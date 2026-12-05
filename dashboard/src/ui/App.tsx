import { useEffect, useState } from 'react';
import { actions, data, ui, useData, useUi, type Tab } from '../state/app';
import { ChartsPanel } from './charts/ChartsPanel';
import { Help } from './common/Help';
import { Icon } from './common/Icon';
import { LegendItem } from './common/bits';
import { ComparePanel } from './compare/ComparePanel';
import { DecisionsPanel } from './decisions/DecisionsPanel';
import { Glossary } from './Glossary';
import { Inspector } from './inspector/Inspector';
import { KpiStrip } from './KpiStrip';
import { RequestsPanel } from './requests/RequestsPanel';
import { StartScreen } from './StartScreen';
import { FinishedBanner, SummaryPanel } from './summary/SummaryPanel';
import { TopBar } from './TopBar';
import { Topology } from './topology/Topology';
import { TRANSFER } from '../lib/semantics';

export function App() {
  const loaded = useData((s) => s.loaded);
  useKeyboard();
  return (
    <div className="app">
      <TopBar />
      {loaded === 'sim' ? (
        <>
          <KpiStrip />
          <RunView />
        </>
      ) : (
        <StartScreen />
      )}
      <Glossary />
      <Toasts />
    </div>
  );
}

const TABS: { id: Tab; label: string }[] = [
  { id: 'charts', label: 'Charts' },
  { id: 'requests', label: 'Requests' },
  { id: 'decisions', label: 'Router decisions' },
  { id: 'compare', label: 'Compare routers' },
  { id: 'summary', label: 'Run summary' },
];

const TOPO_SIZES = { s: 0.34, m: 0.5, l: 0.72 } as const;

function RunView() {
  const tab = useUi((s) => s.tab);
  const wide = useUi((s) => s.selection?.kind === 'decision');
  const [size, setSize] = useState<keyof typeof TOPO_SIZES>('m');
  const [vh, setVh] = useState(window.innerHeight);
  useEffect(() => {
    const on = () => setVh(window.innerHeight);
    window.addEventListener('resize', on);
    return () => window.removeEventListener('resize', on);
  }, []);
  const topoH = Math.max(260, Math.round(vh * TOPO_SIZES[size]));
  return (
    <div className={`body ${wide ? 'insp-wide' : ''}`}>
      <main className="main">
        <FinishedBanner />
        <section className="panel topo-panel">
          <div className="panel-head">
            <h2>
              Cluster <Help term="worker" />
            </h2>
            <TopoLegend />
            <div className="seg small-seg" role="group" aria-label="Topology size">
              {(Object.keys(TOPO_SIZES) as (keyof typeof TOPO_SIZES)[]).map((k) => (
                <button key={k} type="button" className={`seg-btn ${size === k ? 'on' : ''}`} onClick={() => setSize(k)} title="Topology height">
                  {k.toUpperCase()}
                </button>
              ))}
            </div>
          </div>
          <Topology height={topoH} />
        </section>
        <nav className="tabs" role="tablist">
          {TABS.map((t, i) => (
            <button key={t.id} type="button" role="tab" aria-selected={tab === t.id} className={`tab ${tab === t.id ? 'on' : ''}`} onClick={() => actions.setTab(t.id)} title={`${t.label} (${i + 1})`}>
              {t.label}
            </button>
          ))}
        </nav>
        <section className="panel tab-panel" role="tabpanel">
          {tab === 'charts' && <ChartsPanel />}
          {tab === 'requests' && <RequestsPanel />}
          {tab === 'decisions' && <DecisionsPanel />}
          {tab === 'compare' && <ComparePanel />}
          {tab === 'summary' && <SummaryPanel />}
        </section>
      </main>
      <Inspector />
    </div>
  );
}

function TopoLegend() {
  const hasEncode = useData((s) => s.session?.hasEncode ?? false);
  const disagg = useData((s) => s.session?.disaggregated ?? false);
  return (
    <div className="legend-row topo-legend">
      <LegendItem color="var(--c-prefill)" label="prefilling" />
      {disagg && <LegendItem color="var(--c-kv)" label="awaiting KV" />}
      <LegendItem color="var(--c-decode)" label="decoding" />
      <span className="legend-sep" />
      <LegendItem color="var(--c-pinned)" label="KV pinned" />
      <LegendItem color="var(--c-cache)" label="KV cached" />
      {(hasEncode || disagg) && <span className="legend-sep" />}
      {hasEncode && <LegendItem color={TRANSFER.image.var} label="image" line />}
      {hasEncode && <LegendItem color={TRANSFER.embedding.var} label="embeddings" line />}
      {disagg && <LegendItem color={TRANSFER.kv.var} label="KV transfer" line />}
    </div>
  );
}

function Toasts() {
  const toasts = useUi((s) => s.toasts);
  if (!toasts.length) return null;
  return (
    <div className="toasts" role="status" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={`toast toast-${t.kind}`}>
          {t.kind === 'error' && <Icon name="alert" />} {t.text}
        </div>
      ))}
    </div>
  );
}

const SPEED_STEPS = [0.25, 1, 5, 20, 100, 0];

function useKeyboard() {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const t = e.target as HTMLElement | null;
      const tag = t?.tagName;
      const typing = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || t?.isContentEditable;
      if (e.key === 'Escape') {
        const s = ui.get();
        if (s.glossary.open) actions.closeGlossary();
        else if (s.selection) actions.select(null);
        return;
      }
      if (typing) return;
      const loaded = data().get().loaded === 'sim';
      if (e.key === ' ' || e.code === 'Space') {
        if (!loaded) return;
        e.preventDefault();
        if (tag === 'BUTTON') (t as HTMLButtonElement).blur();
        void actions.togglePause();
      } else if (e.key === '.' && loaded && data().get().run?.state !== 'finished') {
        void actions.step(100);
      } else if ((e.key === '[' || e.key === ']') && loaded) {
        const cur = data().get().run?.speed ?? 1;
        const i = SPEED_STEPS.indexOf(cur);
        const idx = i < 0 ? 1 : i;
        const next = SPEED_STEPS[Math.max(0, Math.min(SPEED_STEPS.length - 1, idx + (e.key === ']' ? 1 : -1)))];
        void actions.setSpeed(next);
      } else if (e.key === 'g') {
        actions.openGlossary();
      } else if (loaded && ['1', '2', '3', '4', '5'].includes(e.key)) {
        actions.setTab(TABS[Number(e.key) - 1].id);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);
}
