// Hover / focus popover rendered in a portal (never clipped by scroll
// containers). Content is shown on pointer hover and keyboard focus alike.

import { useCallback, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';

interface TipProps {
  content: ReactNode | (() => ReactNode);
  children: ReactNode;
  /** Wrapper element; inline by default. */
  as?: 'span' | 'div';
  className?: string;
  placement?: 'below' | 'above' | 'right';
  delay?: number;
  maxWidth?: number;
}

export function Tip({ content, children, as = 'span', className, placement = 'below', delay = 120, maxWidth = 320 }: TipProps) {
  const ref = useRef<HTMLElement | null>(null);
  const [open, setOpen] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const show = useCallback(() => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => setOpen(true), delay);
  }, [delay]);
  const hide = useCallback(() => {
    if (timer.current) clearTimeout(timer.current);
    setOpen(false);
  }, []);

  const Tag = as;
  return (
    <Tag
      ref={ref as never}
      className={className}
      onPointerEnter={show}
      onPointerLeave={hide}
      onFocus={show}
      onBlur={hide}
    >
      {children}
      {open && ref.current && (
        <Floating anchor={ref.current} placement={placement} maxWidth={maxWidth}>
          {typeof content === 'function' ? content() : content}
        </Floating>
      )}
    </Tag>
  );
}

function Floating({ anchor, placement, maxWidth, children }: { anchor: HTMLElement; placement: 'below' | 'above' | 'right'; maxWidth: number; children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);
  useLayoutEffect(() => {
    const a = anchor.getBoundingClientRect();
    const b = box.current?.getBoundingClientRect();
    if (!b) return;
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    let left: number;
    let top: number;
    if (placement === 'right') {
      left = a.right + 8;
      top = a.top;
      if (left + b.width > vw - 8) left = a.left - b.width - 8;
    } else {
      left = a.left + a.width / 2 - b.width / 2;
      top = placement === 'above' ? a.top - b.height - 8 : a.bottom + 8;
      if (top + b.height > vh - 8) top = a.top - b.height - 8;
      if (top < 8) top = a.bottom + 8;
    }
    left = Math.max(8, Math.min(left, vw - b.width - 8));
    top = Math.max(8, Math.min(top, vh - b.height - 8));
    setPos({ left, top });
  }, [anchor, placement]);
  return createPortal(
    <div
      ref={box}
      className="tip"
      role="tooltip"
      style={{ maxWidth, left: pos?.left ?? -9999, top: pos?.top ?? -9999, visibility: pos ? 'visible' : 'hidden' }}
    >
      {children}
    </div>,
    document.body,
  );
}
