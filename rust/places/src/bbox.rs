//! Geographic bounding boxes (`BoundingBox`) and feature precision tiers (`PlacePrecision`),
//! plus SQL query-builder seams that push bounding-box and place-detail predicates directly onto
//! `places.place` / `places.place_area` without leaking table names across crate boundaries.

use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder};

use crate::candidate::{AreaLevel, PointPrecision};

/// Typed administrative container area returned alongside a place record by
/// [`append_places_with_areas_to`]. Lives beside the JSON builder so keys cannot drift across crates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceAreaRef {
    pub level: AreaLevel,
    pub provider: String,
    pub feature_id: String,
    pub label: String,
}

/// Feature granularity accepted when filtering or summarizing places.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacePrecision {
    /// Venue-precision features only (`precision = 'exact_venue'`), matching circle precision.
    ExactVenue,
    /// City/district and finer features (`precision <> 'coarse'`).
    /// Excludes coarse region/country centroids.
    #[default]
    CityOrFiner,
    /// All saved place features, including coarse region and country centroids.
    AnyCentroid,
}

impl PlacePrecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExactVenue => "exact_venue",
            Self::CityOrFiner => "city_or_finer",
            Self::AnyCentroid => "any_centroid",
        }
    }
}

/// Why a set of coordinates cannot form a geographic bounding box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidBoundingBox {
    #[error("a bounding box's latitudes must be finite numbers from -90 to 90 and its longitudes from -180 to 180")]
    OutOfRange,
    #[error("a bounding box's south latitude must be less than or equal to its north latitude")]
    SouthAboveNorth,
}

/// A validated geographic bounding box in WGS84 degrees with antimeridian support (`west > east`).
///
/// `BoundingBox::new` is the only way in, including from stored JSON, so every box is finite,
/// in range, has `south <= north`, and normalizes `-0.0` to `+0.0`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BoundingBoxParts")]
pub struct BoundingBox {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
    precision: PlacePrecision,
}

// Finite by construction, so a bounding box equals itself.
impl Eq for BoundingBox {}

#[derive(Deserialize)]
struct BoundingBoxParts {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
    #[serde(default)]
    precision: PlacePrecision,
}

impl TryFrom<BoundingBoxParts> for BoundingBox {
    type Error = InvalidBoundingBox;

    fn try_from(parts: BoundingBoxParts) -> Result<Self, InvalidBoundingBox> {
        Self::new(parts.west, parts.south, parts.east, parts.north, parts.precision)
    }
}

impl BoundingBox {
    /// Constructs a validated bounding box.
    ///
    /// `west > east` is valid and represents an antimeridian-crossing viewport
    /// (`longitude >= west OR longitude <= east`).
    pub fn new(
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        precision: PlacePrecision,
    ) -> Result<Self, InvalidBoundingBox> {
        let valid_lat = |v: f64| v.is_finite() && (-90.0..=90.0).contains(&v);
        let valid_lon = |v: f64| v.is_finite() && (-180.0..=180.0).contains(&v);
        if !(valid_lon(west) && valid_lon(east) && valid_lat(south) && valid_lat(north)) {
            return Err(InvalidBoundingBox::OutOfRange);
        }
        if south > north {
            return Err(InvalidBoundingBox::SouthAboveNorth);
        }
        // `-0.0 + 0.0` is `+0.0`: one coordinate value must never produce two identities or hashes.
        Ok(Self {
            west: west + 0.0,
            south: south + 0.0,
            east: east + 0.0,
            north: north + 0.0,
            precision,
        })
    }

    pub fn west(&self) -> f64 { self.west }
    pub fn south(&self) -> f64 { self.south }
    pub fn east(&self) -> f64 { self.east }
    pub fn north(&self) -> f64 { self.north }
    pub fn precision(&self) -> PlacePrecision { self.precision }
    pub fn crosses_antimeridian(&self) -> bool { self.west > self.east }
}

/// Pushes a SQL subquery returning `places.place.id` rows matching `bbox` (latitude, longitude with
/// antimeridian handling when `west > east`, and `bbox.precision()`).
///
/// Pushes predicates directly onto `places.place` without materializing place UUIDs in Rust.
pub fn append_bbox_place_ids_to<'a>(qb: &mut QueryBuilder<'a, Postgres>, bbox: &'a BoundingBox) {
    qb.push("SELECT _bp.id FROM places.place _bp WHERE _bp.latitude >= ")
        .push_bind(bbox.south)
        .push(" AND _bp.latitude <= ")
        .push_bind(bbox.north);
    if bbox.crosses_antimeridian() {
        qb.push(" AND (_bp.longitude >= ")
            .push_bind(bbox.west)
            .push(" OR _bp.longitude <= ")
            .push_bind(bbox.east)
            .push(")");
    } else if bbox.west == -180.0 && bbox.east < 180.0 {
        qb.push(" AND ((_bp.longitude >= ")
            .push_bind(bbox.west)
            .push(" AND _bp.longitude <= ")
            .push_bind(bbox.east)
            .push(") OR _bp.longitude = 180.0)");
    } else if bbox.east == 180.0 && bbox.west > -180.0 {
        qb.push(" AND ((_bp.longitude >= ")
            .push_bind(bbox.west)
            .push(" AND _bp.longitude <= ")
            .push_bind(bbox.east)
            .push(") OR _bp.longitude = -180.0)");
    } else {
        qb.push(" AND _bp.longitude >= ")
            .push_bind(bbox.west)
            .push(" AND _bp.longitude <= ")
            .push_bind(bbox.east);
    }
    match bbox.precision {
        PlacePrecision::ExactVenue => {
            qb.push(" AND _bp.precision = ")
                .push_bind(PointPrecision::ExactVenue.as_str());
        }
        PlacePrecision::CityOrFiner => {
            qb.push(" AND _bp.precision <> ")
                .push_bind(PointPrecision::Coarse.as_str());
        }
        PlacePrecision::AnyCentroid => {}
    }
}

/// Pushes a SQL subquery projecting `(id, provider, label, kind, latitude, longitude, areas)` from
/// `places.place` with each place's recorded `places.place_area` context aggregated as JSONB.
pub fn append_places_with_areas_to(qb: &mut QueryBuilder<'_, Postgres>) {
    qb.push(
        "SELECT _p.id, _p.provider, _p.label, _p.kind, _p.latitude, _p.longitude, \
         COALESCE(\
             (SELECT jsonb_agg(\
                  jsonb_build_object(\
                      'level', _pa.level, \
                      'provider', _p.provider, \
                      'feature_id', _pa.feature_id, \
                      'label', _pa.label\
                  ) ORDER BY CASE _pa.level \
                      WHEN 'city' THEN 1 \
                      WHEN 'district' THEN 2 \
                      WHEN 'region' THEN 3 \
                      WHEN 'country' THEN 4 \
                      ELSE 5 \
                  END, _pa.level\
              ) FROM places.place_area _pa WHERE _pa.place_id = _p.id), \
             '[]'::jsonb\
         ) AS areas \
         FROM places.place _p",
    );
}

/// Pushes a SQL subquery projecting `(id, is_fine)` from `places.place`, where `is_fine` is true
/// when the place satisfies `PlacePrecision::CityOrFiner` (`precision <> 'coarse'`). Keeps precision
/// column semantics encapsulated inside `places`.
pub fn append_place_is_fine_to(qb: &mut QueryBuilder<'_, Postgres>) {
    qb.push("SELECT _pp.id, (_pp.precision <> 'coarse') AS is_fine FROM places.place _pp");
}

/// Pushes a SQL subquery projecting `(id, own_area_level)` from `places.place`, where
/// `own_area_level` is `'city'`, `'district'`, `'region'`, or `'country'` when the place itself is
/// an administrative area (`places.place_area.feature_id = places.place.feature_id`), and `NULL`
/// otherwise (venues, addresses, neighborhoods, sub-city localities). Keeps provider-specific `kind`
/// strings encapsulated inside `places`.
pub fn append_place_own_area_level_to(qb: &mut QueryBuilder<'_, Postgres>) {
    qb.push(
        "SELECT _po.id, \
         (SELECT _pa.level FROM places.place_area _pa \
          WHERE _pa.place_id = _po.id AND _pa.feature_id = _po.feature_id \
          LIMIT 1) AS own_area_level \
         FROM places.place _po",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounding_box_validates_coordinates_and_normalizes_negative_zero() -> Result<(), InvalidBoundingBox> {
        let b = BoundingBox::new(-0.0, -0.0, 0.0, 0.0, PlacePrecision::CityOrFiner)?;
        assert_eq!(b.west().to_bits(), 0.0_f64.to_bits());
        assert_eq!(b.south().to_bits(), 0.0_f64.to_bits());
        assert!(!b.crosses_antimeridian());

        let anti = BoundingBox::new(170.0, -20.0, -170.0, 20.0, PlacePrecision::AnyCentroid)?;
        assert!(anti.crosses_antimeridian());

        assert_eq!(BoundingBox::new(f64::NAN, 0.0, 1.0, 1.0, PlacePrecision::CityOrFiner), Err(InvalidBoundingBox::OutOfRange));
        assert_eq!(BoundingBox::new(0.0, f64::INFINITY, 1.0, 1.0, PlacePrecision::CityOrFiner), Err(InvalidBoundingBox::OutOfRange));
        assert_eq!(BoundingBox::new(-181.0, 0.0, 1.0, 1.0, PlacePrecision::CityOrFiner), Err(InvalidBoundingBox::OutOfRange));
        assert_eq!(BoundingBox::new(0.0, -91.0, 1.0, 1.0, PlacePrecision::CityOrFiner), Err(InvalidBoundingBox::OutOfRange));
        assert_eq!(BoundingBox::new(0.0, 10.0, 1.0, 5.0, PlacePrecision::CityOrFiner), Err(InvalidBoundingBox::SouthAboveNorth));
        Ok(())
    }
}
