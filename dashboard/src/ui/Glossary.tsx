// Glossary drawer, reachable from anywhere (top bar, "g", every "?").

import { useEffect, useMemo, useRef, useState } from 'react';
import { GLOSSARY, type GlossaryEntry } from '../lib/glossary';
import { actions, useUi } from '../state/app';
import { Icon } from './common/Icon';

const GROUPS: GlossaryEntry['group'][] = ['Latency & metrics', 'Inference engine', 'KV cache', 'Deployment', 'Routing', 'Simulation'];

export function Glossary() {
  const { open, focus } = useUi((s) => s.glossary);
  const [q, setQ] = useState('');
  const body = useRef<HTMLDivElement>(null);
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open) return;
    setQ('');
    const t = setTimeout(() => {
      if (focus) document.getElementById(`gl-${focus}`)?.scrollIntoView({ block: 'start' });
      else input.current?.focus();
    }, 30);
    return () => clearTimeout(t);
  }, [open, focus]);

  const list = useMemo(() => {
    const s = q.trim().toLowerCase();
    if (!s) return GLOSSARY;
    return GLOSSARY.filter((g) => `${g.term} ${g.short} ${(g.body ?? []).join(' ')}`.toLowerCase().includes(s));
  }, [q]);

  if (!open) return null;
  return (
    <div className="drawer-backdrop" onClick={() => actions.closeGlossary()}>
      <aside className="drawer" role="dialog" aria-label="Glossary" onClick={(e) => e.stopPropagation()}>
        <div className="drawer-head">
          <h2>Glossary</h2>
          <input ref={input} className="search" type="search" placeholder="Search terms…" value={q} onChange={(e) => setQ(e.target.value)} aria-label="Search glossary" />
          <button type="button" className="btn ghost icon-btn" onClick={() => actions.closeGlossary()} aria-label="Close glossary">
            <Icon name="close" />
          </button>
        </div>
        <div className="drawer-body" ref={body}>
          <p className="muted small">
            Definitions follow how routerlab models serving (docs/ARCHITECTURE.md). All times are simulated time.
          </p>
          {GROUPS.map((g) => {
            const items = list.filter((x) => x.group === g);
            if (!items.length) return null;
            return (
              <section key={g} className="gl-group">
                <h3>{g}</h3>
                {items.map((e) => (
                  <article key={e.id} id={`gl-${e.id}`} className={`gl-entry ${focus === e.id ? 'focus' : ''}`}>
                    <h4>{e.term}</h4>
                    <p>{e.short}</p>
                    {e.formula && <pre className="formula">{e.formula}</pre>}
                    {e.body?.map((p, i) => (
                      <p key={i} className="muted">
                        {p}
                      </p>
                    ))}
                    {e.see && (
                      <p className="small">
                        See also:{' '}
                        {e.see.map((id, i) => {
                          const t = GLOSSARY.find((x) => x.id === id);
                          return t ? (
                            <span key={id}>
                              {i > 0 && ', '}
                              <button type="button" className="linklike" onClick={() => actions.openGlossary(id)}>
                                {t.term.split(' — ')[0]}
                              </button>
                            </span>
                          ) : null;
                        })}
                      </p>
                    )}
                  </article>
                ))}
              </section>
            );
          })}
          {list.length === 0 && <p className="muted">No term matches “{q}”.</p>}
        </div>
      </aside>
    </div>
  );
}
