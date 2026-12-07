// React 19 bindings for @fourthplaces/machine.
// Containers import `useSelector` / `useDispatch` (or `createMachineHooks`) for the global store.
// Stateful local widgets import `useRecipe` (pure Immer reducer, zero effects) or
// `useInlineMachine` (scoped local machine with engines + StrictMode-safe disposal).

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useReducer,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import type { ReactNode } from 'react';
import { freeze, produce } from 'immer';
import {
  createMachine,
  defaultDeps,
  reducers,
  type BaseEvent,
  type Dispatch,
  type EngineCreator,
  type Machine,
  type MachineDeps,
  type Recipe,
  type Reducer,
  type Stamped,
} from './machine.ts';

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

/**
 * Create typed `useSelector` + `useDispatch` hooks bound to an application's `(State, Event)` types.
 * Eliminates per-app wrapper boilerplate while keeping `shallowEqual` as the default comparator.
 */
export function createMachineHooks<S, E extends BaseEvent>() {
  return {
    useSelector<T>(
      select: (state: S) => T,
      same: (a: T, b: T) => boolean = shallowEqual,
    ): T {
      return useSelector<S, T>(select, same);
    },
    useDispatch(): Dispatch<E> {
      return useDispatch<E>();
    },
  };
}

export type InlineMachineOptions<
  S,
  E extends BaseEvent,
  D extends object = object,
> = (
  | {
      /** Pure reducer `(state, stampedEvent) => nextState`. */
      reducer: Reducer<S, E>;
      recipe?: never;
    }
  | {
      /** Pure Immer recipe `(draft, stampedEvent) => void`. */
      recipe: Recipe<S, E>;
      reducer?: never;
    }
) & {
  engines?: EngineCreator<S, E, D>[];
  initialState: S | (() => S);
  deps?: D & Partial<MachineDeps>;
};

/**
 * Paperclip-style scoped local state machine (`useInlineMachine`).
 *
 * Instantiates a lightweight `@fourthplaces/machine` scoped to a single interactive widget,
 * subscribes via React 19's `useSyncExternalStore`, and disposes its engines cleanly on unmount
 * (including transparent recovery across React 19 `<StrictMode>` simulated unmount/remount).
 *
 * Pass the returned `machine` (3rd tuple element) to `<MachineProvider machine={machine}>`
 * when descendant components want to select slices via `useSelector`.
 */
export function useInlineMachine<
  S,
  E extends BaseEvent,
  D extends object = object,
>(options: InlineMachineOptions<S, E, D>): readonly [S, Dispatch<E>, Machine<S, E>] {
  const optionsRef = useRef(options);
  optionsRef.current = options;

  const makeMachine = (seedState?: S): Machine<S, E> => {
    const opts = optionsRef.current;
    const initialState =
      seedState !== undefined
        ? seedState
        : typeof opts.initialState === 'function'
          ? (opts.initialState as () => S)()
          : opts.initialState;
    const resolvedReducer: Reducer<S, E> =
      'recipe' in opts && opts.recipe
        ? reducers<S, E>(opts.recipe)
        : (opts.reducer as Reducer<S, E>);
    return createMachine<S, E, D>({
      reducer: resolvedReducer,
      engines: opts.engines,
      initialState,
      deps: opts.deps,
    });
  };

  const machineRef = useRef<Machine<S, E> | null>(null);
  if (!machineRef.current) {
    machineRef.current = makeMachine();
  }
  const disposedRef = useRef(false);
  const [, bumpInstanceVersion] = useState(0);

  useEffect(() => {
    if (disposedRef.current) {
      // React 19 StrictMode simulated unmount -> remount: rebuild a live machine seeded with
      // the prior state so engines and subscriptions re-attach cleanly, and trigger a re-render
      // so `useSyncExternalStore` rebinds to the new instance.
      disposedRef.current = false;
      machineRef.current = makeMachine(machineRef.current!.getState());
      bumpInstanceVersion((v) => v + 1);
    }
    const active = machineRef.current!;
    return () => {
      disposedRef.current = true;
      active.dispose();
    };
  }, []);

  const machine = machineRef.current;
  const subscribe = useCallback(
    (onStoreChange: () => void) => machine.subscribe(() => onStoreChange()),
    [machine],
  );
  const getSnapshot = useCallback(() => machine.getState(), [machine]);
  const state = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);

  // Stable dispatch wrapper always targets the active machine across StrictMode remounts.
  const dispatch: Dispatch<E> = useCallback((event) => {
    machineRef.current?.dispatch(event);
  }, []);

  return [state, dispatch, machine] as const;
}

/**
 * Pure Immer-backed local `useReducer` (`useRecipe`) with stamped `{ id, at }` events,
 * deep-frozen state, and zero `useEffect`s.
 * Replaces scattered `useState` + prop-sync `useEffect` hooks in stateful UI widgets.
 */
export function useRecipe<S, E extends BaseEvent>(
  recipe: Recipe<S, E>,
  initialState: S | (() => S),
  deps?: Partial<MachineDeps>,
): readonly [S, Dispatch<E>] {
  const depsRef = useRef<MachineDeps | null>(null);
  if (!depsRef.current) {
    const fallback = defaultDeps();
    depsRef.current = {
      ids: deps?.ids ?? fallback.ids,
      clock: deps?.clock ?? fallback.clock,
    };
  }

  const [state, rawDispatch] = useReducer(
    (prev: S, stamped: Stamped<E>) =>
      produce(prev, (draft) => {
        recipe(draft as S, stamped);
      }),
    initialState,
    (init) => freeze(typeof init === 'function' ? (init as () => S)() : init, true),
  );

  const dispatch: Dispatch<E> = useCallback((event) => {
    const d = depsRef.current!;
    rawDispatch({ ...event, id: d.ids(), at: d.clock() } as Stamped<E>);
  }, []);

  return [state, dispatch] as const;
}
