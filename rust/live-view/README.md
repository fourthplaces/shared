# live-view

Pull-driven live snapshot + incremental patch stream protocol for Rust, with cryptographic state-bound cursors, structural codecs, two-hop projections, and an optional `axum` HTTP/SSE adapter.

Pairs wire-for-wire with [`@fourthplaces/live-view`](../../ts/live-view/README.md) (TypeScript).

## The problem

Building real-time views over backend state usually degrades into ad-hoc WebSocket push protocols that drop messages, leak unauthorized snapshots across users, resend entire payloads on every tiny change, or break when a client reconnects:

- **Cursor spoofing & cross-user leaks:** Unscoped sequence numbers let a client resume against another reader's or query's cached view.
- **Thundering-herd reads:** Burst writes trigger dozens of overlapping database reads that resolve out of order.
- **Silent revocation:** When a user loses access mid-stream, closing the socket silently leaves stale confidential data painted on their screen.
- **Broken SSE error semantics:** Returning `200 OK text/event-stream` before checking auth/existence turns `401`/`404` into an endless client retry loop.

`live-view` enforces clean protocol invariants at the host layer:

- **Cryptographically bound canonical cursors (`Host` + `HmacSigner`):** Every cursor is signed over `blake3(canonical_json(("live-view/v1", binding, blake3(query), blake3(value))))` with sorted JSON keys. Cursors are scoped to `(reader, authority_scope, representation, query, value)`—reusing another reader's or query's cursor safely falls back to `Frame::Replace`.
- **4-variant tagged JSON `Frame<S, P>`:** `replace`, `patch` (fenced by `base` cursor), `unchanged`, and `revoke`.
- **Single-candidate read coalescing:** `Defined::watch` races incoming `Wakeup`s against an in-flight `read(q)` using biased `tokio::select!`. If 50 wakes arrive mid-read, the stale read is discarded and exactly one trailing re-read runs.
- **Explicit revocation:** `ReadError::Revoked` (or `NotFound` after a baseline was delivered or when resuming with `since`) emits `Frame::Revoke` and closes cleanly so clients purge cached UI state.
- **Three built-in structural codecs:** `ordered_list` (`Vec<Splice<T>>`), `text_splice` (`TextSplice` using UTF-16 code units on Unicode scalar boundaries for JS/Rust parity), and `tree_patch` (`Vec<TreeOp<T>>` with cycle/duplicate rejection).
- **Zero-payload-cache two-hop `project()` & `proxy()`:** Derives a smaller downstream view/codec over an upstream `LiveView` while keeping only a bounded FIFO table (`4,096` entries) of opaque `(downstream_cursor -> upstream_cursor)` pairs for `Unchanged` resume and revocation propagation.
- **Standards-compliant `axum` adapter (`axum` feature):** Negotiates `Accept` (`application/json` vs. `text/event-stream`, respecting `q=0`), sets `Cache-Control: no-store` on every response, and awaits + serializes the **first frame** before committing `200 OK text/event-stream` so initial `401`/`403`/`404`/`502` return real HTTP status codes.

## How to use it

### Installation & features

```toml
[dependencies]
# Core protocol, Host, codecs, project/proxy:
live-view = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

# With Axum 0.8 HTTP/SSE delivery adapter:
live-view = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["axum"] }
```

### API overview

- **Protocol types:** `Cursor`, `Snapshot<S>`, `Frame<S, P = Never>`, `Never`, `LiveViewError` (`Transport`, `Unauthenticated`, `NotFound`, `Refused`), `Applied<S>`, `reduce_frame`, `Timeline<S, P>`, `diff_timeline`, `at_step`.
- **Host & composition:** `Host`, `HmacSigner`, `Signer`, `Binding`, `LiveView<Q, S, P>`, `Defined<Q, S, P>`, `ReadError`, `Wakeup::{Changed, CatchUp}`, `Wakeups`, `Frames<S, P>`, `proxy`, `project`.
- **Codecs:** `Codec<S, P>`, `ordered_list` (`OrderedList`, `Splice<T>`), `text_splice` (`TextCodec`, `TextSplice`), `tree_patch` (`TreeCodec`, `Node<T>`, `Tree<T>`, `TreeOp<T>`).
- **Axum (`feature = "axum"`):** `live_view::axum::{deliver, sse_response, wants_stream, error_status}`.

## Examples

### 1. Axum HTTP/SSE endpoint with `ordered_list` incremental patches

One route serves both one-shot JSON snapshots (`Accept: application/json`) and cursor-resumable SSE patch streams (`Accept: text/event-stream` + `?since=<cursor>`):

```rust,no_run
use std::sync::Arc;
use axum::{extract::{Query, State}, http::HeaderMap, response::Response};
use futures_util::StreamExt;
use live_view::{ordered_list, Binding, Cursor, HmacSigner, Host, ReadError, Wakeup};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Row {
    id: String,
    label: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct ListQuery {
    room: String,
    #[serde(skip_serializing)]
    since: Option<String>,
}

#[derive(Clone)]
struct AppState {
    host: Host,
    tx: broadcast::Sender<String>,
}

async fn items_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    let since = query.since.clone().map(Cursor);
    let binding = Binding {
        reader: "user:42".into(),
        authority_scope: format!("room:{}", query.room),
        representation: "items/v1".into(),
    };

    let tx = state.tx.clone();
    let view = state.host.define(
        binding,
        move |_q: ListQuery| {
            Box::pin(async move {
                // Read authoritative state for this reader (return Err(ReadError::Revoked) if access lost):
                Ok::<Vec<Row>, ReadError>(vec![Row { id: "1".into(), label: "Alpha".into() }])
            })
        },
        move |q: &ListQuery| {
            let room = q.room.clone();
            let mut rx = tx.subscribe();
            Box::pin(async_stream::stream! {
                loop {
                    match rx.recv().await {
                        Ok(changed_room) if changed_room == room => yield Wakeup::Changed,
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => yield Wakeup::CatchUp,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        },
        Some(Arc::new(ordered_list(|r: &Row| r.id.clone()))),
    );

    live_view::axum::deliver(view, query, since, &headers).await
}
```

### 2. Snapshot-only view (`None` codec)

When payloads are small or lack a natural incremental patch shape, pass `None` as the codec (`Defined<Q, S, Never>`). Resuming with a matching `since` cursor still emits `Frame::Unchanged`, and changes emit `Frame::Replace`:

```rust
use live_view::{Binding, HmacSigner, Host, Never, ReadError, Wakeup};
use serde::Serialize;

#[derive(Clone, Serialize)]
struct BoardQuery { id: String }

#[derive(Clone, Serialize)]
struct BoardState { title: String }

let host = Host::new(HmacSigner::new(&[7u8; 32]));
let _view = host.define::<BoardQuery, BoardState, Never>(
    Binding {
        reader: "local".into(),
        authority_scope: "board:1".into(),
        representation: "board/v1".into(),
    },
    |_q| Box::pin(async { Ok::<_, ReadError>(BoardState { title: "Main".into() }) }),
    |_q| Box::pin(futures_util::stream::pending::<Wakeup>()),
    None,
);
```

### 3. Two-hop projection (`project`) with a different representation and codec

Derive a compact view (e.g., a text label using `text_splice`) on top of an existing `Arc<dyn LiveView<...>>` without caching upstream snapshots:

```rust,no_run
use std::sync::Arc;
use live_view::{project, text_splice, Binding, Host, LiveView, Splice};
use serde::Serialize;

#[derive(Clone, Serialize)]
struct AisleQuery { aisle: u32 }

#[derive(Clone, Serialize, PartialEq)]
struct Stock { sku: String, quantity: u32 }

fn derive_label_view(
    host: Host,
    inventory: Arc<dyn LiveView<AisleQuery, Vec<Stock>, Vec<Splice<Stock>>>>,
) -> impl LiveView<AisleQuery, String, live_view::TextSplice> {
    let binding = Binding {
        reader: "pat".into(),
        authority_scope: "aisle-label".into(),
        representation: "label/v1".into(),
    };
    project(
        host,
        binding,
        inventory,
        |rows| rows.first().map(|s| format!("{}: {}", s.sku, s.quantity)).unwrap_or_default(),
        Some(Arc::new(text_splice())),
    )
}
```

### 4. Offline revision timelines & step scrubbing (`diff_timeline` / `at_step`)

```rust
use live_view::{at_step, diff_timeline, ordered_list};

let codec = ordered_list(|n: &u32| *n);
let revisions = vec![vec![1, 2], vec![3, 1, 2], vec![2, 3], vec![]];

let timeline = diff_timeline(&revisions, &codec).unwrap();
assert_eq!(at_step(&timeline, 0, &codec), Some(vec![1, 2]));
assert_eq!(at_step(&timeline, 2, &codec), Some(vec![2, 3]));
assert_eq!(at_step(&timeline, 3, &codec), Some(vec![]));
```

### 5. Custom coalescing codec that suppresses insignificant updates

Returning `None` from `Codec::diff` suppresses emitting a frame while preserving the last *delivered* cursor as `base` for the next real patch:

```rust
use live_view::Codec;

struct RoundedTens;
impl Codec<u32, u32> for RoundedTens {
    fn diff(&self, before: &u32, after: &u32) -> Option<u32> {
        if before / 10 == after / 10 { None } else { Some(*after) }
    }
    fn apply(&self, _value: &u32, patch: &u32) -> Option<u32> {
        Some(*patch)
    }
}
```

## What it does not do

- **No mutations or write RPCs:** Strictly read + watch views.
- **No snapshot byte caching or persistence:** `Host` only stores up to `4,096` cursor-pair strings for `project()`.
- **No auth middleware:** Callers authenticate requests and pass the resulting `Binding` (`reader`, `authority_scope`, `representation`).

## Companion packages

- [`@fourthplaces/live-view`](../../ts/live-view/README.md) — matching TypeScript protocol, codecs, and `./http` HTTP/SSE client (`httpLiveView`, `watchLiveView`).
- [`collab-guard`](../collab-guard/README.md) — pair `Principal::cursor_reader()` with `Binding.reader` so revoked grants cannot reuse cursors.
