// In-place help: a small "?" that explains a term on hover/focus and opens
// the glossary entry on click.

import type { ReactNode } from 'react';
import { GLOSSARY_BY_ID } from '../../lib/glossary';
import { actions } from '../../state/app';
import { Tip } from './Tip';

export function Help({ term, children, label }: { term?: string; children?: ReactNode; label?: string }) {
  const entry = term ? GLOSSARY_BY_ID.get(term) : undefined;
  const body = children ?? entry?.short;
  return (
    <Tip
      className="help"
      content={
        <div className="help-pop">
          {entry && <div className="help-pop-title">{entry.term}</div>}
          <div>{body}</div>
          {entry?.formula && <pre className="formula small">{entry.formula}</pre>}
          {entry && <div className="help-pop-more">Click for the glossary</div>}
        </div>
      }
    >
      <button
        type="button"
        className="help-btn"
        aria-label={label ?? `Explain ${entry?.term ?? 'this'}`}
        onClick={(e) => {
          e.stopPropagation();
          if (term) actions.openGlossary(term);
        }}
      >
        ?
      </button>
    </Tip>
  );
}

/** A term with a dotted underline that explains itself. */
export function Term({ id, children }: { id: string; children: ReactNode }) {
  const entry = GLOSSARY_BY_ID.get(id);
  return (
    <Tip content={<div className="help-pop">{entry ? entry.short : null}</div>}>
      <button type="button" className="term" onClick={() => actions.openGlossary(id)}>
        {children}
      </button>
    </Tip>
  );
}
