// Top bar: run identity, router + knobs, transport, clock, arrival scale,
// connection status. Each control subscribes to its own slice of state.

import { useEffect, useRef, useState, type ReactNode } from 'react';
import type { ParamSpec, RouterDescriptor } from '../api/types';
import * as f from '../lib/format';
import { actions, data, simNowEstimate, useData, useUi } from '../state/app';
import { shallow } from '../state/store';
import { Help } from './common/Help';
import { Icon } from './common/Icon';
import { Tip } from './common/Tip';

const SPEEDS = [0.25, 1, 5, 20, 100, 0];

export function TopBar() {
  const loaded = useData((s) => s.loaded === 'sim');
  return (
    <header className="topbar">
      <div className="brand">
        <span className="brand-mark" aria-hidden>
          <span />
          <span />
          <span />
        </span>
        <span className="brand-name">routerlab</span>
      </div>
      {loaded && <RunIdentity />}
      {loaded && <RouterControl />}
      {loaded && <Transport />}
      {loaded && <Clock />}
      {loaded && <ArrivalScale />}
      <div className="topbar-spacer" />
      <div className="topbar-end">
        <ConnBadge />
        <ThemeToggle />
        <button type="button" className="btn ghost" onClick={() => actions.openGlossary()} title="Glossary (g)" aria-label="Glossary">
          <Icon name="book" /> <span className="hide-md">Glossary</span>
        </button>
      </div>
    </header>
  );
}

// ------------------------------------------------------------------ popover

export function Popover({ button, children, label, align = 'left' }: { button: ReactNode; children: (close: () => void) => ReactNode; label: string; align?: 'left' | 'right' }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && setOpen(false);
    window.addEventListener('pointerdown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open]);
  return (
    <div className="popover-anchor" ref={ref}>
      <button type="button" className={`btn ${open ? 'active' : ''}`} aria-expanded={open} aria-label={label} onClick={() => setOpen((o) => !o)}>
        {button}
      </button>
      {open && (
        <div className={`popover ${align === 'right' ? 'popover-right' : ''}`} role="dialog" aria-label={label}>
          {children(() => setOpen(false))}
        </div>
      )}
    </div>
  );
}

// ------------------------------------------------------------- run identity

function RunIdentity() {
  const name = useData((s) => s.session?.scenario.name ?? '');
  const runId = useData((s) => s.session?.runId ?? 0);
  return (
    <div className="group run-id">
      <span className="eyebrow">Scenario</span>
      <Tip content={<div className="help-pop">Run #{runId}. Start another scenario or stop this one from the menu.</div>}>
        <span className="run-name">{name}</span>
      </Tip>
      <Popover label="New run" button={<span>New run…</span>}>{(close) => <NewRunForm onDone={close} />}</Popover>
    </div>
  );
}

export const START_SPEEDS = [1, 5, 20, 100, 0];

/** Speed for a new run ('' = leave the server's current speed). */
export function SpeedSelect({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  return (
    <select value={value} onChange={(e) => onChange(e.target.value)} aria-label="Speed of the new run">
      <option value="">as the server has it</option>
      {START_SPEEDS.map((v) => (
        <option key={v} value={String(v)}>
          {v === 0 ? 'max (flat out)' : `${f.speed(v)} real time`}
        </option>
      ))}
    </select>
  );
}

export function speedChoice(v: number | null | undefined): string {
  return v !== null && v !== undefined && START_SPEEDS.includes(v) ? String(v) : '';
}

export function NewRunForm({ onDone }: { onDone?: () => void }) {
  const meta = useData((s) => s.meta);
  const current = useData((s) => s.session?.scenario.name ?? null);
  const liveRouter = useData((s) => s.snap?.router ?? null);
  const liveSpeed = useData((s) => s.run?.speed ?? null);
  const [speed, setSpeed] = useState(() => speedChoice(liveSpeed));
  const initial = meta?.scenarios.find((m) => m.name === current)?.id ?? meta?.scenarios[0]?.id ?? '';
  const [scenarioId, setScenarioId] = useState(initial);
  const [router, setRouter] = useState<string>(liveRouter?.kind ?? '');
  const [busy, setBusy] = useState(false);
  if (!meta) return <div className="muted">Loading scenarios…</div>;
  const start = async () => {
    setBusy(true);
    const sameKind = liveRouter && liveRouter.kind === router;
    await actions.start({
      scenario_id: scenarioId,
      router: router ? { kind: router, seed: 0, params: sameKind ? liveRouter!.params : {} } : null,
      ...(speed !== '' ? { speed: Number(speed) } : {}),
    });
    setBusy(false);
    onDone?.();
  };
  return (
    <div className="form">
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
      <p className="muted small">{meta.scenarios.find((s) => s.id === scenarioId)?.description}</p>
      <label className="field">
        <span>Router</span>
        <select value={router} onChange={(e) => setRouter(e.target.value)}>
          <option value="">Scenario default</option>
          {meta.routers.map((r) => (
            <option key={r.kind} value={r.kind}>
              {r.title}
            </option>
          ))}
        </select>
      </label>
      <label className="field">
        <span>Speed</span>
        <SpeedSelect value={speed} onChange={setSpeed} />
      </label>
      {speed === '0' && <p className="muted small">At max a 600 s scenario finishes in about a second; you land on its summary.</p>}
      <div className="form-actions">
        <button type="button" className="btn primary" disabled={busy || !scenarioId} onClick={start}>
          Start run
        </button>
        {current && (
          <button
            type="button"
            className="btn"
            onClick={() => {
              void actions.stop();
              onDone?.();
            }}
          >
            <Icon name="stop" /> Stop &amp; unload
          </button>
        )}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- router

function RouterControl() {
  const routers = useData((s) => s.meta?.routers ?? null);
  const kind = useData((s) => s.snap?.router.kind ?? s.session?.scenario.router.kind ?? '');
  const desc = routers?.find((r) => r.kind === kind);
  return (
    <div className="group">
      <span className="eyebrow">
        Router <Help term="routers" />
      </span>
      <select
        className="router-select"
        value={kind}
        aria-label="Routing policy"
        onChange={(e) => {
          const d = routers?.find((r) => r.kind === e.target.value);
          const params: Record<string, number> = {};
          for (const p of d?.params ?? []) params[p.name] = p.default;
          void actions.setRouter({ kind: e.target.value, seed: 0, params });
        }}
      >
        {!desc && <option value={kind}>{kind || '—'}</option>}
        {routers?.map((r) => (
          <option key={r.kind} value={r.kind}>
            {r.title}
          </option>
        ))}
      </select>
      {desc && desc.params.length > 0 && (
        <Popover
          label="Router knobs"
          button={
            <>
              <Icon name="sliders" /> <span className="hide-sm">Knobs</span>
            </>
          }
        >
          {() => <RouterKnobs desc={desc} />}
        </Popover>
      )}
    </div>
  );
}

export function RouterKnobs({ desc }: { desc: RouterDescriptor }) {
  return (
    <div className="knobs">
      <div className="knobs-head">
        <strong>{desc.title}</strong>
        <p className="muted small">{desc.description}</p>
      </div>
      {desc.params.map((p) => (
        <Knob key={p.name} spec={p} />
      ))}
      <p className="muted small">Changes apply live to the running router (SetRouterParam).</p>
    </div>
  );
}

function Knob({ spec }: { spec: ParamSpec }) {
  const live = useData((s) => s.snap?.router.params[spec.name] ?? null);
  const [draft, setDraft] = useState<number | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const value = draft ?? live ?? spec.default;
  const commit = (v: number) => {
    const clamped = Math.max(spec.min, Math.min(spec.max, v));
    setDraft(clamped);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      void actions.setRouterParam(spec.name, clamped).finally(() => setTimeout(() => setDraft(null), 400));
    }, 150);
  };
  const isBool = spec.min === 0 && spec.max === 1 && spec.step === 1;
  return (
    <div className="knob">
      <div className="knob-label">
        <code>{spec.name}</code>
        <Help>{spec.description}</Help>
        <span className="knob-value">{f.num(value, 4)}</span>
      </div>
      {isBool ? (
        <div className="seg">
          {[0, 1].map((v) => (
            <button key={v} type="button" className={`seg-btn ${value === v ? 'on' : ''}`} onClick={() => commit(v)}>
              {v === 0 ? 'off (0)' : 'on (1)'}
            </button>
          ))}
        </div>
      ) : (
        <div className="knob-row">
          <input
            type="range"
            min={spec.min}
            max={spec.max}
            step={spec.step || 'any'}
            value={value}
            onChange={(e) => commit(Number(e.target.value))}
            aria-label={spec.name}
          />
          <input
            type="number"
            className="num-input"
            min={spec.min}
            max={spec.max}
            step={spec.step || 'any'}
            value={value}
            onChange={(e) => {
              const v = Number(e.target.value);
              if (Number.isFinite(v)) commit(v);
            }}
            aria-label={`${spec.name} value`}
          />
        </div>
      )}
      <div className="knob-range muted small">
        <span>{f.num(spec.min, 4)}</span>
        <span>default {f.num(spec.default, 4)}</span>
        <span>{f.num(spec.max, 4)}</span>
      </div>
    </div>
  );
}

// ------------------------------------------------------------- transport

function Transport() {
  const { state, speed } = useData((s) => ({ state: s.run?.state ?? 'paused', speed: s.run?.speed ?? 1 }), shallow);
  const running = state === 'running';
  const finished = state === 'finished';
  return (
    <div className="group transport">
      <button
        type="button"
        className={`btn icon-btn ${running ? '' : 'primary'}`}
        onClick={() => void actions.togglePause()}
        disabled={finished}
        title={running ? 'Pause (space)' : 'Run (space)'}
        aria-label={running ? 'Pause' : 'Run'}
      >
        <Icon name={running ? 'pause' : 'play'} />
      </button>
      <button type="button" className="btn icon-btn" onClick={() => void actions.step(100)} disabled={finished} title="Step 100 ms of simulated time (.)" aria-label="Step 100 ms">
        <Icon name="step" />
      </button>
      <div className="seg" role="group" aria-label="Speed (simulated seconds per real second)">
        {SPEEDS.map((s) => (
          <button key={s} type="button" className={`seg-btn ${speed === s ? 'on' : ''}`} onClick={() => void actions.setSpeed(s)} title={s === 0 ? 'As fast as possible' : `${s} simulated s per real s`}>
            {f.speed(s)}
          </button>
        ))}
      </div>
    </div>
  );
}

function Clock() {
  const ref = useRef<HTMLSpanElement>(null);
  const { state, achieved, speed } = useData(
    (s) => ({ state: s.run?.state ?? 'paused', achieved: s.run?.achieved_speed ?? 0, speed: s.run?.speed ?? 1 }),
    shallow,
  );
  // The clock text updates in its own rAF loop (smooth, no React renders).
  useEffect(() => {
    let raf = 0;
    const loop = () => {
      if (ref.current) ref.current.textContent = f.simClock(simNowEstimate(data().get(), performance.now()));
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, []);
  const lagging = state === 'running' && speed > 0 && achieved < speed * 0.8;
  return (
    <div className="group clock">
      <span className="eyebrow">
        Sim time <Help term="sim-time" />
      </span>
      <span className="clock-time" ref={ref}>
        0:00.0
      </span>
      <span className={`clock-state state-${state}`}>
        {state === 'running' ? (
          <Tip content={<div className="help-pop">Achieved speed: simulated seconds per real second over the last moments{lagging ? '. Below target: the simulation cannot keep up.' : '.'}</div>}>
            <span className={lagging ? 'lag' : ''}>{f.speed(achieved)}</span>
          </Tip>
        ) : (
          state
        )}
      </span>
    </div>
  );
}

function ArrivalScale() {
  const live = useData((s) => s.snap?.arrival_scale ?? 1);
  const [draft, setDraft] = useState<number | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const v = draft ?? live;
  const x = Math.log2(Math.max(1 / 16, v));
  const commit = (scale: number) => {
    setDraft(scale);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      void actions.setArrivalScale(scale).finally(() => setTimeout(() => setDraft(null), 400));
    }, 120);
  };
  return (
    <div className="group arrival">
      <span className="eyebrow">
        Arrivals <Help term="arrival-scale" />
      </span>
      <input
        type="range"
        min={-3}
        max={3}
        step={0.05}
        value={x}
        onChange={(e) => commit(Math.round(2 ** Number(e.target.value) * 100) / 100)}
        onDoubleClick={() => commit(1)}
        aria-label="Arrival rate scale"
        title="Scale the scenario's session arrival rate (double-click: 1×)"
      />
      <span className="arrival-val">{f.num(v, 2)}×</span>
    </div>
  );
}

function ConnBadge() {
  const conn = useData((s) => s.conn, shallow);
  const ok = conn.state === 'open';
  const text = ok ? 'connected' : conn.state === 'connecting' ? 'connecting…' : 'reconnecting…';
  return (
    <Tip
      content={
        <div className="help-pop">
          <div className="help-pop-title">{conn.mode === 'mock' ? 'Demo data (in-browser mock)' : 'Live server'}</div>
          <div>{conn.label}</div>
          {conn.detail && <div className="muted">{conn.detail}</div>}
          {conn.mode === 'mock' && <div className="muted">Numbers come from a small fake simulation in this tab, not from the routerlab engine.</div>}
        </div>
      }
    >
      <span className={`conn ${ok ? 'ok' : 'bad'} ${conn.mode}`}>
        <span className="conn-dot" />
        {conn.mode === 'mock' ? <strong>DEMO</strong> : <strong>LIVE</strong>}
        <span className="hide-md">{text}</span>
      </span>
    </Tip>
  );
}

function ThemeToggle() {
  const theme = useUi((s) => s.theme);
  return (
    <button
      type="button"
      className="btn ghost icon-btn"
      onClick={() => actions.setTheme(theme === 'dark' ? 'light' : 'dark')}
      title={theme === 'dark' ? 'Light theme' : 'Dark theme'}
      aria-label="Toggle theme"
    >
      <Icon name={theme === 'dark' ? 'sun' : 'moon'} />
    </button>
  );
}
