// React 19 bindings for @fourthplaces/machine.
// Only an app's containers import these hooks.

import { createContext, useCallback, useContext, useRef, useSyncExternalStore } from 'react';
import type { ReactNode } from 'react';
import type { BaseEvent, Dispatch, Machine } from './machine.ts';

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const MachineContext = createContext<Machine<any, any> | null>(null);

function useMachine<S, E extends BaseEvent>(): Machine<S, E> {
  const machine = useContext(MachineContext);
  if (!machine) {
    throw new Error('There is no machine. Wrap the app in <MachineProvider>.');
  }
  return machine as Machine<S, E>;
}

export function MachineProvider<S, E extends BaseEvent>(props: {
  machine: Machine<S, E>;
  children: ReactNode;
}) {
  return (
    <MachineContext.Provider value={props.machine}>
      {props.children}
    </MachineContext.Provider>
  );
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (!value || typeof value !== 'object') return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

/** Shallow equality helper for selectors returning arrays or plain objects. */
export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  if (Array.isArray(a) && Array.isArray(b)) {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!Object.is(a[i], b[i])) return false;
    }
    return true;
  }
  if (!isPlainObject(a) || !isPlainObject(b)) return false;
  const ka = Object.keys(a);
  const kb = Object.keys(b);
  if (ka.length !== kb.length) return false;
  for (const k of ka) {
    if (!Object.prototype.hasOwnProperty.call(b, k) || !Object.is(a[k], b[k])) {
      return false;
    }
  }
  return true;
}

/**
 * Select a derived value from machine state.
 * Caches by (state reference, selector reference) so React 19's useSyncExternalStore
 * always receives a referentially stable snapshot when state has not changed.
 */
export function useSelector<S, T>(
  select: (state: S) => T,
  same: (a: T, b: T) => boolean = shallowEqual,
): T {
  const machine = useMachine<S, BaseEvent>();
  const cache = useRef<{ state: S; select: (s: S) => T; value: T } | null>(null);

  const getSnapshot = useCallback(() => {
    const state = machine.getState();
    if (cache.current && Object.is(cache.current.state, state) && cache.current.select === select) {
      return cache.current.value;
    }
    const next = select(state);
    if (cache.current && same(cache.current.value, next)) {
      cache.current = { state, select, value: cache.current.value };
      return cache.current.value;
    }
    cache.current = { state, select, value: next };
    return next;
  }, [machine, select, same]);

  const subscribe = useCallback(
    (onStoreChange: () => void) => machine.subscribe(() => onStoreChange()),
    [machine],
  );

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

export function useDispatch<E extends BaseEvent>(): Dispatch<E> {
  return useMachine<unknown, E>().dispatch;
}
