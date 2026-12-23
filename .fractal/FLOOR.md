# Living Floor & Rulings — Shared (`fourthplaces/shared`)

> Single authoritative home for settled cross-organ truth. **Status is a command, not a sentence.**

## Current Baseline
- **Milestone:** `M0 — Fractal Setup Baseline` · **Commit:** `461892d` (`2026-12-15`) · **Conservative Grade:** `UNVERIFIED`
- **Verify command:** `cargo test --workspace && npm run check && npm test`
- **Reconstruction status:** `UNVERIFIED`

## 1. Settled Rulings & Chesterton's Fences
| Date / SHA | Ruling or Fence | Why (What Breaks If Undone) | State |
|---|---|---|---|
| `2026-12-22 @ 461892d` | 4 Admission Rules: >= 2 consumers, zero product rules/columns, stable public API, strictly append-only SQL migrations (`README.md`) | Protects every downstream Fourth Places repo from breakage and domain leakage. | `PROPOSED` |
| `2026-12-22 @ 461892d` | Cross-language wire codecs (`live-view`, `surface-port`, `surface-stream`) must keep Rust/Swift/TS parity | Prevents silent protocol splits between native Mac, Rust host, and web clients. | `PROPOSED` |

## 2. Retired Terms
- *(None logged yet)*

## 3. Known Cracks & Open P0/P1 Ledger
- *(Run a `fractal` review to populate verified cracks.)*
