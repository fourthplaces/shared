import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import type { Dispatch, EngineCreator, Machine, Recipe, Reducer } from '../src/index.ts';
import type {
  InlineMachineOptions,
  createMachineHooks,
  useInlineMachine,
  useRecipe,
} from '../src/react.tsx';

type WidgetState = {
  count: number;
  label: string;
};

type WidgetEvent =
  | { type: 'ui/incremented'; by: number }
  | { type: 'ui/renamed'; label: string };

type WidgetDeps = {
  notify: (msg: string) => void;
};

describe('@fourthplaces/machine/react types', () => {
  it('exposes strongly-typed createMachineHooks, useInlineMachine, and useRecipe signatures', () => {
    // Compile-time contract checks verified by `npm run check` (`tsc --noEmit`).
    const checkCreateHooks = (fn: typeof createMachineHooks) => {
      const hooks = fn<WidgetState, WidgetEvent>();
      const count: number = hooks.useSelector((s) => s.count);
      const dispatch: Dispatch<WidgetEvent> = hooks.useDispatch();
      dispatch({ type: 'ui/incremented', by: count });
    };

    const checkUseRecipe = (fn: typeof useRecipe) => {
      const recipe: Recipe<WidgetState, WidgetEvent> = (draft, event) => {
        if (event.type === 'ui/incremented') draft.count += event.by;
      };
      const [state, dispatch]: readonly [WidgetState, Dispatch<WidgetEvent>] = fn(
        recipe,
        () => ({ count: 0, label: 'init' }),
      );
      dispatch({ type: 'ui/renamed', label: state.label });
    };

    const checkUseInlineMachine = (fn: typeof useInlineMachine) => {
      const recipe: Recipe<WidgetState, WidgetEvent> = (draft, event) => {
        if (event.type === 'ui/renamed') draft.label = event.label;
      };
      const reducer: Reducer<WidgetState, WidgetEvent> = (s) => s;
      const engine: EngineCreator<WidgetState, WidgetEvent, WidgetDeps> = () => ({});

      const withRecipe: InlineMachineOptions<WidgetState, WidgetEvent, WidgetDeps> = {
        recipe,
        engines: [engine],
        initialState: { count: 0, label: 'a' },
        deps: { notify: () => {} },
      };
      const withReducer: InlineMachineOptions<WidgetState, WidgetEvent> = {
        reducer,
        initialState: () => ({ count: 1, label: 'b' }),
      };

      const [s1, d1, m1]: readonly [
        WidgetState,
        Dispatch<WidgetEvent>,
        Machine<WidgetState, WidgetEvent>,
      ] = fn(withRecipe);
      const [s2, d2, m2]: readonly [
        WidgetState,
        Dispatch<WidgetEvent>,
        Machine<WidgetState, WidgetEvent>,
      ] = fn(withReducer);
      d1({ type: 'ui/renamed', label: s1.label });
      d2({ type: 'ui/renamed', label: s2.label });
      assert.ok(m1.getState() && m2.getState());
    };

    assert.equal(typeof checkCreateHooks, 'function');
    assert.equal(typeof checkUseRecipe, 'function');
    assert.equal(typeof checkUseInlineMachine, 'function');
  });
});
