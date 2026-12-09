# clock

One source of wall-clock and monotonic time for Rust workspaces, with deterministic test clocks gated behind `testkit`.

## The problem

When crates call `chrono::Utc::now()` or `std::time::Instant::now()` directly:

- Lease expiry, circuit breakers, rate limits, and day-cap rollovers become flaky or slow to test because tests have to sleep real seconds.
- Wall-clock timestamps carry sub-microsecond nanoseconds that silently lose precision on round-trip through PostgreSQL `timestamptz` (which stores microseconds), breaking equality assertions.
- Subtracting two wall-clock timestamps breaks across NTP steps or laptop sleep; conversely, wall clocks and Tokio paused timers drift apart when tested separately.

`clock` centralizes every time read in a single concrete `Clock` value injected from `main` or from tests:

- **One place reads the OS clock:** `src/read.rs` is the sole module allowed to touch `Utc::now()` and `Instant::now()`. `Clock` is a concrete struct with no `Default`, forcing explicit dependency injection.
- **No fake time in production builds:** `ClockControl` and `Clock::{manual, flowing, tokio_paused}` compile only when the `testkit` feature is enabled (dev-dependencies only).
- **Microsecond precision at the source:** Wall-clock reads (`Clock::now()`) truncate sub-microsecond nanoseconds cleanly (safe across leap seconds), matching PostgreSQL `timestamptz` microsecond storage.
- **Monotonic `Stopwatch` bound to its `Clock`:** `clock.stopwatch().elapsed()` never moves backward and tracks whichever clock created it (`real`, `manual`, `flowing`, or `tokio_paused`).
- **Saturating test math:** `ClockControl::advance` saturates instead of panicking on extreme durations.
- **Explicit separation of instants vs. civil dates:** Re-exports `Time` (`DateTime<Utc>`), `Date` (`NaiveDate`), and `LocalTime` (`NaiveDateTime`) without guessing time zones.

## How to use it

### Installation & features

```toml
[dependencies]
clock = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

[dev-dependencies]
clock = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["testkit"] }
```

### API overview

| Item | Availability | Purpose |
|---|---|---|
| `Time`, `Date`, `LocalTime` | always | Type aliases for `chrono::DateTime<Utc>`, `NaiveDate`, `NaiveDateTime`. |
| `Clock::real()` | always | Production OS wall clock + monotonic `Instant`. |
| `clock.now() -> Time` | always | Current UTC instant truncated to microseconds. |
| `clock.stopwatch() -> Stopwatch` | always | Starts a monotonic timer bound to this `Clock`. |
| `stopwatch.elapsed() -> Duration` | always | Monotonic elapsed duration since creation. |
| `Clock::manual(start) -> (Clock, ClockControl)` | `testkit` | Frozen clock advanced explicitly via `control.advance(dur)`. |
| `Clock::flowing(start) -> Clock` | `testkit` | Starts at `start` and advances with real monotonic elapsed time. |
| `Clock::tokio_paused(start) -> Clock` | `testkit` | Tracks the capturing Tokio runtime's paused clock across threads. |

## Examples

### 1. Production injection and monotonic timeout checks

Construct `Clock::real()` once at process startup and clone the lightweight handle into every service:

```rust
use std::time::Duration;
use clock::{Clock, Time};

struct LeaseManager {
    clock: Clock,
}

impl LeaseManager {
    fn new(clock: Clock) -> Self {
        Self { clock }
    }

    fn issued_at(&self) -> Time {
        self.clock.now()
    }

    fn wait_budget_exceeded(&self, started: &clock::Stopwatch, limit: Duration) -> bool {
        started.elapsed() >= limit
    }
}

let clock = Clock::real();
let mgr = LeaseManager::new(clock.clone());
let sw = clock.stopwatch();
let _stamp = mgr.issued_at();
assert!(!mgr.wait_budget_exceeded(&sw, Duration::from_secs(30)));
```

### 2. Deterministic lease or window expiry with `Clock::manual`

Both `clock.now()` and `clock.stopwatch().elapsed()` advance in lockstep when you call `control.advance(...)`—with zero sleeping:

```rust
use std::time::Duration;
use clock::{Clock, Time};

let (clock, control) = Clock::manual(Time::UNIX_EPOCH);
let lease_timer = clock.stopwatch();

assert_eq!(clock.now(), Time::UNIX_EPOCH);
assert_eq!(lease_timer.elapsed(), Duration::ZERO);

control.advance(Duration::from_secs(31));

assert_eq!(clock.now().timestamp(), 31);
assert_eq!(lease_timer.elapsed(), Duration::from_secs(31));
```

### 3. Synchronized Tokio timers + `Clock` with `Clock::tokio_paused`

`Clock::tokio_paused` captures `tokio::runtime::Handle::current()` so `tokio::time::sleep` and `clock.now()` / `Stopwatch` move together—even when read from a helper thread:

```rust
use std::time::Duration;
use clock::{Clock, Time};

#[tokio::test(start_paused = true)]
async fn timeout_and_wall_clock_advance_together() {
    let clock = Clock::tokio_paused(Time::UNIX_EPOCH);
    let sw = clock.stopwatch();

    tokio::time::advance(Duration::from_secs(120)).await;

    assert_eq!(clock.now().timestamp(), 120);
    assert_eq!(sw.elapsed(), Duration::from_secs(120));
}
```

### 4. Historical start time that still ticks naturally with `Clock::flowing`

Useful for integration tests that want a deterministic historical date (e.g., testing midnight UTC rollovers) without manually stepping every millisecond:

```rust
use clock::{Clock, Time};

let start = Time::parse_from_rfc3339("2026-10-01T23:59:59Z").unwrap();
let clock = Clock::flowing(start);
let t0 = clock.now();
let sw = clock.stopwatch();
assert!(t0 >= start);
assert!(sw.elapsed() >= std::time::Duration::ZERO);
```

## What it does not do

- **No sleeping or waiting:** `clock` only reads time; Tokio owns sleeping (`tokio::time::sleep`). `ClockControl::advance` does not wake Tokio timers—use `Clock::tokio_paused` + `tokio::time::advance` for that.
- **No backward time travel:** `ClockControl::advance` is strictly forward-only.
- **No suspend-time tracking on `Stopwatch`:** On `Clock::real()`, `Stopwatch` wraps `std::time::Instant`, which pauses while a machine is suspended, whereas `now()` jumps forward on wake.
- **No duration subtraction via `now()`:** `Clock::real().now()` can step backward on NTP adjustments; always measure elapsed intervals with `clock.stopwatch()`.
