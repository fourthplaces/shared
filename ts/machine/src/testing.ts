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
  const rawDeps = options.deps;
  const hasIds = typeof rawDeps?.ids === 'function';
  const hasClock = typeof rawDeps?.clock === 'function';
  const fallback = hasIds && hasClock ? null : fakeDeps();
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
  const machine = createMachine({
    ...options,
    deps,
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
    ms = 2000,
  ) =>
    new Promise<Stamped<Extract<E, { type: T }>>>((resolve, reject) => {
      const entry = {
        test: (e: Stamped<E>) => e.type === type && test(e as never),
        done: (e: Stamped<E>) => {
          clearTimeout(timer);
          resolve(e as never);
        },
      };
      const timer = setTimeout(() => {
        const idx = waiters.indexOf(entry);
        if (idx >= 0) waiters.splice(idx, 1);
        reject(new Error(`waited ${ms} ms for "${type}" and it did not come. Seen: ${log.map((e) => e.type).join(', ')}`));
      }, ms);
      waiters.push(entry);
    });

  return { ...machine, log, waitForEvent, types: () => log.map((e) => e.type) };
}
