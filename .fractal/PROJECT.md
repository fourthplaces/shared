# Project Charter — Shared (`fourthplaces/shared`)

> Canonical Height-1 entry point for `fourthplaces/shared`. Links `README.md` and per-crate READMEs rather than duplicating them. Rules inferred during Setup are stamped `[PROPOSED — confirm]`.

## 1. Problem, Edge & Bounds (IS / IS NOT)
- **What this project IS:** `[PROPOSED — confirm]` Domain-free, multi-language shared libraries (`rust/`, `swift/`, `ts/`) consumed by >= 2 Fourth Places repositories (`ai-client`, `attest`, `budget`, `clock`, `collab-guard`, `durable`, `keyframe`, `live-view`, `places`, `surface-stream`, `trace-export`, `machine`, `surface-port`).
- **The Edge (where we win):** `[PROPOSED — confirm]` Strictly product-agnostic, misuse-resistant primitives (compile-fail/outsider tests, deterministic clocks, hold/settle money ledgers, wire-paired Rust/Swift/TS codecs) with append-only SQL migrations.
- **What this project IS NOT:** `[PROPOSED — confirm]`
  - **Zero product rules and zero product-specific database columns** (`README.md` Admission Rule #2).
  - Never a dumping ground for single-consumer code (`README.md` Admission Rule #1: >= 2 consumers).
  - Never mutates committed SQL migrations in place (`README.md` Admission Rule #4: strictly append-only).
- **Lifecycle stance:** `shipped` *(multi-repo consumers pin commits; SQL migrations append-only)* `[PROPOSED — confirm]`

## 2. Organ Map
See `README.md` and `Cargo.toml` for the authoritative crate/package inventory across `rust/` (11 crates + derives), `swift/` (`SurfacePort.swift`, `SurfaceStreamCore.swift`), and `ts/` (`live-view`, `machine`, `surface-port`, `surface-stream`).

## 3. Project-Specific Lints & Mechanical Commands (`$0` First)
1. **Admission rules (4 laws):** >= 2 consumers, zero product rules/columns, stable public API, strictly append-only SQL migrations (`README.md`). `[PROPOSED — confirm]`
2. **Cross-language wire parity:** `rust/surface-stream` ↔ `swift/SurfaceStreamCore.swift` ↔ `ts/surface-stream`, `rust/collab-guard` ↔ `swift/SurfacePort.swift` ↔ `ts/surface-port`, and `rust/live-view` ↔ `ts/live-view` must stay wire-identical. `[PROPOSED — confirm]`
```sh
cargo test --workspace
npm run check && npm test
```

## 4. Authoritative Pointers
- **Living Use Cases:** `.fractal/USE-CASES.md`
- **Living Floor & Rulings:** `.fractal/FLOOR.md`
- **Protocol Docs:** `docs/SURFACE_STREAM_PROTOCOL.md`, `README.md`
