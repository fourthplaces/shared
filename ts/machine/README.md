# `@fourthplaces/machine`

Deterministic unidirectional state machine (`stamp → reduce → engines → listeners`) with Immer-powered immutable updates, React 19 external-store hooks, and a replay/async test harness.

## The problem

Complex interactive frontends (spatial canvases, live editors, multi-stream clients) quickly accumulate subtle state bugs when business logic lives in `useEffect` hooks or ad-hoc stores:

- **Non-deterministic reducers:** Reading `Date.now()` or `crypto.randomUUID()` inside reducers makes state transitions impossible to reproduce from an event log.
- **Re-entrant ordering bugs:** When a side-effect listener dispatches a follow-up event synchronously, other listeners observe events out of order (`e2` before `e1`).
- **Startup race conditions:** Engine A emits an initial event before Engine B finishes subscribing.
- **React 19 `useSyncExternalStore` infinite loops:** Returning a fresh `{ a, b }` object from a selector without memoized shallow comparison triggers endless re-renders.

`@fourthplaces/machine` enforces one strict, tiny causal pipeline:

1. **Stamp:** Every `dispatch(event)` stamps `{ ...event, id: deps.ids(), at: deps.clock() }` once before reducing, so reducers are 100% pure and event logs replay identically via `log.reduce(reducer, initialState)`.
2. **Reduce:** `initialState` is deeply frozen via Immer (`freeze(..., true)`), and `reducers(...recipes)` composes Immer draft recipes with structural sharing.
3. **FIFO re-entrant queue:** Dispatches emitted inside `engine.handleEvent`, listeners, or engine constructors enqueue on a FIFO queue so **all** engines finish initializing first and every engine/listener observes one strict total order (`engine(e1) → listener(e1) → engine(e2) → listener(e2)`).
4. **Idempotent `dispose()`:** Marks the machine disposed, drops queued events, calls every engine's `dispose?.()`, clears listeners, and turns subsequent `dispatch()` calls into no-ops.
5. **Prototype-preserving `deps`:** Passing a class instance as `deps` preserves its prototype chain when merging default `ids`/`clock`.
6. **Referentially stable React 19 bindings (`./react`):** `useSelector` caches `(state, select, value)` in a ref with `shallowEqual` (arrays and plain objects via `Object.is`).

## How to use it

### Installation & entrypoints

```json
{
  "dependencies": {
    "@fourthplaces/machine": "^0.1.1"
  }
}
```

Dependencies: `immer ^10.1.1`. Optional peer dependency: `react ^19.0.0` (only required if importing `./react`).

| Entrypoint | Exports |
|---|---|
| `@fourthplaces/machine` | `createMachine`, `reducers`, `defaultDeps`, and types `BaseEvent`, `Stamped`, `Reducer`, `Recipe`, `MachineDeps`, `Deps`, `Dispatch`, `Engine`, `EngineCreator`, `Machine` |
| `@fourthplaces/machine/react` | `MachineProvider`, `useSelector`, `useDispatch`, `shallowEqual` |
| `@fourthplaces/machine/testing` | `fakeDeps`, `reduceAll`, `runMachine` |

## Examples

### 1. Composing Immer recipes into a pure root reducer

```ts
import { createMachine, reducers, type Recipe } from "@fourthplaces/machine";

type State = {
  count: number;
  lastId: string | null;
  lastAt: string | null;
};

type Event =
  | { type: "ui/incremented"; by: number }
  | { type: "ui/reset" }
  | { type: "sync/saved"; total: number };

const countRecipe: Recipe<State, Event> = (draft, ev) => {
  if (ev.type === "ui/incremented") {
    draft.count += ev.by;
    draft.lastId = ev.id;
    draft.lastAt = ev.at;
  } else if (ev.type === "ui/reset") {
    draft.count = 0;
  }
};

const rootReducer = reducers<State, Event>(countRecipe);

const machine = createMachine({
  reducer: rootReducer,
  initialState: { count: 0, lastId: null, lastAt: null },
});

machine.dispatch({ type: "ui/incremented", by: 3 });
console.log(machine.getState().count); // 3
machine.dispose();
```

### 2. Side-effect engines with safe startup events and FIFO re-entrant dispatches

All side effects (network, timers, WebSockets, [`@fourthplaces/live-view`](../live-view/README.md) subscriptions) live in `EngineCreator`s:

```ts
import { createMachine, type EngineCreator } from "@fourthplaces/machine";

type AppDeps = {
  saveTotal: (n: number) => Promise<void>;
};

const syncEngine: EngineCreator<State, Event, AppDeps> = ({ dispatch, getState }, deps) => {
  // Startup dispatches queue safely until ALL engines have been constructed:
  dispatch({ type: "ui/reset" });

  let cancelled = false;
  return {
    handleEvent(event, state, before) {
      if (event.type === "ui/incremented" && state.count !== before.count) {
        void deps.saveTotal(state.count).then(() => {
          if (!cancelled) dispatch({ type: "sync/saved", total: getState().count });
        });
      }
    },
    dispose() {
      cancelled = true;
    },
  };
};

const machine = createMachine({
  reducer: rootReducer,
  initialState: { count: 0, lastId: null, lastAt: null },
  engines: [syncEngine],
  deps: { saveTotal: async () => {} },
});
```

### 3. React 19 bindings with shallow-compared derived selectors (`./react`)

```tsx
import { MachineProvider, useDispatch, useSelector } from "@fourthplaces/machine/react";

function CounterView() {
  const dispatch = useDispatch<Event>();
  // Safe to return an object literal: `useSelector` caches via `shallowEqual` by default.
  const { count, lastId } = useSelector((s: State) => ({
    count: s.count,
    lastId: s.lastId,
  }));

  return (
    <button onClick={() => dispatch({ type: "ui/incremented", by: 1 })}>
      Count: {count} (last event: {lastId ?? "none"})
    </button>
  );
}

export function App({ machine }: { machine: ReturnType<typeof createMachine<State, Event>> }) {
  return (
    <MachineProvider machine={machine}>
      <CounterView />
    </MachineProvider>
  );
}
```

### 4. Pure reducer unit testing with `reduceAll` (`./testing`)

`reduceAll` fills missing `id`/`at` stamps deterministically (`"e1"`, `"e2"`, ...; `2026-11-22T08:00:01.000Z`, ...) while preserving any pre-stamped fields:

```ts
import assert from "node:assert/strict";
import { reduceAll } from "@fourthplaces/machine/testing";

const finalState = reduceAll(
  rootReducer,
  [{ type: "ui/incremented", by: 2 }, { type: "ui/incremented", by: 5 }],
  { count: 0, lastId: null, lastAt: null },
);

assert.equal(finalState.count, 7);
assert.equal(finalState.lastId, "e2");
```

### 5. End-to-end async engine testing with `runMachine` & `waitForEvent` (`./testing`)

```ts
import assert from "node:assert/strict";
import { runMachine } from "@fourthplaces/machine/testing";

const m = runMachine({
  reducer: rootReducer,
  engines: [syncEngine],
  initialState: { count: 0, lastId: null, lastAt: null },
  deps: { saveTotal: async () => {} },
});

const saved = m.waitForEvent("sync/saved", (ev) => ev.total === 4, 2_000);
m.dispatch({ type: "ui/incremented", by: 4 });

const stamped = await saved;
assert.equal(stamped.total, 4);
assert.deepEqual(m.types(), ["ui/reset", "ui/incremented", "sync/saved"]);
m.dispose();
```

## What it does not do

- **No async reducers or middleware stacks:** Reducers are synchronous pure functions over stamped events; all async I/O belongs in engines.
- **No built-in networking, routing, or persistence:** Inject those via `deps` and `engines`.
- **No React < 19 support:** `./react` targets `react ^19.0.0`.
