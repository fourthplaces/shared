//! places: one row per (provider, feature_id), shared across workspaces.
//!
//! ```text
//! // Store and retrieve: caller parses the provider response and picks a candidate.
//! let places = Places::new(pool.clone());
//!
//! let candidates: Vec<Candidate> = places::mapbox::parse(&body)?;
//!
//! // caller picks by their own evidence
//! let candidate = candidates.into_iter()
//!     .find(|c| c.feature_id() == known_feature_id)
//!     .ok_or(NoMatch)?;
//!
//! let place_id: PlaceId = places.save(&candidate).await?;
//! let place: Place = places.get(place_id).await?;
//!
//! // Area resolution: find stored places in a named area.
//! match places.resolve_area("Minnesota").await? {
//!     AreaResolution::Unknown   => { /* no area with that name */ }
//!     AreaResolution::Ambiguous => { /* multiple distinct areas share the name */ }
//!     AreaResolution::Found { canonical_name, provider, feature_id, place_ids } => {
//!         // canonical_name = "Minnesota, United States"
//!         // (provider, feature_id) = the area's identity in every database
//!         // place_ids = all stored places in Minnesota
//!     }
//! }
//!
//! // The same read from a saved identity, with no name involved.
//! let held = places.resolve_area_by_id("mapbox", "region.123").await?;
//!
//! // Circle: saved address/POI places within a radius (coarse containers excluded).
//! let nearby: Vec<PlaceId> = places.find_in_circle(37.76, -122.44, 500.0).await?;
//! ```

mod bbox;
mod error;
mod place_id;
mod candidate;
mod store;
mod lookup;

pub mod mapbox;
pub mod pelias;

pub use bbox::{
    append_bbox_place_ids_to, append_place_is_fine_to, append_place_own_area_level_to,
    append_places_with_areas_to, BoundingBox, InvalidBoundingBox, PlaceAreaRef, PlacePrecision,
};
pub use error::{SaveFailed, GetFailed, MigrateFailed, LookupFailed, FindFailed, SeqReadFailed};
pub use lookup::LookedUp;
pub use place_id::PlaceId;
pub use candidate::{Area, AreaLevel, Candidate, Point, PointPrecision};
pub use store::{AreaResolution, KnownArea, Place};

use sqlx::{PgConnection, PgPool};

const CHANGE_CHANNEL: &str = "places_change";

/// Registers this Postgres listener for change notifications emitted whenever `places` commits
/// mutations to places, known areas, or area memberships. The channel name stays private inside
/// `places`.
pub async fn listen_for_changes_on(
    listener: &mut sqlx::postgres::PgListener,
) -> Result<(), sqlx::Error> {
    listener.listen(CHANGE_CHANNEL).await
}

/// Mapbox geocoding configuration for `Places::lookup`.
#[derive(Clone)]
pub struct Config {
    /// Base URL for the Mapbox API. Production: `https://api.mapbox.com`.
    /// Loopback replay: `http://localhost:PORT`. Never logged.
    pub base_url: String,
    /// Mapbox access token. Stripped from error messages and never logged.
    pub token: String,
}

/// Billing & authentication mode for [`PeliasConfig`]. Makes metered vs. unmetered deployments
/// explicit so a hosted API key can never silently bypass budget accounting.
#[derive(Clone)]
pub enum PeliasBilling {
    /// Self-hosted or private deployment with `$0` marginal cost per lookup (still honors
    /// `spend.cancelled()`).
    Unmetered {
        /// Optional internal API key stripped from cache keys and error messages.
        api_key: Option<String>,
    },
    /// Metered hosted Pelias deployment (e.g. Geocode Earth) reserving `price` per cache miss.
    Metered {
        /// Optional API key stripped from cache keys and error messages.
        api_key: Option<String>,
        /// Per-call metered price reserved through `budget::Spend`.
        price: budget::Price,
    },
}

/// Pelias / Who's On First geocoding configuration (compatible with both self-hosted Pelias at
/// `$0.0000`/call and managed Geocode Earth with permanent caching).
#[derive(Clone)]
pub struct PeliasConfig {
    /// Base URL for the Pelias `/v1/search` API (e.g. `https://api.geocode.earth` or
    /// `http://pelias:4000`). Never logged.
    pub base_url: String,
    /// Explicit billing and authentication mode (`Unmetered` vs `Metered`).
    pub billing: PeliasBilling,
}

impl PeliasConfig {
    /// Self-hosted Pelias deployment (`$0` marginal cost, no API key).
    pub fn self_hosted(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            billing: PeliasBilling::Unmetered { api_key: None },
        }
    }

    /// Managed Geocode Earth (Pelias) deployment with explicit metered per-call price.
    pub fn geocode_earth(api_key: impl Into<String>, price: budget::Price) -> Self {
        Self {
            base_url: "https://api.geocode.earth".to_owned(),
            billing: PeliasBilling::Metered {
                api_key: Some(api_key.into()),
                price,
            },
        }
    }
}

/// Provider configuration accepted by [`Places::with_provider`].
///
/// Each database enforces one canonical geocoding provider in `places.known_area` so area names
/// stay unambiguous under a single `(provider, feature_id)` hierarchy.
#[derive(Clone)]
pub enum ProviderConfig {
    Mapbox(Config),
    Pelias(PeliasConfig),
}

impl From<Config> for ProviderConfig {
    fn from(cfg: Config) -> Self {
        Self::Mapbox(cfg)
    }
}

impl From<PeliasConfig> for ProviderConfig {
    fn from(cfg: PeliasConfig) -> Self {
        Self::Pelias(cfg)
    }
}

/// Stores and retrieves shared geographic places.
#[derive(Clone)]
pub struct Places {
    pool: PgPool,
    lookup: Option<lookup::LookupHandle>,
}

impl Places {
    /// Creates a `Places` that can store and retrieve places but cannot make geocode calls.
    /// Use `Places::with_lookup`, `Places::with_pelias`, or `Places::with_provider` to enable `lookup`.
    pub fn new(pool: PgPool) -> Self {
        Self { pool, lookup: None }
    }

    /// Creates a `Places` with Mapbox geocoding enabled.
    pub fn with_lookup(pool: PgPool, config: Config) -> Self {
        let handle = lookup::LookupHandle::new_mapbox(&pool, config.base_url, config.token);
        Self { pool, lookup: Some(handle) }
    }

    /// Creates a `Places` with Pelias / Who's On First geocoding enabled.
    pub fn with_pelias(pool: PgPool, config: PeliasConfig) -> Self {
        let (api_key, price) = match config.billing {
            PeliasBilling::Unmetered { api_key } => (api_key, None),
            PeliasBilling::Metered { api_key, price } => (api_key, Some(price)),
        };
        let handle = lookup::LookupHandle::new_pelias(&pool, config.base_url, api_key, price);
        Self { pool, lookup: Some(handle) }
    }

    /// Creates a `Places` with the selected geocoding provider enabled.
    pub fn with_provider(pool: PgPool, config: impl Into<ProviderConfig>) -> Self {
        match config.into() {
            ProviderConfig::Mapbox(cfg) => Self::with_lookup(pool, cfg),
            ProviderConfig::Pelias(cfg) => Self::with_pelias(pool, cfg),
        }
    }

    /// Creates schema `places` and its tables if they do not exist. Safe to call on every start and from concurrent processes.
    ///
    /// When `known_area` is newly created (first upgrade from a pre-area schema), all cached
    /// geocode responses in `lookup_cache` are replayed through `mapbox::parse` and their context
    /// areas are written to `known_area` and `place_area` (for previously accepted places only),
    /// all within the same transaction. Any cached body that cannot be parsed fails the migration
    /// loudly rather than being silently skipped, because corrupt data must be surfaced.
    pub async fn migrate(pool: &PgPool) -> Result<(), MigrateFailed> {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('places.migrate'))")
            .execute(&mut *tx)
            .await?;
        // organ-check OC-6 reads the SQL path from this reference.
        sqlx::raw_sql(include_str!("../migrations/0001_places.sql"))
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(include_str!("../migrations/0002_lookup_cache.sql"))
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(include_str!("../migrations/0003_place_areas.sql"))
            .execute(&mut *tx)
            .await?;

        // Check BEFORE creating known_area: if the table already exists, backfill already ran.
        let known_area_existed: bool = sqlx::query_scalar(
            "SELECT to_regclass('places.known_area') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;

        sqlx::raw_sql(include_str!("../migrations/0004_known_areas.sql"))
            .execute(&mut *tx)
            .await?;

        // Guard 0005 so restarts and rolling deploys never re-run DROP/CREATE TRIGGER
        // (which takes AccessExclusiveLock on places.place / known_area / place_area and can
        // deadlock against concurrent `save`/`lookup` transactions).
        let seq_ready: bool = sqlx::query_scalar(
            "SELECT to_regclass('places.area_membership_order') IS NOT NULL \
             AND EXISTS (SELECT 1 FROM pg_trigger \
                         WHERE tgname = 'place_area_membership_seq_truncate' \
                           AND tgrelid = 'places.place_area'::regclass)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !seq_ready {
            sqlx::raw_sql(include_str!("../migrations/0005_area_membership_seq.sql"))
                .execute(&mut *tx)
                .await?;
        }

        sqlx::raw_sql(include_str!("../migrations/0006_place_precision.sql"))
            .execute(&mut *tx)
            .await?;

        let coords_idx_ready: bool = sqlx::query_scalar(
            "SELECT to_regclass('places.place_precision_lat_lon_idx') IS NOT NULL \
             AND to_regclass('places.place_lat_lon_idx') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !coords_idx_ready {
            sqlx::raw_sql(include_str!("../migrations/0007_place_coords_idx.sql"))
                .execute(&mut *tx)
                .await?;
        }

        let area_feature_idx_ready: bool = sqlx::query_scalar(
            "SELECT to_regclass('places.place_area_feature_id_place_id_idx') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !area_feature_idx_ready {
            sqlx::raw_sql(include_str!("../migrations/0008_place_area_feature_idx.sql"))
                .execute(&mut *tx)
                .await?;
        }

        let notify_ready: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_trigger \
                            WHERE tgname = 'area_membership_order_notify' \
                              AND tgrelid = 'places.area_membership_order'::regclass)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !notify_ready {
            sqlx::raw_sql(include_str!("../migrations/0009_places_notify.sql"))
                .execute(&mut *tx)
                .await?;
        }

        let area_parent_ready: bool = sqlx::query_scalar(
            "SELECT to_regclass('places.known_area_parent') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !area_parent_ready {
            sqlx::raw_sql(include_str!("../migrations/0010_known_area_parent.sql"))
                .execute(&mut *tx)
                .await?;
        }

        // One-time backfill: replay every cached geocode response into `known_area` and
        // `known_area_parent` whenever either table is freshly created (so upgrading an
        // existing DB that already had `known_area` also populates `known_area_parent` for
        // lookup_cache-only areas). Re-starts with both tables ready skip the replay.
        if !known_area_existed || !area_parent_ready {
            let cache_rows: Vec<(String, String)> =
                sqlx::query_as("SELECT key, body FROM places.lookup_cache ORDER BY key")
                    .fetch_all(&mut *tx)
                    .await?;

            let mut cached = Vec::new();
            for (key, body) in cache_rows {
                let candidates = lookup::parse_cached_body(&key, &body)
                    .map_err(|error| MigrateFailed::CacheParse { key: key.clone(), error })?;
                cached.extend(candidates);
            }

            let mut replay = Vec::with_capacity(cached.len());
            for c in &cached {
                // The accepted PlaceId for this candidate, if any.
                let place_id: Option<PlaceId> = sqlx::query_scalar(
                    "SELECT id FROM places.place WHERE provider = $1 AND feature_id = $2",
                )
                .bind(c.provider())
                .bind(c.feature_id())
                .fetch_optional(&mut *tx)
                .await?;
                replay.push((c, place_id));
            }

            // One batch for the whole backfill, so its keys are written in one sorted order.
            store::write_candidate_areas(&mut tx, &replay)
                .await
                .map_err(|e| MigrateFailed::Db(e.0))?;
        }

        tx.commit().await?;
        Ok(())
    }

    /// Stores the candidate and its context areas if new, then returns the stable `PlaceId`.
    /// Two calls for the same provider feature return the same id regardless of order or concurrency.
    /// Also records all area levels in `known_area` and `place_area` for name resolution.
    pub async fn save(&self, candidate: &Candidate) -> Result<PlaceId, SaveFailed> {
        store::save(&self.pool, candidate).await
    }

    /// Returns the stored place for `id`, including any recorded context areas. Returns `GetFailed` if no row exists.
    pub async fn get(&self, id: PlaceId) -> Result<Place, GetFailed> {
        store::get(&self.pool, id).await
    }

    /// Looks up `text` via Mapbox forward geocoding, caching the response in Postgres.
    ///
    /// A cache hit costs nothing. On a miss, Places asks `spend` to fund one permanent request.
    /// Concurrent callers sharing a `Places` handle (including clones) coalesce behind one
    /// in-process request and reuse the first successful response, including an empty list.
    ///
    /// Returns `LookupFailed::NotConfigured` when `Places` was created with `Places::new`.
    pub async fn lookup(
        &self,
        text: &str,
        spend: &budget::Spend,
    ) -> Result<LookedUp, LookupFailed> {
        let Some(handle) = &self.lookup else {
            return Err(LookupFailed::NotConfigured);
        };
        lookup::lookup(handle, text, spend).await
    }

    /// Resolves an area name to the stored places in that area.
    ///
    /// Matches `name` case-insensitively against both the short and qualified name in `known_area`
    /// (e.g. "Minnesota" and "minnesota, united states" both match). Never uses substring matching. Returns:
    ///
    /// - `AreaResolution::Unknown` — no stored area has this name.
    /// - `AreaResolution::Ambiguous` — multiple distinct provider features share the name.
    /// - `AreaResolution::Found` — one area; `place_ids` are places in it and the area itself
    ///   when it was saved as a venue (e.g. Marin County chosen in a geocode response).
    pub async fn resolve_area(&self, name: &str) -> Result<AreaResolution, FindFailed> {
        store::resolve_area(&self.pool, name).await
    }

    /// Resolves an area by the provider's stable `(provider, feature_id)` to the same members
    /// `resolve_area` reads for its name. Returns `Unknown` for an identity no stored response carried.
    pub async fn resolve_area_by_id(
        &self,
        provider: &str,
        feature_id: &str,
    ) -> Result<AreaResolution, FindFailed> {
        store::resolve_area_by_id(&self.pool, provider, feature_id).await
    }

    /// Snapshot variant of [`Self::resolve_area_by_id`] executing on the caller's Postgres
    /// connection (`locks = "none"`). Associated function (no handle pool) because it reads
    /// exclusively from `on`'s database.
    pub async fn resolve_area_by_id_on(
        on: &mut PgConnection,
        provider: &str,
        feature_id: &str,
    ) -> Result<AreaResolution, FindFailed> {
        store::resolve_area_by_id_on(on, provider, feature_id).await
    }

    /// Reads the canonical `KnownArea` metadata (level, name, qualified name) for one stored
    /// `(provider, feature_id)` area, or `None` when unknown.
    pub async fn known_area(
        &self,
        provider: &str,
        feature_id: &str,
    ) -> Result<Option<KnownArea>, FindFailed> {
        store::known_area(&self.pool, provider, feature_id).await
    }

    /// Snapshot variant of [`Self::known_area`] executing on the caller's Postgres connection.
    pub async fn known_area_on(
        on: &mut PgConnection,
        provider: &str,
        feature_id: &str,
    ) -> Result<Option<KnownArea>, FindFailed> {
        store::known_area_on(on, provider, feature_id).await
    }

    /// Resolves all coarser ancestor areas containing `(provider, feature_id)` ordered from finest
    /// to coarsest (`district`, `region`, `country`), excluding `(provider, feature_id)` itself.
    /// Supports multi-county cities cleanly via the `places.known_area_parent` join table.
    pub async fn resolve_ancestors(
        &self,
        provider: &str,
        feature_id: &str,
    ) -> Result<Vec<KnownArea>, FindFailed> {
        store::resolve_ancestors(&self.pool, provider, feature_id).await
    }

    /// Snapshot variant of [`Self::resolve_ancestors`] executing on the caller's Postgres connection.
    pub async fn resolve_ancestors_on(
        on: &mut PgConnection,
        provider: &str,
        feature_id: &str,
    ) -> Result<Vec<KnownArea>, FindFailed> {
        store::resolve_ancestors_on(on, provider, feature_id).await
    }

    /// The area membership sequence: how many transactions have mutated area identity,
    /// membership or circle-resolution data since the counter was installed (migration 0005).
    /// Zero for a store that has had no mutation since the migration ran.
    pub async fn area_membership_seq(&self) -> Result<u64, SeqReadFailed> {
        store::area_membership_seq(&self.pool).await
    }

    /// Finds precise venue places within `radius_meters` of (`lat`, `lon`).
    ///
    /// Only address and POI kinds qualify. Coarse containers (cities, counties, regions) and
    /// unknown kinds are excluded: only a venue-precision point can establish circle membership.
    pub async fn find_in_circle(
        &self,
        lat: f64,
        lon: f64,
        radius_meters: f64,
    ) -> Result<Vec<PlaceId>, FindFailed> {
        store::find_in_circle(&self.pool, lat, lon, radius_meters).await
    }

    /// Snapshot variant of [`Self::find_in_circle`] executing on the caller's Postgres connection
    /// (`locks = "none"`). Associated function (no handle pool) because it reads exclusively from
    /// `on`'s database.
    pub async fn find_in_circle_on(
        on: &mut PgConnection,
        lat: f64,
        lon: f64,
        radius_meters: f64,
    ) -> Result<Vec<PlaceId>, FindFailed> {
        store::find_in_circle_on(on, lat, lon, radius_meters).await
    }
}
