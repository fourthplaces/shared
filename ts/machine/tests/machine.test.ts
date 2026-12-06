import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { createMachine, reducers } from '../src/index.ts';
import type { EngineCreator, Recipe, Stamped } from '../src/index.ts';
import { reduceAll, runMachine } from '../src/testing.ts';

type TestState = {
  count: number;
  log: string[];
  lastAt: string | null;
  lastId: string | null;
};

type TestEvent =
  | { type: 'ui/incremented'; by: number }
  | { type: 'engine/echoed'; fromId: string }
  | { type: 'engine/started' };

const initial: TestState = { count: 0, log: [], lastAt: null, lastId: null };

const countRecipe: Recipe<TestState, TestEvent> = (draft, event) => {
  if (event.type === 'ui/incremented') {
    draft.count += event.by;
    draft.lastAt = event.at;
    draft.lastId = event.id;
  }
};

const logRecipe: Recipe<TestState, TestEvent> = (draft, event) => {
  draft.log.push(`${event.id}:${event.type}`);
};

const rootReducer = reducers<TestState, TestEvent>(countRecipe, logRecipe);

describe('@fourthplaces/machine', () => {
  it('stamps id/at, produces frozen immutable state, and replays deterministically', () => {
    let seq = 0;
    const kept: Stamped<TestEvent>[] = [];
    const machine = createMachine({
      reducer: rootReducer,
      initialState: initial,
      deps: {
        ids: () => `id-${++seq}`,
        clock: () => `2026-12-02T00:00:0${seq}.000Z`,
      },
      listener: (_s, e) => kept.push(e),
    });

    machine.dispatch({ type: 'ui/incremented', by: 2 });
    const s1 = machine.getState();
    machine.dispatch({ type: 'ui/incremented', by: 3 });
    const s2 = machine.getState();

    assert.equal(initial.count, 0);
    assert.equal(s1.count, 2);
    assert.equal(s2.count, 5);
    assert.equal(s2.lastId, 'id-2');
    assert.equal(s2.lastAt, '2026-12-02T00:00:02.000Z');
    assert.equal(Object.isFrozen(s2), true);
    assert.equal(Object.isFrozen(s2.log), true);
    assert.throws(() => {
      (s2 as { count: number }).count = 999;
    }, TypeError);
    assert.throws(() => {
      s2.log.push('illegal');
    }, TypeError);

    const replayed = kept.reduce(rootReducer, initial);
    assert.deepEqual(replayed, s2);
    machine.dispose();
  });

  it('queues re-entrant dispatches in FIFO order so every engine and listener sees one order', () => {
    const trace: string[] = [];
    let seq = 0;

    const echoEngine: EngineCreator<TestState, TestEvent> = ({ dispatch }) => ({
      handleEvent(event) {
        trace.push(`engine:${event.type}`);
        if (event.type === 'ui/incremented') {
          dispatch({ type: 'engine/echoed', fromId: event.id });
        }
      },
    });

    const machine = createMachine({
      reducer: rootReducer,
      engines: [echoEngine],
      initialState: initial,
      deps: { ids: () => `q-${++seq}`, clock: () => '2026-12-02T00:00:00.000Z' },
      listener: (_s, e) => trace.push(`listener:${e.type}`),
    });

    machine.dispatch({ type: 'ui/incremented', by: 1 });

    assert.deepEqual(trace, [
      'engine:ui/incremented',
      'listener:ui/incremented',
      'engine:engine/echoed',
      'listener:engine/echoed',
    ]);
    machine.dispose();
  });

  it('waits until all engines exist before draining startup dispatches and stops on dispose', async () => {
    const seenByB: string[] = [];
    let disposedCount = 0;

    const engineA: EngineCreator<TestState, TestEvent> = ({ dispatch }) => {
      dispatch({ type: 'engine/started' });
      return { dispose: () => { disposedCount++; } };
    };

    const engineB: EngineCreator<TestState, TestEvent> = () => ({
      handleEvent(e) {
        seenByB.push(e.type);
      },
      dispose: () => { disposedCount++; },
    });

    const machine = runMachine({
      reducer: rootReducer,
      engines: [engineA, engineB],
      initialState: initial,
    });

    assert.deepEqual(seenByB, ['engine/started']);
    const next = machine.waitForEvent('ui/incremented');
    machine.dispatch({ type: 'ui/incremented', by: 4 });
    assert.equal((await next).id, 'e2');
    assert.equal(machine.getState().count, 4);

    machine.dispose();
    machine.dispose();
    assert.equal(disposedCount, 2);
    machine.dispatch({ type: 'ui/incremented', by: 10 });
    assert.equal(machine.getState().count, 4);
  });

  it('reduceAll replays a list of unstamped events deterministically', () => {
    const result = reduceAll(
      rootReducer,
      [
        { type: 'ui/incremented', by: 2 },
        { type: 'ui/incremented', by: 5 },
      ],
      initial,
    );
    assert.equal(result.count, 7);
    assert.equal(result.lastId, 'e2');
  });

  it('preserves prototype ids/clock methods on injected class deps', () => {
    class CustomDeps {
      private seq = 0;
      ids() {
        return `proto-${++this.seq}`;
      }
      clock() {
        return `2026-12-05T00:00:0${this.seq}.000Z`;
      }
    }
    const machine = createMachine({
      reducer: rootReducer,
      initialState: initial,
      deps: new CustomDeps(),
    });
    machine.dispatch({ type: 'ui/incremented', by: 1 });
    assert.equal(machine.getState().lastId, 'proto-1');
    assert.equal(machine.getState().lastAt, '2026-12-05T00:00:01.000Z');
    machine.dispose();
  });

  it('waitForEvent rejects when the expected event does not arrive within ms', async () => {
    const machine = runMachine({
      reducer: rootReducer,
      initialState: initial,
    });
    await assert.rejects(
      () => machine.waitForEvent('engine/started', () => true, 20),
      /waited 20 ms for "engine\/started"/,
    );
    machine.dispose();
  });
});
