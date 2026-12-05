// Test helpers for @fourthplaces/machine:
// reduceAll for pure reducers; runMachine for engines and whole flows with a replayable log.

import { createMachine } from './machine.ts';
import type { BaseEvent, EngineCreator, MachineDeps, Reducer, Stamped } from './machine.ts';

/** Deterministic clock and id generator for tests. */
export const fakeDeps = (): MachineDeps => {
  let n = 0;
  return {
    ids: () => `e${++n}`,
    clock: () => new Date(Date.UTC(2026, 10, 22, 8, 0, n)).toISOString(),
  };
};

export function reduceAll<S, E extends BaseEvent>(reducer: Reducer<S, E>, events: E[], state: S): S {
  const d = fakeDeps();
  return events.reduce((s, e) => {
    const had = e as { id?: string; at?: string };
    return reducer(s, { ...e, id: had.id ?? d.ids(), at: had.at ?? d.clock() } as Stamped<E>);
  }, state);
}

export function runMachine<S, E extends BaseEvent, D extends object = object>(options: {
  reducer: Reducer<S, E>;
  engines?: EngineCreator<S, E, D>[];
  initialState: S;
  deps?: D & Partial<MachineDeps>;
}) {
  const log: Stamped<E>[] = [];
  const waiters: { test: (e: Stamped<E>) => boolean; done: (e: Stamped<E>) => void }[] = [];
  const machine = createMachine({
    ...options,
    deps: { ...fakeDeps(), ...options.deps } as D & MachineDeps,
    listener: (_, event) => {
      log.push(event);
      for (const w of waiters.filter((w) => w.test(event))) {
        waiters.splice(waiters.indexOf(w), 1);
        w.done(event);
      }
    },
  });

  const waitForEvent = <T extends E['type']>(
    type: T,
    test: (e: Stamped<Extract<E, { type: T }>>) => boolean = () => true,
  ) =>
    new Promise<Stamped<Extract<E, { type: T }>>>((resolve) => {
      waiters.push({
        test: (e) => e.type === type && test(e as never),
        done: (e) => resolve(e as never),
      });
    });

  return { ...machine, log, waitForEvent, types: () => log.map((e) => e.type) };
}
