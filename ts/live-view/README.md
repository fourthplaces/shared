# `@fourthplaces/live-view`

Zero-dependency TypeScript client, structural diff/apply codecs, timeline utilities, and standards-compliant HTTP/SSE subscriber for the live snapshot + patch stream protocol.

Pairs wire-for-wire with [`rust/live-view`](../../rust/live-view/README.md).

## The problem

Keeping browser or Node UI state synchronized with a live backend typically leads to fragile custom `EventSource` wrappers:

- **Silent corruption on missed patches:** Applying a patch to the wrong baseline mutates UI state into nonsense instead of resetting cleanly.
- **No `EventSource` headers/status inspection:** Native browser `EventSource` cannot send custom `Authorization` headers or distinguish `401` (re-auth), `404` (deleted), `403` (revoked), and `502` (retryable transport error).
- **Tight reconnect spin loops & zombie state:** Reconnecting blindly without jitter hammers servers; ignoring revocation leaves unauthorized data visible on screen.
- **JS/Rust text offset mismatches:** Naive string slicing breaks on surrogate pairs (emoji / non-BMP Unicode) when interoperating with Rust codecs.

`@fourthplaces/live-view` solves these cleanly across two entrypoints:

- **Core protocol & codecs (`.`):**
  - Cursor-fenced `reduceFrame` (`replace`, `patch`, `unchanged`, `revoke` → `ready` | `reset` | `revoked`) with idempotent duplicate-cursor handling and normalized `truncated?: boolean` support.
  - Atomic, immutable structural codecs (`orderedList`, `textSplice`, `treePatch`) that never mutate inputs and return `undefined` (triggering a clean `reset`) on any invalid index, duplicate ID, cycle, or mid-surrogate UTF-16 offset.
  - `diffTimeline` and `atStep` for compact revision histories and scrubbing.
- **HTTP/SSE transport (`./http`):**
  - `httpLiveView` negotiates `Accept: application/json` (`read`) and `Accept: text/event-stream` + `?since=<cursor>` (`watch`) with `cache: "no-store"`, preserving existing query params and URL `#fragments`.
  - Fail-closed HTTP error classification (`401 → unauthenticated`, `404 → not_found`, `408|429|>=500` or unexpected `content-type` → retryable `transport`, other non-2xx → `refused`).
  - `watchLiveView` automatically resumes with `?since=<cursor>`, resets immediately when dropping a stale baseline, applies jittered exponential backoff on `transport` errors, stops on non-retryable errors, and fires `onRevoked` if access is lost after a snapshot was already delivered.
  - `serverEvents` provides a standalone WHATWG-compliant SSE parser (`\r\n`/`\r`/`\n`, multi-line `data:`, EOF truncation safety).

## How to use it

### Installation & entrypoints

```json
{
  "dependencies": {
    "@fourthplaces/live-view": "^0.3.1"
  }
}
```

| Entrypoint | Exports |
|---|---|
| `@fourthplaces/live-view` | `Cursor`, `Snapshot`, `Frame`, `LiveView`, `LiveViewError`, `ErrorCode`, `Applied`, `Timeline`, `Codec`, `Splice`, `TextSplice`, `TreeNode`, `TreeOp`, `reduceFrame`, `diffTimeline`, `atStep`, `orderedList`, `textSplice`, `treePatch` |
| `@fourthplaces/live-view/http` | `httpLiveView`, `watchLiveView`, `serverEvents`, `QueryParam`, `ServerEvent`, `ServerEventsOptions`, `HttpLiveViewOptions`, `WatchLiveViewOptions` |

Zero runtime dependencies; works in modern browsers and Node 22+.

## Examples

### 1. Subscribing to a Rust `live-view` HTTP/SSE endpoint with `orderedList` patching

```ts
import { orderedList, type Splice } from "@fourthplaces/live-view";
import { httpLiveView, watchLiveView } from "@fourthplaces/live-view/http";

type TaskRow = { id: string; title: string; done: boolean };
type TaskQuery = { room: string; includeArchived?: boolean };

const tasksView = httpLiveView<TaskQuery, TaskRow[], Splice<TaskRow>[]>(
  "http://127.0.0.1:4789/live/tasks",
  {
    codec: orderedList((row) => row.id),
    headers: { Authorization: `Bearer ${token}` },
  },
);

// One-shot JSON read:
const initial = await tasksView.read({ room: "alpha" });
console.log("Initial snapshot:", initial.cursor, initial.value.length);

// Resilient live SSE subscription with automatic ?since resume & backoff:
const stop = watchLiveView(
  tasksView,
  { room: "alpha" },
  {
    onSnapshot: (snap) => {
      renderTasks(snap.value, { truncated: Boolean(snap.truncated) });
    },
    onRevoked: () => {
      clearCachedTasks();
      showAccessRevokedBanner();
    },
    onError: (err) => {
      console.warn("Live view error:", err);
    },
    retryDelayMs: 500,
    maxRetryDelayMs: 10_000,
  },
);

// Call stop() on unmount / logout:
// stop();
```

### 2. Snapshot-only views (no codec)

When the server emits `replace` / `unchanged` / `revoke` frames without incremental patches, omit `codec`:

```ts
import { httpLiveView, watchLiveView } from "@fourthplaces/live-view/http";

type BoardSnapshot = { title: string; activeCount: number };
const boardView = httpLiveView<{ boardId: string }, BoardSnapshot>("/live/board");

const stop = watchLiveView(boardView, { boardId: "main" }, {
  onSnapshot: (snap) => updateHeader(snap.value),
  onRevoked: () => redirectToLogin(),
});
```

### 3. Manual frame folding with `reduceFrame` and `textSplice`

Useful inside state machines (like [`@fourthplaces/machine`](../machine/README.md)) or custom WebSocket transports:

```ts
import { reduceFrame, textSplice, type Frame, type Snapshot, type TextSplice } from "@fourthplaces/live-view";

let current: Snapshot<string> | undefined;

function onIncomingFrame(frame: Frame<string, TextSplice>) {
  const result = reduceFrame(current, frame, textSplice.apply);
  switch (result.kind) {
    case "ready":
      current = result.snapshot;
      break;
    case "reset":
      current = undefined; // re-fetch full snapshot without ?since
      break;
    case "revoked":
      current = undefined; // purge state and stop watching
      break;
  }
}
```

### 4. Recording and scrubbing revision timelines (`diffTimeline` / `atStep`)

```ts
import { atStep, diffTimeline, orderedList } from "@fourthplaces/live-view";

const codec = orderedList<number>((n) => n);
const history = [[1, 2], [3, 1, 2], [2, 3], [2, 3], []];

const timeline = diffTimeline(history, codec)!;
const rev2 = atStep(timeline, 2, codec); // [2, 3]
const rev4 = atStep(timeline, 4, codec); // []
```

### 5. Selective tree patching and low-level SSE consumption (`treePatch`, `serverEvents`)

```ts
import { treePatch, type TreeNode } from "@fourthplaces/live-view";
import { serverEvents } from "@fourthplaces/live-view/http";

const codec = treePatch<string>();
const patch = codec.diff(beforeTree, afterTree);
if (patch) {
  // Apply only value updates without structural moves:
  const updatesOnly = codec.apply(beforeTree, patch.filter((op) => op.type === "update"));
  // Any invalid move (e.g., moving a parent into its own descendant) returns undefined atomically.
}

// Low-level WHATWG SSE reader with AbortSignal support:
const ac = new AbortController();
for await (const ev of serverEvents("/api/events", { signal: ac.signal, credentials: "include" })) {
  console.log(ev.name, ev.data);
}
```

## What it does not do

- **No UI framework coupling:** Framework-agnostic; wire `watchLiveView` into React, Solid, Svelte, or `@fourthplaces/machine` engines as needed.
- **No server/host implementation in TypeScript:** Cursor signing, read coalescing, and Axum SSE delivery live in [`rust/live-view`](../../rust/live-view/README.md).
- **No write/mutation RPCs:** Strictly read + watch views.
- **Note on `truncated`:** `@fourthplaces/live-view` supports an optional `truncated?: boolean` flag on `Snapshot` and `replace`/`patch` frames; when omitted or `false`, the property is not attached.
