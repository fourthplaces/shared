# durable-derive

Procedural macro crate providing `#[durable::handler]` for [`durable`](../README.md).

## The problem

Registering durable event handlers manually requires matching the handler's wire name, retry limit, input type (`Arc<E>` vs. `Settled<E>`), and boxed future signature—any mismatch leads to subtle registration or type-erasure bugs.

`#[durable::handler]` validates the function signature at compile time and generates a zero-overhead `const` registration item (`durable::__durable::Handler<Input, Ctx>`) that plugs directly into `Builder::handle(...)`.

## How to use it

You do not need to depend on `durable-derive` directly—`durable` re-exports `#[durable::handler]` at its crate root:

```rust
use std::sync::Arc;
use durable::{Ctx, Event, Failure, Settled};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
struct BuildRequested {
    sha: String,
}
impl Event for BuildRequested {
    const NAME: &'static str = "ci.build_requested.v1";
}

// Ordinary handler with custom name and up to 3 total attempts:
#[durable::handler(name = "ci::run_build", max_attempts = 3)]
async fn run_build(event: Arc<BuildRequested>, mut ctx: Ctx<()>) -> Result<(), Failure> {
    ctx.run(|| async move { Ok(event.sha.len()) }).await?;
    Ok(())
}

// Completion handler (runs after all ordinary handlers and emitted descendants settle):
#[durable::handler]
async fn after_build(settled: Settled<BuildRequested>, _ctx: Ctx<()>) -> Result<(), Failure> {
    let _ = settled.outcome;
    Ok(())
}
```

### Supported attributes & compile-time rules

- `name = "..."` *(optional)*: non-empty stable handler name; defaults to `concat!(module_path!(), "::", stringify!(fn_name))`.
- `max_attempts = N` *(optional)*: positive `u32` (default `1`, inclusive of the initial attempt).
- Function must be a non-generic, safe, non-extern, non-variadic `async fn` with no `self`, taking exactly two parameters—`(Arc<E>, Ctx<D>)` or `(Settled<E>, Ctx<D>)`—and returning `Result<(), Failure>`.

See [`durable/README.md`](../README.md) for full workflow, backend, and fencing examples.
