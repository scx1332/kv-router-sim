import { useRef } from 'react';

/**
 * `live`, or -- while `hold` is true -- the value it had when the hold began,
 * so a fast-moving list stands still under the pointer and a row can be
 * clicked. A different `runId` ends the hold: when a new run starts (which on
 * an always-on server can happen with nobody touching anything), rows of the
 * previous run must not linger on screen, nor be clickable into a run where
 * their ids mean other requests.
 */
export function useHeld<T>(live: T, hold: boolean, runId: number | null): T {
  const held = useRef<{ runId: number | null; value: T } | null>(null);
  if (!hold) held.current = null;
  else if (!held.current || held.current.runId !== runId) held.current = { runId, value: live };
  return held.current ? held.current.value : live;
}
