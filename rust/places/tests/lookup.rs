#![allow(clippy::expect_used)]
//! Regression: malformed-body cache poisoning, concurrent dedup, 503, zero-cap cache hit.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use budget::fakes::FakeLedger;
use budget::Usd;
use places::{Config, Places};
use uuid::Uuid;

const EMPTY_FC: &str = r#"{"type":"FeatureCollection","features":[]}"#;
const MALFORMED: &str = "not json";

// Two synthetic Corcoran, CA features returned by the mock geocoder. The test asserts that both
// concurrent callers and the cache-hit third handle all receive exactly these IDs in this order.
const FEATURE_ID_CITY: &str = "place.corcoran-kings-county-california";
const FEATURE_ID_STREET: &str = "address.corcoran-railroad-ave";

const CORCORAN_FC: &str = concat!(
    r#"{"type":"FeatureCollection","features":["#,
    r#"{"geometry":{"type":"Point","coordinates":[-119.5593,36.0977]},"#,
    r#""properties":{"mapbox_id":"place.corcoran-kings-county-california","#,
    r#""feature_type":"place","full_address":"Corcoran, CA 93212, United States","name":"Corcoran"}},"#,
    r#"{"geometry":{"type":"Point","coordinates":[-119.5620,36.0960]},"#,
    r#""properties":{"mapbox_id":"address.corcoran-railroad-ave","#,
    r#""feature_type":"address","full_address":"980 Railroad Ave, Corcoran, CA 93212","name":"Railroad Ave"}}"#,
    r#"]}"#,
);

async fn pg() -> sqlx::PgPool {
    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let p = sqlx::PgPool::connect(&url).await.expect("connect");
    Places::migrate(&p).await.expect("migrate");
    p
}

#[derive(Clone)]
struct Seq {
    hits: Arc<AtomicUsize>,
    items: Arc<Vec<(u16, &'static str)>>,
}

async fn seq_handler(State(s): State<Seq>) -> impl axum::response::IntoResponse {
    let n = s.hits.fetch_add(1, Ordering::SeqCst);
    let &(code, body) = s.items.get(n).unwrap_or_else(|| {
        panic!(
            "seq_handler: unexpected call #{n}: test supplied only {} items",
            s.items.len()
        )
    });
    let status = StatusCode::from_u16(code)
        .unwrap_or_else(|_| panic!("seq_handler: item #{n} has invalid status code {code}"));
    (status, body)
}

async fn server(items: Vec<(u16, &'static str)>) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let seq = Seq {
        hits: hits.clone(),
        items: Arc::new(items),
    };
    let app = Router::new()
        .route("/search/geocode/v6/forward", get(seq_handler))
        .with_state(seq);
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = ln.local_addr().expect("addr");
    // `drop` explicitly discards the serve result; using `let _` would trigger
    // `let_underscore_must_use` on the `#[must_use]` Result.
    tokio::spawn(async move {
        drop(axum::serve(ln, app).await);
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn concurrent_dedup_and_zero_cap_cache_hit() {
    let pool = pg().await;
    let (url, hits) = server(vec![(200, CORCORAN_FC)]).await;
    let name = format!("test-dedup-{}", Uuid::new_v4().simple());
    let variant = format!("  {}  ", name.to_uppercase());

    // Cloned handles share the in-process singleflight turn so concurrent same-key callers
    // coalesce to a single HTTP request without holding any Postgres lock across network I/O.
    let places1 = Places::with_lookup(
        pool.clone(),
        Config {
            base_url: url.clone(),
            token: "fake".into(),
        },
    );
    let places2 = places1.clone();

    let ledger = FakeLedger::open();
    let (s1, s2) = (ledger.paying(), ledger.paying());
    let (r1, r2) = tokio::join!(places1.lookup(&name, &s1), places2.lookup(&variant, &s2),);
    let r1 = r1.expect("first lookup");
    let r2 = r2.expect("second lookup");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "both names fold to same key: one HTTP call"
    );

    ledger.flush().await;
    let rows = ledger.reservations();
    assert_eq!(rows.len(), 1, "one ledger charge for the single HTTP call");
    assert_eq!(
        rows.first().expect("one row was asserted above").charged,
        Some(Usd::parse("0.005").expect("0.005 is the Mapbox list price")),
        "charge is exactly the Mapbox list price ($0.005)"
    );

    // Exactly one of the two concurrent callers paid Mapbox; the deduped caller read from cache.
    let (r1_candidates, r1_paid) = r1.into_parts();
    let (r2_candidates, r2_paid) = r2.into_parts();
    assert_eq!(
        usize::from(r1_paid.is_some()) + usize::from(r2_paid.is_some()),
        1,
        "exactly one concurrent caller paid and returns a PaidRef receipt"
    );

    // Both callers return the same two Corcoran features in the same order.
    let expected_ids = [FEATURE_ID_CITY, FEATURE_ID_STREET];
    let r1_ids: Vec<&str> = r1_candidates.iter().map(|c| c.feature_id()).collect();
    let r2_ids: Vec<&str> = r2_candidates.iter().map(|c| c.feature_id()).collect();
    assert_eq!(
        r1_ids, expected_ids,
        "first caller gets both Corcoran features in order"
    );
    assert_eq!(
        r2_ids, expected_ids,
        "second caller (deduped) gets same features in same order"
    );

    // A fresh third handle with zero budget succeeds from cache: spend.pay() is never called
    // under the lock for a cache hit, so no charge is attempted and the zero cap is not hit.
    let places3 = Places::with_lookup(
        pool.clone(),
        Config {
            base_url: url.clone(),
            token: "fake".into(),
        },
    );
    let zero = FakeLedger::capped(Usd::ZERO).paying();
    let r3 = places3
        .lookup(&name, &zero)
        .await
        .expect("cache hit on zero cap");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "cache hit makes no HTTP call"
    );
    let (r3_candidates, r3_paid) = r3.into_parts();
    assert!(
        r3_paid.is_none(),
        "cache hit pays nothing and returns no PaidRef receipt"
    );
    let r3_ids: Vec<&str> = r3_candidates.iter().map(|c| c.feature_id()).collect();
    assert_eq!(
        r3_ids, expected_ids,
        "third handle cache hit returns same features in same order"
    );
}

/// Regression: context areas (district, region) must survive parse → save → get.
///
/// The observed failure was silent: parse produced a Candidate with areas, but save never
/// wrote them (no place_area rows) and get returned None. This test covers all three stages.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn context_areas_survive_parse_save_get() {
    use places::{AreaLevel, Places};

    // A single Roseville, CA feature with district (Placer County) and region (California).
    const ROSEVILLE_FC: &str = concat!(
        r#"{"type":"FeatureCollection","features":["#,
        r#"{"geometry":{"type":"Point","coordinates":[-121.3153,38.7521]},"#,
        r#""properties":{"mapbox_id":"place.roseville","feature_type":"place","#,
        r#""full_address":"Roseville, CA 95678, United States","name":"Roseville","#,
        r#""context":{"district":{"mapbox_id":"district.placer","name":"Placer County"},"#,
        r#""region":{"mapbox_id":"region.california","name":"California"}}}}"#,
        r#"]}"#,
    );

    let pool = pg().await;
    let places = Places::new(pool);

    // Stage 1: parse — areas are on the Candidate.
    let candidates = places::mapbox::parse(ROSEVILLE_FC).expect("parse");
    assert_eq!(candidates.len(), 1);
    let c = candidates.first().expect("at least one candidate");
    assert_eq!(c.feature_id(), "place.roseville");
    // city (own identity) + district + region
    assert_eq!(c.areas().len(), 3, "parse: city, district and region on candidate");

    // Stage 2: save — returns a stable id.
    let id = places.save(c).await.expect("save");

    // Stage 3: get — areas come back intact.
    let place = places.get(id).await.expect("get");
    let areas = place.areas;
    assert_eq!(areas.len(), 3, "get: city, district and region present");
    let city = areas.iter().find(|a| a.level == AreaLevel::City).expect("city");
    assert_eq!(city.feature_id, "place.roseville");
    assert_eq!(city.label, "Roseville");
    let district = areas.iter().find(|a| a.level == AreaLevel::District).expect("district");
    assert_eq!(district.feature_id, "district.placer");
    assert_eq!(district.label, "Placer County");
    let region = areas.iter().find(|a| a.level == AreaLevel::Region).expect("region");
    assert_eq!(region.feature_id, "region.california");
    assert_eq!(region.label, "California");

    // Idempotency: second save returns the same id and does not error.
    let id2 = places.save(c).await.expect("second save");
    assert_eq!(id, id2, "stable id on second save");
}

/// Regression: a place first saved without context areas gets them added when a later save
/// supplies them. The place id stays stable; known levels are never overwritten.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn later_save_supplies_missing_areas() {
    use places::{AreaLevel, Places};

    // No context key: simulates a cached response that predates context tracking.
    const NO_CONTEXT_FC: &str = concat!(
        r#"{"type":"FeatureCollection","features":["#,
        r#"{"geometry":{"type":"Point","coordinates":[-119.5593,36.0977]},"#,
        r#""properties":{"mapbox_id":"place.corcoran-no-ctx","feature_type":"place","name":"Corcoran"}}"#,
        r#"]}"#,
    );

    // Same feature_id, now carries a region from a fresh provider response.
    const WITH_CONTEXT_FC: &str = concat!(
        r#"{"type":"FeatureCollection","features":["#,
        r#"{"geometry":{"type":"Point","coordinates":[-119.5593,36.0977]},"#,
        r#""properties":{"mapbox_id":"place.corcoran-no-ctx","feature_type":"place","name":"Corcoran","#,
        r#""context":{"region":{"mapbox_id":"region.california","name":"California"}}}}"#,
        r#"]}"#,
    );

    let pool = pg().await;
    let places = Places::new(pool);

    // First save: no context available yet; own city identity is still present.
    let no_ctx_parsed = places::mapbox::parse(NO_CONTEXT_FC).expect("parse");
    let no_ctx = no_ctx_parsed.first().expect("at least one candidate");
    let id = places.save(no_ctx).await.expect("first save");
    let place = places.get(id).await.expect("get after first save");
    assert_eq!(place.areas.len(), 1, "no context yet → city area only");
    let [only_area] = place.areas.as_slice() else { panic!("expected exactly one area") };
    assert_eq!(only_area.level, AreaLevel::City);

    // Later save: same feature_id, context now present — the region must be added.
    let with_ctx_parsed = places::mapbox::parse(WITH_CONTEXT_FC).expect("parse");
    let with_ctx = with_ctx_parsed.first().expect("at least one candidate");
    let id2 = places.save(with_ctx).await.expect("re-save with context");
    assert_eq!(id, id2, "same place id");
    let place2 = places.get(id2).await.expect("get after re-save");
    assert_eq!(place2.areas.len(), 2, "region added by later replay");
    let region2 = place2.areas.iter().find(|a| a.level == AreaLevel::Region).expect("region");
    assert_eq!(region2.feature_id, "region.california");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn failure_sequence_malformed_503_valid_then_cache() {
    let pool = pg().await;
    let (url, hits) = server(vec![(200, MALFORMED), (503, ""), (200, EMPTY_FC)]).await;
    let name = format!("test-fail-{}", Uuid::new_v4().simple());
    let places = Places::with_lookup(
        pool,
        Config {
            base_url: url,
            token: "fake".into(),
        },
    );
    let ledger = FakeLedger::open();

    // malformed 2xx: parse error; must NOT be cached (parse runs before INSERT)
    assert!(
        places.lookup(&name, &ledger.paying()).await.is_err(),
        "malformed → error"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // hits == 2 here means the malformed body was not stored and the second call hit the server
    assert!(
        places.lookup(&name, &ledger.paying()).await.is_err(),
        "503 → error"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "malformed body must not be cached"
    );
    // valid empty: success, cached
    let empty_lookup = places
        .lookup(&name, &ledger.paying())
        .await
        .expect("valid empty");
    assert!(empty_lookup.paid_ref().is_some(), "fresh empty lookup billed Mapbox");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    // zero-cap: succeeds from cache without paying
    let zero = FakeLedger::capped(Usd::ZERO).paying();
    let cached_empty = places.lookup(&name, &zero).await.expect("cached empty");
    assert!(cached_empty.paid_ref().is_none(), "cached empty lookup pays nothing");
    assert_eq!(hits.load(Ordering::SeqCst), 3, "valid empty is cached");
}

/// Regression: an in-flight Mapbox HTTP call for city A must NOT block an unrelated lookup for city B
/// (zero Postgres transaction or 1-connection pool held across HTTP). Uses deterministic gates:
/// city A stays parked inside the HTTP handler until city B has finished and committed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn unrelated_lookup_does_not_block_behind_slow_http() {
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct SlowFast {
        slow_key: String,
        slow_started: Arc<Notify>,
        release_slow: Arc<Notify>,
    }

    async fn handler(
        State(state): State<SlowFast>,
        uri: axum::http::Uri,
    ) -> impl axum::response::IntoResponse {
        if uri.query().is_some_and(|q| q.contains(&state.slow_key)) {
            state.slow_started.notify_one();
            state.release_slow.notified().await;
        }
        (StatusCode::OK, EMPTY_FC)
    }

    let pool = pg().await;
    let slow_name = format!("slow-{}", Uuid::new_v4().simple());
    let fast_name = format!("fast-{}", Uuid::new_v4().simple());
    let slow_started = Arc::new(Notify::new());
    let release_slow = Arc::new(Notify::new());
    let app = Router::new()
        .route("/search/geocode/v6/forward", get(handler))
        .with_state(SlowFast {
            slow_key: slow_name.clone(),
            slow_started: Arc::clone(&slow_started),
            release_slow: Arc::clone(&release_slow),
        });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let places = Places::with_lookup(
        pool,
        Config {
            base_url: format!("http://{addr}"),
            token: "fake".into(),
        },
    );
    let ledger = FakeLedger::open();

    let places_slow = places.clone();
    let spend_slow = ledger.paying();
    let slow_task = tokio::spawn(async move { places_slow.lookup(&slow_name, &spend_slow).await });

    // Wait until city A is actively inside the HTTP handler, then prove city B finishes while A is parked.
    slow_started.notified().await;
    let (fast_candidates, fast_paid) = places
        .lookup(&fast_name, &ledger.paying())
        .await
        .expect("fast lookup must complete while slow HTTP is parked")
        .into_parts();
    assert!(fast_candidates.is_empty());
    assert!(fast_paid.is_some());

    release_slow.notify_one();
    let (slow_candidates, slow_paid) = slow_task
        .await
        .expect("slow task join")
        .expect("slow lookup")
        .into_parts();
    assert!(slow_candidates.is_empty());
    assert!(slow_paid.is_some());
}

/// Regression: two independent handles (simulating separate processes) racing on the same cold
/// cache key both commit cleanly via `ON CONFLICT (key) DO NOTHING` without `23505`.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn cross_handle_race_hits_on_conflict_without_23505() {
    use tokio::sync::Barrier;

    async fn barrier_handler(State(barrier): State<Arc<Barrier>>) -> impl axum::response::IntoResponse {
        barrier.wait().await;
        (StatusCode::OK, CORCORAN_FC)
    }

    let pool = pg().await;
    let barrier = Arc::new(Barrier::new(2));
    let app = Router::new()
        .route("/search/geocode/v6/forward", get(barrier_handler))
        .with_state(barrier);
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let base_url = format!("http://{addr}");
    let p1 = Places::with_lookup(pool.clone(), Config { base_url: base_url.clone(), token: "fake".into() });
    let p2 = Places::with_lookup(pool.clone(), Config { base_url, token: "fake".into() });
    let key = format!("race-{}", Uuid::new_v4().simple());
    let ledger = FakeLedger::open();

    let (s1, s2) = (ledger.paying(), ledger.paying());
    let (r1, r2) = tokio::join!(p1.lookup(&key, &s1), p2.lookup(&key, &s2));
    let (c1, _) = r1.expect("first racer must not fail with 23505").into_parts();
    let (c2, _) = r2.expect("second racer must not fail with 23505").into_parts();
    assert_eq!(c1.len(), 2);
    assert_eq!(c2.len(), 2);
}

/// Regression: concurrent `save` and `lookup` writing overlapping `known_area` rows must acquire
/// `places.area_membership_order` in the same canonical order and never hit `40P01` deadlock.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn concurrent_save_and_lookup_do_not_deadlock() {
    let pool = pg().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let shared_region = format!("region.shared-{suffix}");
    let body = format!(
        concat!(
            r#"{{"type":"FeatureCollection","features":[{{"geometry":{{"type":"Point","coordinates":[-122.33,47.60]}},"#,
            r#""properties":{{"mapbox_id":"place.a-{s}","feature_type":"place","name":"CityA","#,
            r#""context":{{"region":{{"mapbox_id":"{r}","name":"SharedState"}}}}}}}}]}}"#
        ),
        s = suffix,
        r = shared_region,
    );
    let body_arc = Arc::new(body);
    let app = Router::new().route(
        "/search/geocode/v6/forward",
        get({
            let body_arc = Arc::clone(&body_arc);
            move || {
                let body_arc = Arc::clone(&body_arc);
                async move { (StatusCode::OK, (*body_arc).clone()) }
            }
        }),
    );
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let places = Places::with_lookup(
        pool,
        Config {
            base_url: format!("http://{addr}"),
            token: "fake".into(),
        },
    );
    let candidates = places::mapbox::parse(&body_arc).expect("parse");
    let candidate = candidates.first().expect("candidate").clone();
    let ledger = FakeLedger::open();

    let mut tasks = Vec::new();
    for i in 0..8 {
        let p = places.clone();
        let c = candidate.clone();
        let s = ledger.paying();
        let q = format!("deadlock-check-{suffix}-{i}");
        tasks.push(tokio::spawn(async move {
            let (save_res, lookup_res) = tokio::join!(p.save(&c), p.lookup(&q, &s));
            save_res.expect("save must not deadlock");
            let (candidates, _paid) = lookup_res.expect("lookup must not deadlock").into_parts();
            assert_eq!(candidates.len(), 1);
        }));
    }
    for t in tasks {
        t.await.expect("join");
    }
}

/// Regression: a singleflight waiter blocked behind a parked leader must honor `spend.cancelled()`
/// immediately instead of waiting for the leader's HTTP timeout.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn singleflight_waiter_honors_spend_cancellation() {
    use places::LookupFailed;
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct Parked {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    async fn parked_handler(State(p): State<Parked>) -> impl axum::response::IntoResponse {
        p.started.notify_one();
        p.release.notified().await;
        (StatusCode::OK, EMPTY_FC)
    }

    let pool = pg().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = Router::new()
        .route("/search/geocode/v6/forward", get(parked_handler))
        .with_state(Parked {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let places = Places::with_lookup(
        pool,
        Config {
            base_url: format!("http://{addr}"),
            token: "fake".into(),
        },
    );
    let key = format!("waiter-cancel-{}", Uuid::new_v4().simple());
    let ledger = FakeLedger::open();

    let p_leader = places.clone();
    let k_leader = key.clone();
    let s_leader = ledger.paying();
    let leader_task = tokio::spawn(async move { p_leader.lookup(&k_leader, &s_leader).await });

    // Wait until the leader owns the singleflight turn and is actively parked in HTTP.
    started.notified().await;

    let (waiter_spend, cancel) = ledger.paying().cancellable();
    let p_waiter = places.clone();
    let k_waiter = key.clone();
    let waiter_task = tokio::spawn(async move { p_waiter.lookup(&k_waiter, &waiter_spend).await });

    // Yield briefly so waiter enters Turn::Wait, then cancel it while the leader stays parked.
    tokio::task::yield_now().await;
    cancel.now();

    let err = waiter_task
        .await
        .expect("waiter join")
        .expect_err("cancelled waiter must fail immediately without waiting for leader");
    assert!(
        matches!(err, LookupFailed::BudgetStopped(budget::Stopped::Cancelled)),
        "expected BudgetStopped(Cancelled), got {err:?}"
    );

    // Leader is unaffected and finishes cleanly once released.
    release.notify_one();
    let (candidates, paid) = leader_task
        .await
        .expect("leader join")
        .expect("leader lookup succeeds")
        .into_parts();
    assert!(candidates.is_empty());
    assert!(paid.is_some());
}

/// Regression: configuring Pelias against a database that already contains Mapbox `known_area` rows
/// fails closed with `LookupFailed::Configuration` at $0 BEFORE sending HTTP or charging the ledger.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn pelias_fails_closed_before_http_on_mapbox_db() {
    use budget::Price;
    use places::{LookupFailed, PeliasBilling, PeliasConfig};

    let pool = pg().await;
    // Ensure at least one Mapbox known_area row exists in the shared test DB.
    let mb_candidates = places::mapbox::parse(
        r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-122.4,37.7]},"properties":{"mapbox_id":"place.sf-guard","feature_type":"place","name":"San Francisco"}}]}"#,
    )
    .expect("parse mapbox");
    Places::new(pool.clone())
        .save(mb_candidates.first().expect("candidate"))
        .await
        .expect("save mapbox place");

    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/search",
        get({
            let hits = Arc::clone(&hits);
            move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, EMPTY_FC)
                }
            }
        }),
    );
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let pelias = Places::with_pelias(
        pool,
        PeliasConfig {
            base_url: format!("http://{addr}"),
            billing: PeliasBilling::Metered {
                api_key: Some("ge-secret".into()),
                price: Price::lit("0.0005"),
            },
        },
    );
    let ledger = FakeLedger::open();
    let err = pelias
        .lookup(&format!("mixed-guard-{}", Uuid::new_v4().simple()), &ledger.paying())
        .await
        .expect_err("pelias lookup on mapbox DB must fail closed");
    assert!(
        matches!(err, LookupFailed::Configuration(_)),
        "expected Configuration error, got {err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "must fail before sending HTTP");
    ledger.flush().await;
    assert!(
        ledger.reservations().is_empty(),
        "must fail at $0 before reserving budget"
    );
}

/// Runs Pelias end-to-end on its own isolated database (preserving the single-provider invariant
/// on the shared Mapbox test DB) covering metered Geocode Earth billing, api_key stripping from
/// `lookup_cache`, WOF area resolution + ancestors, `own_area_level` SQL seam, and `$0` self-hosted
/// Pelias with cancellation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn pelias_metered_and_self_hosted_lookup_cache_areas_and_cancel() {
    use budget::Price;
    use places::{
        append_place_own_area_level_to, AreaLevel, AreaResolution, LookupFailed, PeliasBilling,
        PeliasConfig, PointPrecision,
    };

    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let base_db_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let admin_pool = sqlx::PgPool::connect(&base_db_url).await.expect("connect admin");
    let iso_db = format!("places_pelias_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {iso_db}"))
        .execute(&admin_pool)
        .await
        .expect("create isolated pelias db");

    let mut iso_url = reqwest::Url::parse(&base_db_url).expect("parse TEST_DATABASE_URL");
    iso_url.set_path(&format!("/{iso_db}"));
    let pool = sqlx::PgPool::connect(iso_url.as_str()).await.expect("connect iso");
    Places::migrate(&pool).await.expect("migrate iso");

    let suffix = Uuid::new_v4().simple().to_string();
    let city_gid = format!("whosonfirst:locality:naples-{suffix}");
    let county_gid = format!("whosonfirst:county:naples-{suffix}");
    let region_gid = format!("whosonfirst:region:campania-{suffix}");
    let country_gid = format!("whosonfirst:country:italy-{suffix}");
    let venue_gid = format!("openstreetmap:venue:da-michele-{suffix}");
    let city_name = format!("Naples-{suffix}");
    let region_name = format!("Campania-{suffix}");
    let country_name = format!("Italy-{suffix}");

    let pelias_fc = Arc::new(format!(
        r#"{{
            "type": "FeatureCollection",
            "features": [{{
                "type": "Feature",
                "geometry": {{"type": "Point", "coordinates": [14.2681, 40.8518]}},
                "properties": {{
                    "gid": "{city_gid}",
                    "layer": "locality",
                    "name": "{city_name}",
                    "label": "{city_name}, {region_name}, {country_name}",
                    "locality": "{city_name}",
                    "locality_gid": "{city_gid}",
                    "county": "Metro Naples",
                    "county_gid": "{county_gid}",
                    "region": "{region_name}",
                    "region_gid": "{region_gid}",
                    "country": "{country_name}",
                    "country_gid": "{country_gid}"
                }}
            }},
            {{
                "type": "Feature",
                "geometry": {{"type": "Point", "coordinates": [14.2633, 40.8498]}},
                "properties": {{
                    "gid": "{venue_gid}",
                    "layer": "venue",
                    "name": "L'Antica Pizzeria da Michele",
                    "label": "L'Antica Pizzeria da Michele, {city_name}, {country_name}",
                    "locality": "{city_name}",
                    "locality_gid": "{city_gid}",
                    "country": "{country_name}",
                    "country_gid": "{country_gid}"
                }}
            }}]
        }}"#
    ));

    let hits = Arc::new(AtomicUsize::new(0));
    let seen_api_key = Arc::new(std::sync::Mutex::new(None::<String>));
    let app = Router::new().route(
        "/v1/search",
        get({
            let hits = Arc::clone(&hits);
            let pelias_fc = Arc::clone(&pelias_fc);
            let seen_api_key = Arc::clone(&seen_api_key);
            move |axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let hits = Arc::clone(&hits);
                let pelias_fc = Arc::clone(&pelias_fc);
                let seen_api_key = Arc::clone(&seen_api_key);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if let Some(k) = params.get("api_key") {
                        *seen_api_key.lock().expect("lock") = Some(k.clone());
                    }
                    (StatusCode::OK, (*pelias_fc).clone())
                }
            }
        }),
    );
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });
    let base_url = format!("http://{addr}");

    // 1. Metered Pelias (e.g. Geocode Earth Basic @ $0.0005): exact charge, api_key stripped from cache key.
    let metered = Places::with_pelias(
        pool.clone(),
        PeliasConfig {
            base_url: base_url.clone(),
            billing: PeliasBilling::Metered {
                api_key: Some("ge-secret-key".into()),
                price: Price::lit("0.0005"),
            },
        },
    );
    let ledger = FakeLedger::open();
    let q_metered = format!("pelias-metered-{suffix}");
    let (c1, p1) = metered
        .lookup(&q_metered, &ledger.paying())
        .await
        .expect("metered pelias lookup")
        .into_parts();
    assert!(p1.is_some(), "metered Pelias must emit PaidRef on miss");
    assert_eq!(c1.len(), 2);
    let city_cand = c1.first().expect("city candidate");
    let venue_cand = c1.get(1).expect("venue candidate");
    assert_eq!(city_cand.provider(), "pelias");
    assert_eq!(city_cand.precision(), PointPrecision::City);
    assert_eq!(city_cand.own_area_level(), Some(AreaLevel::City));
    assert_eq!(venue_cand.precision(), PointPrecision::ExactVenue);
    assert_eq!(venue_cand.own_area_level(), None);
    assert_eq!(
        seen_api_key.lock().expect("lock").as_deref(),
        Some("ge-secret-key"),
        "outgoing request must carry api_key"
    );
    let leaked_keys: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM places.lookup_cache WHERE key LIKE '%ge-secret-key%'",
    )
    .fetch_one(&pool)
    .await
    .expect("cache query");
    assert_eq!(leaked_keys, 0, "api_key must NEVER enter places.lookup_cache");

    ledger.flush().await;
    assert_eq!(ledger.reservations().len(), 1);
    assert_eq!(
        ledger.reservations().first().expect("row").charged,
        Some(Usd::parse("0.0005").expect("0.0005"))
    );

    // Save both city and venue candidates; verify `Place::own_area_level()` + SQL seam + WOF areas.
    let saved_city = metered.save(city_cand).await.expect("save pelias city");
    let saved_venue = metered.save(venue_cand).await.expect("save pelias venue");
    assert_eq!(
        metered.get(saved_city).await.expect("get city").own_area_level(),
        Some(AreaLevel::City)
    );
    assert_eq!(
        metered.get(saved_venue).await.expect("get venue").own_area_level(),
        None
    );

    let mut qb = sqlx::QueryBuilder::new("SELECT _own.id, _own.own_area_level FROM (");
    append_place_own_area_level_to(&mut qb);
    qb.push(") _own WHERE _own.id IN (")
        .push_bind(saved_city)
        .push(", ")
        .push_bind(saved_venue)
        .push(")");
    let own_rows: Vec<(places::PlaceId, Option<String>)> = qb
        .build_query_as()
        .fetch_all(&pool)
        .await
        .expect("own_area_level SQL query");
    let city_sql_level = own_rows
        .iter()
        .find(|(id, _)| *id == saved_city)
        .and_then(|(_, lvl)| lvl.as_deref());
    let venue_sql_level = own_rows
        .iter()
        .find(|(id, _)| *id == saved_venue)
        .and_then(|(_, lvl)| lvl.as_deref());
    assert_eq!(city_sql_level, Some("city"), "Pelias locality must project own_area_level='city'");
    assert_eq!(venue_sql_level, None, "Pelias venue must project own_area_level=NULL");

    let resolved = metered
        .resolve_area(&region_name)
        .await
        .expect("resolve region");
    assert_eq!(
        resolved,
        AreaResolution::Found {
            canonical_name: format!("{region_name}, {country_name}"),
            provider: "pelias".into(),
            feature_id: region_gid.clone(),
            place_ids: vec![saved_city],
        }
    );
    let ancestors = metered
        .resolve_ancestors("pelias", &city_gid)
        .await
        .expect("resolve ancestors");
    let levels: Vec<AreaLevel> = ancestors.iter().map(|a| a.level).collect();
    assert_eq!(levels, vec![AreaLevel::District, AreaLevel::Region, AreaLevel::Country]);

    // 2. Self-hosted Pelias ($0.0000, no api_key): zero ledger reservations, paid_ref == None,
    //    and immediate cancellation when spend is cancelled.
    let self_hosted = Places::with_pelias(pool.clone(), PeliasConfig::self_hosted(base_url));
    let free_ledger = FakeLedger::open();
    let q_free = format!("pelias-free-{suffix}");
    let (c_free, p_free) = self_hosted
        .lookup(&q_free, &free_ledger.paying())
        .await
        .expect("self-hosted pelias lookup")
        .into_parts();
    assert_eq!(c_free.len(), 2);
    assert!(p_free.is_none(), "self-hosted Pelias must incur zero PaidRef");
    free_ledger.flush().await;
    assert!(free_ledger.reservations().is_empty(), "self-hosted Pelias must write zero ledger rows");

    let (cancelled_spend, cancel) = free_ledger.paying().cancellable();
    cancel.now();
    let err = self_hosted
        .lookup(&format!("pelias-cancelled-{suffix}"), &cancelled_spend)
        .await
        .expect_err("cancelled spend must stop self-hosted Pelias lookup");
    assert!(
        matches!(err, LookupFailed::BudgetStopped(budget::Stopped::Cancelled)),
        "expected BudgetStopped(Cancelled), got {err:?}"
    );

    // Clean up isolated database.
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {iso_db}"))
        .execute(&admin_pool)
        .await
        .expect("drop isolated pelias db");
}
