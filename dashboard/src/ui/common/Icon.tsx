// Inline stroke icons (16px grid), coloured with currentColor.

const PATHS: Record<string, string> = {
  play: 'M5 3.5v9l7.5-4.5z',
  pause: 'M5 3.5v9M11 3.5v9',
  step: 'M4 3.5v9l6.5-4.5zM12.5 3.5v9',
  stop: 'M4 4h8v8H4z',
  book: 'M3 3.5h4a1.5 1.5 0 0 1 1.5 1.5v8A1.5 1.5 0 0 0 7 11.5H3zM13 3.5H9.5A1.5 1.5 0 0 0 8 5v8a1.5 1.5 0 0 1 1.5-1.5H13z',
  sun: 'M8 5.2a2.8 2.8 0 1 0 0 5.6 2.8 2.8 0 0 0 0-5.6zM8 1.5v1.6M8 12.9v1.6M1.5 8h1.6M12.9 8h1.6M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M3.4 12.6l1.1-1.1M11.5 4.5l1.1-1.1',
  moon: 'M12.8 10.2A5.2 5.2 0 0 1 5.8 3.2a5.2 5.2 0 1 0 7 7z',
  close: 'M4 4l8 8M12 4l-8 8',
  sliders: 'M3 4.5h6M11 4.5h2M3 11.5h2M7 11.5h6M10 3v3M6 10v3',
  alert: 'M8 2.5l6 10.5H2zM8 6.5v3M8 11.2v.3',
  skull: 'M4 9.5a4 4 0 1 1 8 0v2H4zM6.5 9a.6.6 0 1 0 0 .1M9.5 9a.6.6 0 1 0 0 .1M6.5 13.5v-2M9.5 13.5v-2',
  check: 'M3.5 8.5l3 3 6-7',
  freeze: 'M8 2v12M3 5l10 6M13 5L3 11',
  info: 'M8 7v4.5M8 4.6v.3M8 1.8a6.2 6.2 0 1 0 0 12.4A6.2 6.2 0 0 0 8 1.8z',
};

export function Icon({ name, size = 14, title }: { name: keyof typeof PATHS | string; size?: number; title?: string }) {
  const d = PATHS[name] ?? '';
  const filled = name === 'play' || name === 'step';
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill={filled ? 'currentColor' : 'none'}
      stroke="currentColor"
      strokeWidth={name === 'pause' ? 2.4 : 1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden={title ? undefined : true}
      role={title ? 'img' : undefined}
      className="icon"
    >
      {title && <title>{title}</title>}
      <path d={d} />
    </svg>
  );
}
