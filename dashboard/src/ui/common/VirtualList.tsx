// Fixed-row-height windowed list: renders only the visible rows, so a list of
// thousands of requests or decisions costs the same as a list of thirty.

import { useEffect, useRef, useState, type ReactNode } from 'react';

interface Props {
  count: number;
  rowHeight: number;
  /** Visible height in px. */
  height: number;
  renderRow: (index: number) => ReactNode;
  overscan?: number;
  className?: string;
  /** Changing this scrolls back to the top. */
  resetKey?: unknown;
  ariaLabel?: string;
}

export function VirtualList({ count, rowHeight, height, renderRow, overscan = 6, className, resetKey, ariaLabel }: Props) {
  const ref = useRef<HTMLDivElement>(null);
  const [top, setTop] = useState(0);
  useEffect(() => {
    if (ref.current) ref.current.scrollTop = 0;
    setTop(0);
  }, [resetKey]);
  const first = Math.max(0, Math.floor(top / rowHeight) - overscan);
  const last = Math.min(count, Math.ceil((top + height) / rowHeight) + overscan);
  const rows: ReactNode[] = [];
  for (let i = first; i < last; i++) {
    rows.push(
      <div key={i} className="vrow" style={{ top: i * rowHeight, height: rowHeight }}>
        {renderRow(i)}
      </div>,
    );
  }
  return (
    <div
      ref={ref}
      className={`vlist ${className ?? ''}`}
      style={{ height }}
      onScroll={(e) => setTop((e.target as HTMLDivElement).scrollTop)}
      role="list"
      aria-label={ariaLabel}
    >
      <div style={{ height: count * rowHeight, position: 'relative' }}>{rows}</div>
    </div>
  );
}
