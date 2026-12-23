# Living Use Cases — Shared (`fourthplaces/shared`)

> Code-free demand ledger (`[PROPOSED — confirm]` from initial Fractal Setup).

## Use-Case Matrix

| ID | Lifecycle | Neutral Scenario (Situation → Need → Unacceptable Outcome) | Fit Today | Evidence / Contract |
|---|---|---|---|---|
| `UC-01` | `LIVE` | Two or more host repos depend on a core primitive (budget, durable journal, attest, places, live-view, surface-stream) → clean domain-free API compiles and upgrades cleanly → product leaks or constant breaking churn | `NATURAL` | `README.md` Admission Rules, `Cargo.toml` |
| `UC-02` | `LIVE` | A host upgrades an existing database using a shared crate's SQL migrations → append-only migration backfills cleanly without losing data → mutating old migrations or breaking existing rows | `NATURAL` | `461892d` (`places` 0010 upgrade) |
| `UC-03` | `LIVE` | Cross-language clients (Rust, Swift, TypeScript) talk over SurfacePort / SurfaceStream / LiveView → identical wire framing and semantics → silent codec drift across languages | `NATURAL` | `docs/SURFACE_STREAM_PROTOCOL.md` |
| `UC-04` | `REFUSED` | Adding single-repo business rules or product-specific DB columns into `shared` → violating zero-leak admission rules | `N/A` | `README.md` Admission Rule #2 |
