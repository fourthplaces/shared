use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;
use sqlx::{PgConnection, PgPool};

use crate::candidate::{Area, AreaLevel, Candidate, Point, PointPrecision};
use crate::error::{SaveFailed, GetFailed, FindFailed};
use crate::place_id::PlaceId;

/// Canonical metadata for one stored geographic area in `places.known_area` (city-max granularity).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownArea {
    pub level: AreaLevel,
    pub provider: String,
    pub feature_id: String,
    pub name: String,
    pub qualified: String,
}

fn area_level_rank(level: AreaLevel) -> u8 {
    match level {
        AreaLevel::City => 0,
        AreaLevel::District => 1,
        AreaLevel::Region => 2,
        AreaLevel::Country => 3,
    }
}

/// A stored place as returned by `Places::get`.
#[derive(Debug)]
pub struct Place {
    pub id: PlaceId,
    pub provider: String,
    pub feature_id: String,
    pub label: String,
    /// The provider's own feature kind, e.g. `"place"`, `"address"`. Stored as the provider supplied it.
    pub kind: String,
    /// Provider-agnostic spatial granularity classified by the adapter at save time.
    pub precision: PointPrecision,
    /// GeoJSON order: longitude first.
    pub point: Point,
    /// Map identity areas recorded for this place (city, district, region, country).
    ///
    /// Empty when no area data has been recorded yet. Each level is recorded independently,
    /// so a later save that carries a previously-missing level adds it without disturbing others.
    pub areas: Vec<Area>,
}

impl Place {
    /// Typed administrative level when this stored place itself IS an administrative area
    /// (`City`, `District`, `Region`, or `Country`), independent of raw provider `kind` strings.
    pub fn own_area_level(&self) -> Option<AreaLevel> {
        self.areas
            .iter()
            .find(|a| a.feature_id == self.feature_id)
            .map(|a| a.level)
    }
}

/// Writes the areas of every candidate in `candidates` on the caller's transaction: one `known_area`
/// row per distinct area and, for a candidate paired with `Some(place_id)` (it was accepted), the
/// place's `place_area` row for each level.
///
/// Called from `save` (one accepted candidate), from `lookup` (every candidate of a paid response,
/// all `None`) and from `migrate` (every cached candidate, paired with its place when one was
/// accepted). Both inserts are ON CONFLICT DO NOTHING, so a replay changes nothing already recorded:
/// a name never changes once known, and a level absent from an earlier save is added without
/// disturbing the others. The caller owns the commit, so the areas land or vanish together with the
/// row (or cache entry) they came from.
///
/// Each insert waits on an open transaction holding the same key, so two transactions writing
/// overlapping new areas in opposite order would deadlock, and a lookup that dies that way loses a
/// cache entry that was already paid for. So every key of the batch is collected first and written
/// in one sorted order: all `known_area` keys by (provider, feature_id), then all `place_area` keys
/// by (place_id, level). When two candidates carry the same key, the first one seen supplies the
/// label, as the old row-by-row inserts did.
pub(crate) async fn write_candidate_areas(
    db: &mut sqlx::PgConnection,
    candidates: &[(&Candidate, Option<PlaceId>)],
) -> Result<(), SaveFailed> {
    // (provider, feature_id) -> (level, name, qualified)
    let mut known = BTreeMap::new();
    // (provider, child_feature_id, parent_feature_id)
    let mut parents = BTreeSet::new();
    // (place_id, level) -> (feature_id, label)
    let mut members = BTreeMap::new();
    for (c, place_id) in candidates {
        let areas = c.areas();
        for area in areas {
            known
                .entry((c.provider(), area.feature_id.as_str()))
                .or_insert_with(|| {
                    (area.level, area.label.as_str(), build_qualified_name(area, areas))
                });
            if let Some(id) = place_id {
                members
                    .entry((*id, area.level.as_str()))
                    .or_insert((area.feature_id.as_str(), area.label.as_str()));
            }
            let child_rank = area_level_rank(area.level);
            for parent in areas {
                if area_level_rank(parent.level) > child_rank
                    && area.feature_id != parent.feature_id
                {
                    parents.insert((
                        c.provider(),
                        area.feature_id.as_str(),
                        parent.feature_id.as_str(),
                    ));
                }
            }
        }
    }

    // Enforce single-canonical-provider per database on EVERY write path (`save`, `lookup`, and
    // `migrate` backfill) under the caller's `area_membership_order` lock.
    let mut batch_provider: Option<&str> = None;
    for &(provider, _) in known.keys() {
        match batch_provider {
            None => batch_provider = Some(provider),
            Some(first) if first == provider => {}
            Some(first) => {
                return Err(SaveFailed(sqlx::Error::Protocol(format!(
                    "places single-provider invariant violated: batch mixes providers {first:?} and {provider:?}"
                ))));
            }
        }
    }
    if let Some(provider) = batch_provider {
        let other_provider: Option<String> = sqlx::query_scalar(
            "SELECT provider FROM ( \
                 (SELECT provider FROM places.known_area WHERE provider < $1 LIMIT 1) \
                 UNION ALL \
                 (SELECT provider FROM places.known_area WHERE provider > $1 LIMIT 1) \
             ) _other LIMIT 1",
        )
        .bind(provider)
        .fetch_optional(&mut *db)
        .await
        .map_err(SaveFailed)?;
        if let Some(existing) = other_provider {
            return Err(SaveFailed(sqlx::Error::Protocol(format!(
                "places single-provider invariant violated: store holds known_area rows for {existing:?}, cannot write {provider:?}"
            ))));
        }
    }

    for ((provider, feature_id), (level, name, qualified)) in known {
        sqlx::query(
            "INSERT INTO places.known_area (provider, feature_id, level, name, qualified) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (provider, feature_id) DO NOTHING",
        )
        .bind(provider)
        .bind(feature_id)
        .bind(level.as_str())
        .bind(name)
        .bind(qualified)
        .execute(&mut *db)
        .await
        .map_err(SaveFailed)?;
    }

    for (provider, child_feature_id, parent_feature_id) in parents {
        sqlx::query(
            "INSERT INTO places.known_area_parent (provider, child_feature_id, parent_feature_id) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (provider, child_feature_id, parent_feature_id) DO NOTHING",
        )
        .bind(provider)
        .bind(child_feature_id)
        .bind(parent_feature_id)
        .execute(&mut *db)
        .await
        .map_err(SaveFailed)?;
    }

    for ((id, level), (feature_id, label)) in members {
        sqlx::query(
            "INSERT INTO places.place_area (place_id, level, feature_id, label) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (place_id, level) DO NOTHING",
        )
        .bind(id)
        .bind(level)
        .bind(feature_id)
        .bind(label)
        .execute(&mut *db)
        .await
        .map_err(SaveFailed)?;
    }
    Ok(())
}

/// Fixed namespace for deterministic `PlaceId`s across instances (`UUIDv5(provider, feature_id)`).
/// Never change this value: existing databases and replicas rely on the same `(provider, feature_id)`
/// always hashing to the same `PlaceId`.
const PLACE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x7c9e_6679_7425_40de_944b_e07f_c1f9_0ae7);

/// Computes the canonical `PlaceId` for a `(provider, feature_id)` pair.
pub(crate) fn deterministic_place_id(provider: &str, feature_id: &str) -> Uuid {
    let mut key = Vec::with_capacity(provider.len() + 1 + feature_id.len());
    key.extend_from_slice(provider.as_bytes());
    key.push(0);
    key.extend_from_slice(feature_id.as_bytes());
    Uuid::new_v5(&PLACE_ID_NAMESPACE, &key)
}

/// Inserts the candidate and its context areas atomically, then returns the stable id.
///
/// Two calls for the same (provider, feature_id) return the same id. Each area level is
/// inserted independently; a level already present is left unchanged (ON CONFLICT DO NOTHING),
/// and a level absent from prior saves is added. Replay is therefore safe and additive.
///
/// Also writes `known_area` rows for each area in the candidate (including country), so the
/// name index grows with every accepted place response regardless of which candidate was chosen.
pub(crate) async fn save(pool: &PgPool, c: &Candidate) -> Result<PlaceId, SaveFailed> {
    let new_id = deterministic_place_id(c.provider(), c.feature_id());
    let mut tx = pool.begin().await.map_err(SaveFailed)?;

    // Canonical lock order shared with `lookup`: lock `area_membership_order` BEFORE any write to
    // `place`, `known_area`, or `place_area` so concurrent `save` and `lookup` transactions never
    // deadlock (`40P01`) via the `bump_area_membership_seq` AFTER INSERT triggers (migration 0005).
    sqlx::query("SELECT 1 FROM places.area_membership_order WHERE only_row FOR UPDATE")
        .execute(&mut *tx)
        .await
        .map_err(SaveFailed)?;

    sqlx::query(
        "INSERT INTO places.place (id, provider, feature_id, label, kind, precision, longitude, latitude) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (provider, feature_id) DO NOTHING",
    )
    .bind(new_id)
    .bind(c.provider())
    .bind(c.feature_id())
    .bind(c.label())
    .bind(c.kind())
    .bind(c.precision().as_str())
    .bind(c.point().longitude)
    .bind(c.point().latitude)
    .execute(&mut *tx)
    .await
    .map_err(SaveFailed)?;

    let id: PlaceId = sqlx::query_scalar(
        "SELECT id FROM places.place WHERE provider = $1 AND feature_id = $2",
    )
    .bind(c.provider())
    .bind(c.feature_id())
    .fetch_one(&mut *tx)
    .await
    .map_err(SaveFailed)?;

    write_candidate_areas(&mut tx, &[(c, Some(id))]).await?;

    tx.commit().await.map_err(SaveFailed)?;
    Ok(id)
}

/// Reads one stored place by its id, including any recorded context areas.
pub(crate) async fn get(pool: &PgPool, id: PlaceId) -> Result<Place, GetFailed> {
    let (id, provider, feature_id, label, kind, precision_str, longitude, latitude):
        (PlaceId, String, String, String, String, String, f64, f64) = sqlx::query_as(
        "SELECT id, provider, feature_id, label, kind, precision, longitude, latitude \
         FROM places.place WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(GetFailed)?;

    let precision = PointPrecision::parse(&precision_str)
        .ok_or_else(|| GetFailed(sqlx::Error::ColumnDecode {
            index: "precision".into(),
            source: format!("unrecognised place precision: {precision_str:?}").into(),
        }))?;

    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT level, feature_id, label FROM places.place_area \
         WHERE place_id = $1 ORDER BY level",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(GetFailed)?;

    let mut areas = Vec::with_capacity(rows.len());
    for (level_str, area_feature_id, area_label) in rows {
        // The schema CHECK constraint enforces known level values, so an unrecognised string
        // here means data was written outside the schema contract — fail loudly.
        let level = AreaLevel::from_str(&level_str)
            .ok_or_else(|| GetFailed(sqlx::Error::ColumnDecode {
                index: "level".into(),
                source: format!("unrecognised area level: {level_str:?}").into(),
            }))?;
        areas.push(Area { level, feature_id: area_feature_id, label: area_label });
    }

    Ok(Place {
        id,
        provider,
        feature_id,
        label,
        kind,
        precision,
        point: Point { longitude, latitude },
        areas,
    })
}

/// The result of an area name or identity lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AreaResolution {
    /// No stored area uses this name (exact or qualified).
    Unknown,
    /// More than one distinct provider feature has this name, making the area ambiguous.
    Ambiguous,
    /// Exactly one area matches. `canonical_name` is the fully qualified name
    /// (e.g. "Minnesota, United States"). `provider` and `feature_id` are the provider's own
    /// identity for the area: the same pair names it in every database, unlike `place_ids`, which
    /// are minted per database. `place_ids` are all stored places in that area:
    /// places whose context area is this feature AND the place itself when it is a saved venue.
    Found {
        canonical_name: String,
        provider: String,
        feature_id: String,
        place_ids: Vec<PlaceId>,
    },
}

/// Resolves an area name to the set of stored places in that area.
///
/// Matches `name` case-insensitively against `name` and `qualified` in `known_area`, and also
/// against any leading run of whole components of `qualified`: "Marin County, California" reads
/// the area stored as "Marin County, California, United States". Components are the provider's own
/// comma-separated labels, so a partial word ("Marin County, Calif") matches nothing.
/// Multiple distinct `(provider, feature_id)` pairs → Ambiguous. Zero → Unknown.
/// One → returns all PlaceIds via UNION of:
///   - places whose `place_area.feature_id` matches, filtered to the same provider via `place`
///   - the area itself when saved as a venue (e.g. Marin County chosen in a geocode response)
pub(crate) async fn resolve_area(pool: &PgPool, name: &str) -> Result<AreaResolution, FindFailed> {
    // Case-insensitive; DISTINCT guards against duplicate rows with identical identity.
    // The prefix arm is `starts_with` on `name || ', '`, never LIKE: the typed words are data, so
    // `%` and `_` are ordinary characters, and the ", " makes the cut fall on a component border.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT provider, feature_id, qualified \
         FROM places.known_area \
         WHERE lower(name) = lower($1) \
            OR lower(qualified) = lower($1) \
            OR starts_with(lower(qualified), lower($1) || ', ')",
    )
    .bind(name)
    .fetch_all(pool)
    .await?;

    match rows.as_slice() {
        [] => Ok(AreaResolution::Unknown),
        // Two distinct (provider, feature_id) identities sharing the same name → ambiguous.
        [_, _, ..] => Ok(AreaResolution::Ambiguous),
        [(provider, feature_id, qualified)] => found(pool, provider, feature_id, qualified).await,
    }
}

/// Resolves one provider feature by its stable identity to the same `Found` a name would give.
///
/// The members come from the same query as `resolve_area`, so a selection saved as
/// (provider, feature_id) in another database reads exactly what a typed name reads here.
/// A pair no stored response ever carried is `Unknown`; this never returns `Ambiguous`, because
/// `(provider, feature_id)` is the table's primary key.
pub(crate) async fn resolve_area_by_id(
    pool: &PgPool,
    provider: &str,
    feature_id: &str,
) -> Result<AreaResolution, FindFailed> {
    let mut conn = pool.acquire().await?;
    resolve_area_by_id_on(&mut conn, provider, feature_id).await
}

pub(crate) async fn resolve_area_by_id_on(
    on: &mut PgConnection,
    provider: &str,
    feature_id: &str,
) -> Result<AreaResolution, FindFailed> {
    let qualified: Option<String> = sqlx::query_scalar(
        "SELECT qualified FROM places.known_area WHERE provider = $1 AND feature_id = $2",
    )
    .bind(provider)
    .bind(feature_id)
    .fetch_optional(&mut *on)
    .await?;
    match qualified {
        None => Ok(AreaResolution::Unknown),
        Some(qualified) => found_on(on, provider, feature_id, &qualified).await,
    }
}

pub(crate) async fn known_area(
    pool: &PgPool,
    provider: &str,
    feature_id: &str,
) -> Result<Option<KnownArea>, FindFailed> {
    let mut conn = pool.acquire().await?;
    known_area_on(&mut conn, provider, feature_id).await
}

pub(crate) async fn known_area_on(
    on: &mut PgConnection,
    provider: &str,
    feature_id: &str,
) -> Result<Option<KnownArea>, FindFailed> {
    let row: Option<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT level, provider, feature_id, name, qualified \
         FROM places.known_area \
         WHERE provider = $1 AND feature_id = $2",
    )
    .bind(provider)
    .bind(feature_id)
    .fetch_optional(&mut *on)
    .await?;
    let Some((level_str, provider, feature_id, name, qualified)) = row else {
        return Ok(None);
    };
    let level = AreaLevel::from_str(&level_str).ok_or_else(|| {
        FindFailed(sqlx::Error::ColumnDecode {
            index: "level".into(),
            source: format!("unrecognised area level: {level_str:?}").into(),
        })
    })?;
    Ok(Some(KnownArea {
        level,
        provider,
        feature_id,
        name,
        qualified,
    }))
}

pub(crate) async fn resolve_ancestors(
    pool: &PgPool,
    provider: &str,
    feature_id: &str,
) -> Result<Vec<KnownArea>, FindFailed> {
    let mut conn = pool.acquire().await?;
    resolve_ancestors_on(&mut conn, provider, feature_id).await
}

pub(crate) async fn resolve_ancestors_on(
    on: &mut PgConnection,
    provider: &str,
    feature_id: &str,
) -> Result<Vec<KnownArea>, FindFailed> {
    let rows: Vec<(String, String, String, String, String, i32)> = sqlx::query_as(
        "WITH RECURSIVE anc(feature_id, depth, path) AS ( \
             SELECT rel.parent_feature_id, 1, ARRAY[$2::text, rel.parent_feature_id] \
               FROM places.known_area_parent rel \
              WHERE rel.provider = $1 \
                AND rel.child_feature_id = $2 \
             UNION ALL \
             SELECT rel.parent_feature_id, a.depth + 1, a.path || rel.parent_feature_id \
               FROM anc a \
               JOIN places.known_area_parent rel \
                 ON rel.provider = $1 \
                AND rel.child_feature_id = a.feature_id \
              WHERE a.depth < 4 \
                AND NOT (rel.parent_feature_id = ANY(a.path)) \
         ) \
         SELECT DISTINCT kp.level, kp.provider, kp.feature_id, kp.name, kp.qualified, \
                CASE kp.level \
                    WHEN 'city' THEN 0 \
                    WHEN 'district' THEN 1 \
                    WHEN 'region' THEN 2 \
                    WHEN 'country' THEN 3 \
                    ELSE 4 \
                END AS level_rank \
           FROM anc a \
           JOIN places.known_area kp \
             ON kp.provider = $1 \
            AND kp.feature_id = a.feature_id \
          ORDER BY level_rank, kp.feature_id",
    )
    .bind(provider)
    .bind(feature_id)
    .fetch_all(&mut *on)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (level_str, provider, feature_id, name, qualified, _rank) in rows {
        let level = AreaLevel::from_str(&level_str).ok_or_else(|| {
            FindFailed(sqlx::Error::ColumnDecode {
                index: "level".into(),
                source: format!("unrecognised area level: {level_str:?}").into(),
            })
        })?;
        out.push(KnownArea {
            level,
            provider,
            feature_id,
            name,
            qualified,
        });
    }
    Ok(out)
}

/// The one place the members of a known area are read.
async fn found(
    pool: &PgPool,
    provider: &str,
    feature_id: &str,
    qualified: &str,
) -> Result<AreaResolution, FindFailed> {
    let mut conn = pool.acquire().await?;
    found_on(&mut conn, provider, feature_id, qualified).await
}

async fn found_on(
    on: &mut PgConnection,
    provider: &str,
    feature_id: &str,
    qualified: &str,
) -> Result<AreaResolution, FindFailed> {
    // UNION: places contained in this area (via place_area, filtered by provider through place)
    // plus the area itself when it was accepted as a venue.
    let place_ids: Vec<PlaceId> = sqlx::query_scalar(
        "SELECT pa.place_id FROM places.place_area pa \
           JOIN places.place p ON p.id = pa.place_id AND p.provider = $2 \
           WHERE pa.feature_id = $1 \
         UNION \
         SELECT id FROM places.place WHERE provider = $2 AND feature_id = $1",
    )
    .bind(feature_id)
    .bind(provider)
    .fetch_all(&mut *on)
    .await?;

    Ok(AreaResolution::Found {
        canonical_name: qualified.to_owned(),
        provider: provider.to_owned(),
        feature_id: feature_id.to_owned(),
        place_ids,
    })
}

/// Finds precise venue places (address or POI kinds only) within `radius_meters` of (`lat`, `lon`)
/// using the Haversine formula. Coarse containers (cities, counties, regions) and unknown kinds
/// are excluded because only venue-precision points can establish circle membership.
///
/// The asin argument is clamped to 1.0 so floating-point rounding at antipodal distances
/// (where the theoretical argument is exactly 1.0) cannot produce a domain error.
pub(crate) async fn find_in_circle(
    pool: &PgPool,
    lat: f64,
    lon: f64,
    radius_meters: f64,
) -> Result<Vec<PlaceId>, FindFailed> {
    let mut conn = pool.acquire().await?;
    find_in_circle_on(&mut conn, lat, lon, radius_meters).await
}

pub(crate) async fn find_in_circle_on(
    on: &mut PgConnection,
    lat: f64,
    lon: f64,
    radius_meters: f64,
) -> Result<Vec<PlaceId>, FindFailed> {
    if !lat.is_finite() || !lon.is_finite() || !radius_meters.is_finite() || radius_meters < 0.0 {
        return Ok(Vec::new());
    }
    // Conservative spherical latitude band (with ~11 cm degree pad) so Postgres can range-scan
    // `place_precision_lat_lon_idx (precision, latitude, longitude)` before evaluating Haversine.
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let delta_lat = (radius_meters / EARTH_RADIUS_M).to_degrees() + 1e-6;
    let min_lat = (lat - delta_lat).max(-90.0);
    let max_lat = (lat + delta_lat).min(90.0);

    let ids: Vec<PlaceId> = sqlx::query_scalar(
        "SELECT id FROM places.place \
         WHERE precision = $1 \
         AND latitude >= $5 \
         AND latitude <= $6 \
         AND (6371000.0 * 2.0 * asin(LEAST(1.0, sqrt( \
             power(sin(radians((latitude  - $2) / 2.0)), 2) + \
             cos(radians($2)) * cos(radians(latitude)) * \
             power(sin(radians((longitude - $3) / 2.0)), 2) \
         )))) <= $4",
    )
    .bind(PointPrecision::ExactVenue.as_str())
    .bind(lat)
    .bind(lon)
    .bind(radius_meters)
    .bind(min_lat)
    .bind(max_lat)
    .fetch_all(&mut *on)
    .await?;
    Ok(ids)
}

/// Reads the area membership sequence: the number of transactions that have mutated area
/// identity, membership or circle-resolution data since the counter was installed.
/// Zero for a store that has had no mutation since migration 0005 ran.
pub(crate) async fn area_membership_seq(pool: &PgPool) -> Result<u64, crate::error::SeqReadFailed> {
    use crate::error::SeqReadFailed;
    let val: i64 = sqlx::query_scalar("SELECT last FROM places.area_membership_order")
        .fetch_one(pool)
        .await
        .map_err(SeqReadFailed::Db)?;
    u64::try_from(val).map_err(|_negative| SeqReadFailed::Corrupt)
}

/// Builds the fully qualified name for an area given the other areas from the same provider
/// response. The qualified name scopes the area by its parent levels so that "Minnesota" and
/// "Minnesota, United States" both resolve to the same canonical feature.
fn build_qualified_name(area: &Area, all_areas: &[Area]) -> String {
    let country = all_areas.iter().find(|a| a.level == AreaLevel::Country).map(|a| a.label.as_str());
    let region  = all_areas.iter().find(|a| a.level == AreaLevel::Region).map(|a| a.label.as_str());
    match area.level {
        AreaLevel::Country => area.label.clone(),
        AreaLevel::Region => match country {
            Some(c) => format!("{}, {}", area.label, c),
            None => area.label.clone(),
        },
        AreaLevel::City | AreaLevel::District => match (region, country) {
            (Some(r), Some(c)) => format!("{}, {}, {}", area.label, r, c),
            (Some(r), None)    => format!("{}, {}", area.label, r),
            (None,    Some(c)) => format!("{}, {}", area.label, c),
            (None,    None)    => area.label.clone(),
        },
    }
}
