// Generic unidirectional state machine (shared across Unplug, Omono, and Dotwork):
// one state, stamped past-tense events in, pure Immer reducer, engines for all side effects.
// Knows nothing about any host app.
//
//   dispatch(event):
//     1. stamp with id & timestamp so reducers never touch a clock or RNG
//     2. state = reducer(state, stamped)
//     3. every engine sees (stamped, state, before)
//     4. every listener sees (state, stamped)
//
// Re-entrant dispatches queue in FIFO order so every engine and listener sees one order.

import { freeze, produce } from 'immer';

export type BaseEvent = { type: string };
export type Stamped<E extends BaseEvent> = E & { id: string; at: string };
export type Reducer<S, E extends BaseEvent> = (state: S, event: Stamped<E>) => S;
export type Recipe<S, E extends BaseEvent> = (draft: S, event: Stamped<E>) => void;
export type MachineDeps = { ids: () => string; clock: () => string };
export type Deps = MachineDeps;
export type Dispatch<E extends BaseEvent> = (event: E) => void;

export type Engine<S, E extends BaseEvent> = {
  handleEvent?: (event: Stamped<E>, state: S, before: S) => void;
  dispose?: () => void;
};

export type EngineCreator<S, E extends BaseEvent, D = unknown> = (
  machine: { dispatch: Dispatch<E>; getState: () => S },
  deps: D,
) => Engine<S, E>;

export type Machine<S, E extends BaseEvent> = {
  dispatch: Dispatch<E>;
  getState: () => S;
  subscribe: (listener: (state: S, event: Stamped<E>) => void) => () => void;
  dispose: () => void;
};

let made = 0;

export const defaultDeps = (): MachineDeps => {
  const m = ++made;
  let n = 0;
  return {
    ids: () => `e${m}-${++n}`,
    clock: () => new Date().toISOString(),
  };
};

export function createMachine<S, E extends BaseEvent, D extends object = object>(options: {
  reducer: Reducer<S, E>;
  engines?: EngineCreator<S, E, D>[];
  initialState: S;
  deps?: D & Partial<MachineDeps>;
  listener?: (state: S, event: Stamped<E>) => void;
}): Machine<S, E> {
  const rawDeps = options.deps;
  const hasIds = typeof rawDeps?.ids === 'function';
  const hasClock = typeof rawDeps?.clock === 'function';
  const fallback = hasIds && hasClock ? null : defaultDeps();
  const deps = (
    rawDeps && hasIds && hasClock
      ? rawDeps
      : Object.assign(
          Object.create(rawDeps ? Object.getPrototypeOf(rawDeps) : Object.prototype),
          rawDeps,
          {
            ids: hasIds ? () => rawDeps!.ids!() : fallback!.ids,
            clock: hasClock ? () => rawDeps!.clock!() : fallback!.clock,
          },
        )
  ) as D & MachineDeps;
  let state = freeze(options.initialState, true);
  let handling = false;
  let disposed = false;
  const waiting: E[] = [];
  let engines: Engine<S, E>[] = [];
  const listeners = new Set<(state: S, event: Stamped<E>) => void>(
    options.listener ? [options.listener] : [],
  );

  const dispatch: Dispatch<E> = (event) => {
    if (disposed) return;
    waiting.push(event);
    if (handling) return;
    drain();
  };

  const drain = () => {
    handling = true;
    try {
      while (waiting.length > 0 && !disposed) {
        const stamped = { ...waiting.shift()!, id: deps.ids(), at: deps.clock() } as Stamped<E>;
        const before = state;
        state = options.reducer(state, stamped);
        for (const engine of engines) {
          engine.handleEvent?.(stamped, state, before);
        }
        for (const listener of [...listeners]) {
          listener(state, stamped);
        }
      }
    } finally {
      handling = false;
    }
  };

  const getState = () => state;

  // An engine may dispatch while being created; queue until every engine exists.
  handling = true;
  try {
    engines = (options.engines ?? []).map((make) => make({ dispatch, getState }, deps));
  } finally {
    handling = false;
  }
  drain();

  return {
    dispatch,
    getState,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    dispose: () => {
      if (disposed) return;
      disposed = true;
      waiting.length = 0;
      for (const engine of engines) engine.dispose?.();
      listeners.clear();
    },
  };
}

/**
 * Compose multiple Immer recipes over the whole state into a single pure reducer.
 * Immer freezes the output and preserves structural sharing for untouched branches.
 */
export const reducers =
  <S, E extends BaseEvent>(...all: Recipe<S, E>[]): Reducer<S, E> =>
  (state, event) =>
    produce(state, (draft) => {
      for (const recipe of all) recipe(draft as S, event);
    });
