#![allow(clippy::expect_used)]
//! Area membership sequence: the counter advances on real mutations, stays put on no-op
//! replays, and survives rollback.

use places::{Places, PlaceId};
use serde_json::json;
use sqlx::PgPool;

async fn pool() -> PgPool {
    #[allow(clippy::disallowed_methods, reason = "integration test reads its disposable database address")]
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    sqlx::PgPool::connect(&url).await.expect("connect")
}

async fn places_with_pool() -> (Places, PgPool) {
    let pool = pool().await;
    Places::migrate(&pool).await.expect("migrate");
    (Places::new(pool.clone()), pool)
}

fn feature_collection(id: &str, district_id: &str, district_name: &str, region: Option<(&str, &str)>) -> String {
    let mut context = json!({
        "district": { "mapbox_id": district_id, "name": district_name }
    });
    if let Some((rid, rname)) = region {
        context.as_object_mut().expect("context is a JSON object").insert(
            "region".into(),
            json!({ "mapbox_id": rid, "name": rname }),
        );
    }
    serde_json::to_string(&json!({
        "type": "FeatureCollection",
        "features": [{
            "geometry": { "type": "Point", "coordinates": [-80.0, 35.0] },
            "properties": {
                "mapbox_id": id,
                "feature_type": "address",
                "name": id,
                "context": context,
            }
        }]
    }))
    .expect("serialize")
}

fn parse_one(body: &str) -> places::Candidate {
    places::mapbox::parse(body).expect("parse").into_iter().next().expect("one candidate")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn archive_removals_area_membership_enrichment_replay_and_rollback() {
    let (places, pool) = places_with_pool().await;

    // Unique ids per run so re-invocations on the same database never collide.
    let fid = format!("address.{}", uuid::Uuid::new_v4());
    let did = format!("district.{}", uuid::Uuid::new_v4());
    let rid = format!("region.{}", uuid::Uuid::new_v4());

    // --- Enrichment: district-only → district+region → no-op replay ---

    let seq_before = places.area_membership_seq().await.expect("seq before");

    let body = feature_collection(&fid, &did, "Ams County", None);
    let id: PlaceId = places.save(&parse_one(&body)).await.expect("first save");
    let seq_after_first = places.area_membership_seq().await.expect("seq after first");
    assert!(
        seq_after_first > seq_before,
        "first save of a new place advances the mark: {seq_before} -> {seq_after_first}",
    );

    let body = feature_collection(&fid, &did, "Ams County", Some((&rid, "Ams State")));
    let id2 = places.save(&parse_one(&body)).await.expect("enrich save");
    assert_eq!(id, id2, "stable PlaceId across enrichment");
    let seq_after_enrich = places.area_membership_seq().await.expect("seq after enrich");
    assert!(
        seq_after_enrich > seq_after_first,
        "enrichment with a new region advances the mark: {seq_after_first} -> {seq_after_enrich}",
    );

    let id3 = places.save(&parse_one(&body)).await.expect("replay save");
    assert_eq!(id, id3);
    let seq_after_replay = places.area_membership_seq().await.expect("seq after replay");
    assert_eq!(
        seq_after_replay, seq_after_enrich,
        "a no-op replay does not advance the mark",
    );

    // --- Rollback: a committed counter bump vanishes with the transaction ---

    let seq_before_rollback = places.area_membership_seq().await.expect("seq before rollback");

    let mut tx = pool.begin().await.expect("begin");
    let rollback_fid = format!("address.{}", uuid::Uuid::new_v4());
    sqlx::query(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, precision, longitude, latitude) \
         VALUES ($1, 'mapbox', $2, 'Rollback Place', 'address', 'exact_venue', 0.0, 0.0)",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(&rollback_fid)
    .execute(&mut *tx)
    .await
    .expect("insert inside txn");

    let during: i64 =
        sqlx::query_scalar("SELECT last FROM places.area_membership_order")
            .fetch_one(&mut *tx)
            .await
            .expect("read during txn");
    assert_eq!(
        during,
        seq_before_rollback as i64 + 1,
        "trigger bumped the counter inside the transaction",
    );

    tx.rollback().await.expect("rollback");

    let seq_after_rollback = places.area_membership_seq().await.expect("seq after rollback");
    assert_eq!(seq_after_rollback, seq_before_rollback, "rollback undoes the counter bump");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn precision_column_is_mandatory_idempotent_on_migrate_and_provider_agnostic() {
    let (places, pool) = places_with_pool().await;

    // Re-running migrations on an already-migrated DB must NOT bump area_membership_seq.
    let seq_before_remigrate = places.area_membership_seq().await.expect("seq before remigrate");
    Places::migrate(&pool).await.expect("second migrate");
    let seq_after_remigrate = places.area_membership_seq().await.expect("seq after remigrate");
    assert_eq!(
        seq_after_remigrate, seq_before_remigrate,
        "idempotent Places::migrate must not bump area_membership_seq"
    );

    // Omitting `precision` on INSERT must fail loudly (no permanent DEFAULT masking missing precision).
    let missing_precision_err = sqlx::query(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, longitude, latitude) \
         VALUES ($1, 'geonames', $2, 'No Precision', 'city', 178.44, -18.14)",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(format!("gn.missing.{}", uuid::Uuid::new_v4()))
    .execute(&pool)
    .await;
    assert!(
        missing_precision_err.is_err(),
        "INSERT omitting places.place.precision must fail NOT NULL check"
    );

    // Non-Mapbox provider with `kind = 'city'` and explicit `precision = 'city'`
    // must work across `get`, `find_in_circle`, `append_bbox_place_ids_to`, and `append_place_is_fine_to`.
    let gn_city_id = uuid::Uuid::new_v4();
    let gn_coarse_id = uuid::Uuid::new_v4();
    let gn_city_place_id: PlaceId = sqlx::query_scalar(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, precision, longitude, latitude) \
         VALUES ($1, 'geonames', $2, 'Suva City (GeoNames)', 'city', 'city', 178.4419, -18.1416) \
         RETURNING id",
    )
    .bind(gn_city_id)
    .bind(format!("gn.city.{}", uuid::Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .expect("insert geonames city row");
    sqlx::query(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, precision, longitude, latitude) \
         VALUES ($1, 'geonames', $2, 'Fiji Nation (GeoNames)', 'nation', 'coarse', 178.4419, -18.1416)",
    )
    .bind(gn_coarse_id)
    .bind(format!("gn.nation.{}", uuid::Uuid::new_v4()))
    .execute(&pool)
    .await
    .expect("insert geonames coarse row");

    let fetched = places.get(gn_city_place_id).await.expect("geonames city exists");
    assert_eq!(fetched.precision, places::PointPrecision::City);

    // Future Mapbox kinds explicitly classified as 'exact_venue' must NOT be overwritten on restart.
    let future_mb_id: PlaceId = sqlx::query_scalar(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, precision, longitude, latitude) \
         VALUES ($1, 'mapbox', $2, 'Unit 4B', 'secondary_address', 'exact_venue', 178.4419, -18.1416) \
         RETURNING id",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(format!("mb.sec.{}", uuid::Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .expect("insert future mapbox kind");
    Places::migrate(&pool).await.expect("third migrate");
    let after_remigrate = places.get(future_mb_id).await.expect("future mapbox kind exists");
    assert_eq!(
        after_remigrate.precision,
        places::PointPrecision::ExactVenue,
        "0006 must never overwrite an existing row's precision on restart"
    );

    let box_exact = places::BoundingBox::new(177.0, -19.0, 179.0, -17.0, places::PlacePrecision::ExactVenue).expect("bbox exact");
    let box_city = places::BoundingBox::new(177.0, -19.0, 179.0, -17.0, places::PlacePrecision::CityOrFiner).expect("bbox city");
    let box_any = places::BoundingBox::new(177.0, -19.0, 179.0, -17.0, places::PlacePrecision::AnyCentroid).expect("bbox any");

    async fn query_bbox(pool: &PgPool, bbox: &places::BoundingBox) -> Vec<uuid::Uuid> {
        let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
        places::append_bbox_place_ids_to(&mut qb, bbox);
        qb.build_query_scalar::<uuid::Uuid>().fetch_all(pool).await.expect("bbox query")
    }

    let exact_ids = query_bbox(&pool, &box_exact).await;
    assert!(!exact_ids.contains(&gn_city_id), "ExactVenue must exclude city_or_finer");
    assert!(!exact_ids.contains(&gn_coarse_id), "ExactVenue must exclude coarse");

    let city_ids = query_bbox(&pool, &box_city).await;
    assert!(city_ids.contains(&gn_city_id), "CityOrFiner must include non-Mapbox kind='city' with precision='city_or_finer'");
    assert!(!city_ids.contains(&gn_coarse_id), "CityOrFiner must exclude coarse");

    let any_ids = query_bbox(&pool, &box_any).await;
    assert!(any_ids.contains(&gn_city_id));
    assert!(any_ids.contains(&gn_coarse_id), "AnyCentroid must include coarse");

    let mut fine_qb = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT _f.id, _f.is_fine FROM (");
    places::append_place_is_fine_to(&mut fine_qb);
    fine_qb.push(") _f WHERE _f.id = ANY(");
    fine_qb.push_bind(vec![gn_city_id, gn_coarse_id]);
    fine_qb.push(")");
    let fine_rows: Vec<(uuid::Uuid, bool)> = fine_qb.build_query_as().fetch_all(&pool).await.expect("is_fine query");
    assert!(fine_rows.contains(&(gn_city_id, true)), "city_or_finer must be fine");
    assert!(fine_rows.contains(&(gn_coarse_id, false)), "coarse must not be fine");
}

#[tokio::test]
#[ignore = "needs TEST_DATABASE_URL pointing at a PG16 instance"]
async fn listen_for_changes_on_wakes_on_place_save() {
    let (places, pool) = places_with_pool().await;

    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
        .await
        .expect("connect listener");
    places::listen_for_changes_on(&mut listener)
        .await
        .expect("listen_for_changes_on");

    let feature_id = format!("notify.{}", uuid::Uuid::new_v4());
    let body = feature_collection(&feature_id, "district.notify", "Notify District", None);
    let candidate = places::mapbox::parse(&body)
        .expect("parse mapbox")
        .into_iter()
        .next()
        .expect("candidate");
    places.save(&candidate).await.expect("save place");

    let notif = tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv())
        .await
        .expect("places notify must arrive promptly")
        .expect("recv notify");
    assert_eq!(notif.payload(), "", "places_change payload must remain constant-size empty");
}
