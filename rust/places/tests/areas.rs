#![allow(clippy::expect_used)]
//! Area reads: a name and a stable (provider, feature_id) read the same members, an identity
//! never seen is unknown, and a circle admits only venue-precision places.
//!
//! The database is shared across tests and runs, so every feature id and name here is unique to
//! its test: a name another test saved would turn these into "ambiguous".

use places::{AreaResolution, PlaceId, Places};

async fn places() -> Places {
    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");
    Places::migrate(&pool).await.expect("migrate");
    Places::new(pool)
}

/// One feature of `kind` at (lon, lat), inside `district` and `region`, each as (id, name).
fn feature_collection(id: &str, kind: &str, lon: f64, lat: f64, district: (&str, &str), region: (&str, &str)) -> String {
    format!(
        r#"{{"type":"FeatureCollection","features":[{{"geometry":{{"type":"Point","coordinates":[{lon},{lat}]}},"properties":{{"mapbox_id":"{id}","feature_type":"{kind}","name":"{id}","context":{{"district":{{"mapbox_id":"{}","name":"{}"}},"region":{{"mapbox_id":"{}","name":"{}"}}}}}}}}]}}"#,
        district.0, district.1, region.0, region.1
    )
}

async fn save(places: &Places, body: &str) -> PlaceId {
    let candidates = places::mapbox::parse(body).expect("parse");
    let candidate = candidates.first().expect("one candidate");
    places.save(candidate).await.expect("save")
}

fn sorted(mut ids: Vec<PlaceId>) -> Vec<PlaceId> {
    ids.sort();
    ids
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn a_name_and_its_stable_identity_read_the_same_members() {
    let places = places().await;
    let body = feature_collection(
        "address.byid-venue", "address", 10.0, 10.0,
        ("district.byid-county", "Byid County"), ("region.byid-state", "Byid State"),
    );
    let venue = save(&places, &body).await;

    let by_name = places.resolve_area("byid county").await.expect("by name");
    let AreaResolution::Found { canonical_name, provider, feature_id, place_ids } = &by_name else {
        panic!("a saved district name resolves: {by_name:?}");
    };
    assert_eq!(canonical_name, "Byid County, Byid State");
    assert_eq!((provider.as_str(), feature_id.as_str()), ("mapbox", "district.byid-county"));
    assert_eq!(place_ids, &vec![venue], "the venue inside the district is its member");

    let by_id = places.resolve_area_by_id("mapbox", "district.byid-county").await.expect("by id");
    let AreaResolution::Found { place_ids: by_id_members, .. } = &by_id else { panic!("by id: {by_id:?}") };
    assert_eq!(sorted(by_id_members.clone()), sorted(place_ids.clone()));
    assert_eq!(by_id, by_name, "one resolution whichever way the area is named");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn an_identity_no_response_carried_is_unknown() {
    let places = places().await;
    assert_eq!(
        places.resolve_area_by_id("mapbox", "district.never-seen-anywhere").await.expect("read"),
        AreaResolution::Unknown,
    );
    // The feature id exists only under mapbox; another provider's same id is a different area.
    let body = feature_collection(
        "address.provider-venue", "address", 11.0, 11.0,
        ("district.provider-county", "Provider County"), ("region.provider-state", "Provider State"),
    );
    save(&places, &body).await;
    assert_eq!(
        places.resolve_area_by_id("other-provider", "district.provider-county").await.expect("read"),
        AreaResolution::Unknown,
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn two_features_sharing_a_name_are_ambiguous_by_name_but_exact_by_identity() {
    let places = places().await;
    for (venue, county_id, state_id, state) in [
        ("address.twin-one", "district.twin-one", "region.twin-a", "Twin State A"),
        ("address.twin-two", "district.twin-two", "region.twin-b", "Twin State B"),
    ] {
        let body = feature_collection(venue, "address", 12.0, 12.0, (county_id, "Twin County"), (state_id, state));
        save(&places, &body).await;
    }
    assert_eq!(places.resolve_area("Twin County").await.expect("read"), AreaResolution::Ambiguous);
    // The qualified name tells them apart, and so does the identity.
    let qualified = places.resolve_area("Twin County, Twin State B").await.expect("read");
    let exact = places.resolve_area_by_id("mapbox", "district.twin-two").await.expect("read");
    assert!(matches!(exact, AreaResolution::Found { .. }));
    assert_eq!(qualified, exact);
}

/// One city feature named `city`, in `region` and `country`, each as (id, name).
fn city_collection(id: &str, city: &str, region: (&str, &str), country: (&str, &str)) -> String {
    format!(
        r#"{{"type":"FeatureCollection","features":[{{"geometry":{{"type":"Point","coordinates":[13.0,13.0]}},"properties":{{"mapbox_id":"{id}","feature_type":"place","name":"{city}","context":{{"region":{{"mapbox_id":"{}","name":"{}"}},"country":{{"mapbox_id":"{}","name":"{}"}}}}}}}}]}}"#,
        region.0, region.1, country.0, country.1
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn a_name_reads_as_a_prefix_of_whole_components_and_nothing_looser() {
    let places = places().await;
    for (city_id, region_id, region) in [
        ("place.prefix-a", "region.prefix-a", "Prefix State A"),
        ("place.prefix-b", "region.prefix-b", "Prefix State B"),
        ("place.prefix-c", "region.prefix-c", "Prefix State C"),
    ] {
        let body = city_collection(city_id, "Prefixville", (region_id, region), ("country.prefixland", "Prefixland"));
        save(&places, &body).await;
    }

    // Three cities share the name, so the bare name stays ambiguous.
    assert_eq!(places.resolve_area("Prefixville").await.expect("read"), AreaResolution::Ambiguous);

    // City plus state is a prefix of "Prefixville, Prefix State B, Prefixland" and picks one city.
    let by_prefix = places.resolve_area("prefixville, prefix state b").await.expect("read");
    let AreaResolution::Found { canonical_name, provider, feature_id, .. } = &by_prefix else {
        panic!("city plus state resolves: {by_prefix:?}");
    };
    assert_eq!(canonical_name, "Prefixville, Prefix State B, Prefixland");
    assert_eq!((provider.as_str(), feature_id.as_str()), ("mapbox", "place.prefix-b"));
    // The full qualified name and the stable identity read the same area.
    assert_eq!(places.resolve_area("Prefixville, Prefix State B, Prefixland").await.expect("read"), by_prefix);
    assert_eq!(places.resolve_area_by_id("mapbox", "place.prefix-b").await.expect("read"), by_prefix);

    // A cut that is not a whole component, a substring, or a wildcard is unknown, never a guess.
    for typed in [
        "Prefixville, Prefix State",
        "Prefixville, Prefix State B, Prefixl",
        "Prefixville, Prefix State B, Prefixland, Mars",
        "Prefixville, %",
        "Prefixvil%",
        "Prefixville, Prefix_State B",
        "State B",
    ] {
        assert_eq!(places.resolve_area(typed).await.expect("read"), AreaResolution::Unknown, "{typed:?}");
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn a_circle_admits_addresses_and_pois_and_never_a_city_centre() {
    let places = places().await;
    // A corner of the map no other test uses.
    let (lon, lat) = (-170.0, -60.0);
    let ctx = (("district.circle-county", "Circle County"), ("region.circle-state", "Circle State"));
    let address = save(&places, &feature_collection("address.circle-a", "address", lon, lat, ctx.0, ctx.1)).await;
    let poi = save(&places, &feature_collection("poi.circle-p", "poi", lon + 0.0001, lat, ctx.0, ctx.1)).await;
    let city = save(&places, &feature_collection("place.circle-c", "place", lon, lat, ctx.0, ctx.1)).await;
    let far = save(&places, &feature_collection("address.circle-far", "address", lon + 0.5, lat, ctx.0, ctx.1)).await;

    let inside = places.find_in_circle(lat, lon, 100.0).await.expect("circle");
    assert!(inside.contains(&address) && inside.contains(&poi), "address and poi inside 100 m: {inside:?}");
    assert!(!inside.contains(&city), "a city centroid cannot place anything inside a circle");
    assert!(!inside.contains(&far), "a place 40 km away is outside");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn migrate_creates_place_area_feature_index_and_is_idempotent() {
    #[allow(clippy::disallowed_methods, reason = "the integration test reads its disposable database address")]
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");

    Places::migrate(&pool).await.expect("first migrate");
    Places::migrate(&pool).await.expect("second migrate must be idempotent");

    let indexdef: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes \
          WHERE schemaname = 'places' \
            AND tablename = 'place_area' \
            AND indexname = 'place_area_feature_id_place_id_idx'",
    )
    .fetch_optional(&pool)
    .await
    .expect("pg_indexes query");
    let def = indexdef.expect("place_area_feature_id_place_id_idx must exist");
    assert!(def.contains("(feature_id, place_id)"), "unexpected indexdef: {def}");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL for a disposable PostgreSQL database"]
async fn resolve_ancestors_returns_ordered_ancestors_including_multi_county_cities() {
    let places = places().await;
    // Save two venues in the same city spanning two different counties (e.g., Austin across Travis & Williamson).
    let venue_a = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-97.74,30.26]},"properties":{"mapbox_id":"address.anc-1","feature_type":"address","name":"anc-1","context":{"place":{"mapbox_id":"place.anc-city","name":"Anc City"},"district":{"mapbox_id":"district.anc-county-a","name":"Anc County A"},"region":{"mapbox_id":"region.anc-state","name":"Anc State"},"country":{"mapbox_id":"country.anc-nation","name":"Anc Nation"}}}}]}"#;
    let venue_b = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-97.75,30.45]},"properties":{"mapbox_id":"address.anc-2","feature_type":"address","name":"anc-2","context":{"place":{"mapbox_id":"place.anc-city","name":"Anc City"},"district":{"mapbox_id":"district.anc-county-b","name":"Anc County B"},"region":{"mapbox_id":"region.anc-state","name":"Anc State"},"country":{"mapbox_id":"country.anc-nation","name":"Anc Nation"}}}}]}"#;
    save(&places, venue_a).await;
    save(&places, venue_b).await;

    let city = places
        .known_area("mapbox", "place.anc-city")
        .await
        .expect("known_area")
        .expect("city exists");
    assert_eq!(city.level, places::AreaLevel::City);
    assert_eq!(city.name, "Anc City");

    let city_ancestors = places
        .resolve_ancestors("mapbox", "place.anc-city")
        .await
        .expect("city ancestors");
    let ids: Vec<&str> = city_ancestors.iter().map(|a| a.feature_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "district.anc-county-a",
            "district.anc-county-b",
            "region.anc-state",
            "country.anc-nation",
        ]
    );

    let county_ancestors = places
        .resolve_ancestors("mapbox", "district.anc-county-a")
        .await
        .expect("county ancestors");
    let county_ids: Vec<&str> = county_ancestors.iter().map(|a| a.feature_id.as_str()).collect();
    assert_eq!(county_ids, vec!["region.anc-state", "country.anc-nation"]);

    let country_ancestors = places
        .resolve_ancestors("mapbox", "country.anc-nation")
        .await
        .expect("country ancestors");
    assert!(country_ancestors.is_empty());

    // Multi-hop transitive ancestry across separate saves:
    // Save 1 records only city -> district; Save 2 records district -> region -> country.
    let hop_a = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-122.41,37.77]},"properties":{"mapbox_id":"address.hop-1","feature_type":"address","name":"hop-1","context":{"place":{"mapbox_id":"place.hop-city","name":"Hop City"},"district":{"mapbox_id":"district.hop-county","name":"Hop County"}}}}]}"#;
    let hop_b = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[-122.42,37.78]},"properties":{"mapbox_id":"address.hop-2","feature_type":"address","name":"hop-2","context":{"district":{"mapbox_id":"district.hop-county","name":"Hop County"},"region":{"mapbox_id":"region.hop-state","name":"Hop State"},"country":{"mapbox_id":"country.hop-nation","name":"Hop Nation"}}}}]}"#;
    save(&places, hop_a).await;
    save(&places, hop_b).await;

    let hop_ancestors = places
        .resolve_ancestors("mapbox", "place.hop-city")
        .await
        .expect("transitive ancestors");
    let hop_ids: Vec<&str> = hop_ancestors.iter().map(|a| a.feature_id.as_str()).collect();
    assert_eq!(
        hop_ids,
        vec![
            "district.hop-county",
            "region.hop-state",
            "country.hop-nation",
        ]
    );
}
