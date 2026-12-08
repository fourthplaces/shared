import type { Codec } from "./codecs.ts"
export { orderedList, textSplice, treePatch } from "./codecs.ts"
export type { Codec, Splice, TextSplice, TreeNode, TreeOp } from "./codecs.ts"

export type Cursor = string
export type Snapshot<S> = { cursor: Cursor; value: S; truncated?: boolean }
export type Frame<S, P = never> =
  | { type: "replace"; cursor: Cursor; value: S; truncated?: boolean }
  | { type: "patch"; base: Cursor; cursor: Cursor; patch: P; truncated?: boolean }
  | { type: "unchanged"; cursor: Cursor }
  | { type: "revoke" }

export interface LiveView<Q, S, P = never> {
  read(query: Q, options?: { signal?: AbortSignal }): Promise<Snapshot<S>>
  watch(query: Q, options?: { since?: Cursor; signal?: AbortSignal }): AsyncIterable<Frame<S, P>>
  apply?(value: S, patch: P): S | undefined
}
export type ErrorCode = "transport" | "unauthenticated" | "not_found" | "refused"
export class LiveViewError extends Error {
  readonly code: ErrorCode
  constructor(code: ErrorCode) { super(code); this.code = code }
  get retryable() { return this.code === "transport" }
}
export type Applied<S> = { kind: "ready"; snapshot: Snapshot<S> } | { kind: "revoked" | "reset" }
function snapshotOf<S>(cursor: Cursor, value: S, truncated?: boolean): Snapshot<S> {
  return truncated ? { cursor, value, truncated: true } : { cursor, value }
}
export function reduceFrame<S,P>(current: Snapshot<S> | undefined, frame: Frame<S,P>, apply?: Codec<S,P>["apply"]): Applied<S> {
  switch (frame.type) {
    case "replace": return { kind: "ready", snapshot: snapshotOf(frame.cursor, frame.value, frame.truncated) }
    case "revoke": return { kind: "revoked" }
    case "unchanged": return current ? { kind: "ready", snapshot: snapshotOf(frame.cursor, current.value, current.truncated) } : { kind: "reset" }
    case "patch": {
      if (current?.cursor === frame.cursor) return { kind: "ready", snapshot: current }
      if (!current || current.cursor !== frame.base) return { kind: "reset" }
      const value = apply?.(current.value, frame.patch)
      return value === undefined ? { kind: "reset" } : { kind: "ready", snapshot: snapshotOf(frame.cursor, value, frame.truncated) }
    }
  }
}
export type Timeline<S,P> = {base:S; patches: readonly (P | null)[]}
export function diffTimeline<S,P>(revisions: readonly S[], codec: Codec<S,P>): Timeline<S,P> | undefined {
  if (!revisions.length) return undefined
  return { base: revisions[0], patches: revisions.slice(1).map((next, i) => codec.diff(revisions[i], next) ?? null) }
}
export function atStep<S,P>(bundle: Timeline<S,P>, step: number, codec: Codec<S,P>): S | undefined {
  if (!Number.isSafeInteger(step) || step < 0 || step > bundle.patches.length) return undefined
  let value = bundle.base
  for (const patch of bundle.patches.slice(0, step)) {
    if (patch === null) continue
    const next = codec.apply(value, patch)
    if (next === undefined) return undefined
    value = next
  }
  return value
}
