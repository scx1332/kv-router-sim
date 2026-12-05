// A minimal external store with selector subscriptions (useSyncExternalStore).
// Components subscribe to the smallest slice they render, so a 10 Hz snapshot
// re-renders only the leaves whose slice changed, never the whole tree.

import { useRef, useSyncExternalStore } from 'react';

export interface Store<S> {
  get(): S;
  set(next: S): void;
  update(fn: (s: S) => S): void;
  subscribe(listener: () => void): () => void;
}

export function createStore<S>(initial: S): Store<S> {
  let state = initial;
  const listeners = new Set<() => void>();
  const store: Store<S> = {
    get: () => state,
    set(next) {
      if (Object.is(next, state)) return;
      state = next;
      for (const l of [...listeners]) l();
    },
    update(fn) {
      store.set(fn(state));
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  return store;
}

export type Equality<T> = (a: T, b: T) => boolean;

/** Shallow equality for arrays and plain objects (one level deep). */
export function shallow<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return false;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (!Object.is(a[i], b[i])) return false;
    return true;
  }
  const ka = Object.keys(a as object);
  const kb = Object.keys(b as object);
  if (ka.length !== kb.length) return false;
  for (const k of ka) {
    if (!Object.is((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k])) return false;
  }
  return true;
}

/** Subscribe a component to `selector(store state)`. */
export function useSelector<S, T>(store: Store<S>, selector: (s: S) => T, eq: Equality<T> = Object.is): T {
  const cache = useRef<{ state: S; sel: (s: S) => T; value: T } | null>(null);
  const getSnapshot = () => {
    const state = store.get();
    const c = cache.current;
    if (c && c.state === state && c.sel === selector) return c.value;
    const value = selector(state);
    if (c && eq(c.value, value)) {
      cache.current = { state, sel: selector, value: c.value };
      return c.value;
    }
    cache.current = { state, sel: selector, value };
    return value;
  };
  return useSyncExternalStore(store.subscribe, getSnapshot, getSnapshot);
}
