#![allow(clippy::expect_used)]
//! Pelias / Who's On First geocoder integration tests and single-provider database guard regressions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use budget::fakes::FakeLedger;
use budget::{Price, Usd};
use places::{
    append_place_own_area_level_to, AreaLevel, AreaResolution, LookupFailed, PeliasBilling,
    PeliasConfig, Places, PointPrecision,
};
use tokio::sync::Notify;
use uuid::Uuid;

const EMPTY_FC: &str = r#"{"type":"FeatureCollection","features":[]}"#;

async fn pg() -> sqlx::PgPool {
    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let p = sqlx::PgPool::connect(&url).await.expect("connect");
    Places::migrate(&p).await.expect("migrate");
    p
}

/// Regression: configuring Pelias against a database that already contains Mapbox `known_area` rows
/// fails closed with `LookupFailed::ProviderConflict { paid_ref: None }` at $0 BEFORE sending HTTP
/// or charging the ledger, AND `Places::save` rejects mixed-provider writes as well.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn pelias_fails_closed_before_http_on_mapbox_db() {
    let pool = pg().await;
    let mb_candidates = places::mapbox::parse(
        r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-122.4,37.7]},"properties":{"mapbox_id":"place.sf-guard","feature_type":"place","name":"San Francisco"}}]}"#,
    )
    .expect("parse mapbox");
    Places::new(pool.clone())
        .save(mb_candidates.first().expect("candidate"))
        .await
        .expect("save mapbox place");

    // Direct `save` of a Pelias candidate into a Mapbox DB must also fail closed.
    let pelias_cands = places::pelias::parse(
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[14.26,40.85]},"properties":{"gid":"whosonfirst:locality:101","layer":"locality","name":"Naples","label":"Naples, Italy"}}]}"#,
    )
    .expect("parse pelias");
    assert!(
        Places::new(pool.clone())
            .save(pelias_cands.first().expect("pelias candidate"))
            .await
            .is_err(),
        "direct save must reject mixing Pelias areas into a Mapbox database"
    );

    // Base URLs carrying credentials or query parameters must be rejected before HTTP/cache.
    let bad_url_places = Places::with_pelias(
        pool.clone(),
        PeliasConfig::self_hosted("http://user:pass@127.0.0.1:9?api_key=leak"),
    );
    let bad_err = bad_url_places
        .lookup("naples", &FakeLedger::open().paying())
        .await
        .expect_err("userinfo/query in base_url must fail Configuration");
    assert!(matches!(bad_err, LookupFailed::Configuration(_)));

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
        matches!(
            err,
            LookupFailed::ProviderConflict {
                ref existing,
                ref requested,
                paid_ref: None,
            } if existing == "mapbox" && requested == "pelias"
        ),
        "expected ProviderConflict(mapbox vs pelias, paid_ref: None), got {err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "must fail before sending HTTP");
    ledger.flush().await;
    assert!(
        ledger.reservations().is_empty(),
        "must fail at $0 before reserving budget"
    );
}

/// Regression: if a cross-process provider race occurs AFTER metered HTTP payment (both pass the
/// $0 preflight on an empty DB, and another process commits Mapbox areas while Pelias HTTP is
/// in-flight), the losing lookup fails with `ProviderConflict` AND preserves its `PaidRef` receipt.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn post_payment_provider_conflict_preserves_paid_ref() {
    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let base_db_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let admin_pool = sqlx::PgPool::connect(&base_db_url).await.expect("connect admin");
    let iso_db = format!("places_race_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {iso_db}"))
        .execute(&admin_pool)
        .await
        .expect("create isolated race db");

    let mut iso_url = reqwest::Url::parse(&base_db_url).expect("parse TEST_DATABASE_URL");
    iso_url.set_path(&format!("/{iso_db}"));
    let pool = sqlx::PgPool::connect(iso_url.as_str()).await.expect("connect iso");
    Places::migrate(&pool).await.expect("migrate iso");

    #[derive(Clone)]
    struct Gate {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }
    async fn gated(State(g): State<Gate>) -> impl axum::response::IntoResponse {
        g.started.notify_one();
        g.release.notified().await;
        (
            StatusCode::OK,
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[14.26,40.85]},"properties":{"gid":"whosonfirst:locality:101","layer":"locality","name":"Naples","label":"Naples, Italy"}}]}"#,
        )
    }

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = Router::new()
        .route("/v1/search", get(gated))
        .with_state(Gate {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = ln.local_addr().expect("addr");
    tokio::spawn(async move { drop(axum::serve(ln, app).await); });

    let pelias = Places::with_pelias(
        pool.clone(),
        PeliasConfig {
            base_url: format!("http://{addr}"),
            billing: PeliasBilling::Metered {
                api_key: Some("ge-secret".into()),
                price: Price::lit("0.0005"),
            },
        },
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let lookup_task = tokio::spawn(async move { pelias.lookup("naples", &spend).await });

    // Wait until Pelias has passed the $0 preflight and is actively inside the metered HTTP call.
    started.notified().await;

    // Concurrent process commits a Mapbox place before Pelias HTTP returns.
    let mb_candidates = places::mapbox::parse(
        r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-122.4,37.7]},"properties":{"mapbox_id":"place.sf-race","feature_type":"place","name":"San Francisco"}}]}"#,
    )
    .expect("parse mapbox");
    Places::new(pool.clone())
        .save(mb_candidates.first().expect("candidate"))
        .await
        .expect("commit mapbox first");

    release.notify_one();
    let err = lookup_task
        .await
        .expect("join")
        .expect_err("post-payment conflict must fail");
    assert!(
        matches!(
            err,
            LookupFailed::ProviderConflict {
                ref existing,
                ref requested,
                paid_ref: Some(_),
            } if existing == "mapbox" && requested == "pelias"
        ),
        "expected ProviderConflict with Some(paid_ref), got {err:?}"
    );
    assert!(
        err.paid_ref().is_some(),
        "LookupFailed::paid_ref() must surface the billed receipt on post-payment ProviderConflict"
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {iso_db} WITH (FORCE)"))
        .execute(&admin_pool)
        .await
        .expect("drop isolated race db");
}

/// Runs Pelias end-to-end on its own isolated database (preserving the single-provider invariant
/// on the shared Mapbox test DB) covering metered Geocode Earth billing, api_key stripping from
/// `lookup_cache`, WOF area resolution + ancestors, `own_area_level` SQL seam, and `$0` self-hosted
/// Pelias with cancellation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn pelias_metered_and_self_hosted_lookup_cache_areas_and_cancel() {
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
    sqlx::query(&format!("DROP DATABASE IF EXISTS {iso_db} WITH (FORCE)"))
        .execute(&admin_pool)
        .await
        .expect("drop isolated pelias db");
}
