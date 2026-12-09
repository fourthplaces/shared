use serde::Deserialize;

use crate::candidate::{Area, AreaLevel, Candidate, Point, PointPrecision};

const PROVIDER: &str = "mapbox";

/// A parse of a Mapbox v6 response body failed.
#[derive(Debug, thiserror::Error)]
pub enum ParseFailed {
    /// The body could not be decoded: valid JSON may have the wrong shape.
    #[error("mapbox response could not be decoded: {0}")]
    Json(#[from] serde_json::Error),
    /// A feature's geometry is not a GeoJSON Point.
    #[error("mapbox feature has non-Point geometry: expected a GeoJSON Point")]
    WrongGeometry,
    /// A feature's geometry coordinates are outside the valid range or the array is too short.
    #[error("mapbox feature has invalid coordinates")]
    InvalidCoordinates,
    /// A feature's `mapbox_id` is blank or absent.
    #[error("mapbox feature has a blank or missing id")]
    BlankId,
    /// A feature's `feature_type` is blank.
    #[error("mapbox feature has a blank feature_type")]
    BlankKind,
    /// A feature's display label (full_address or name) is blank.
    #[error("mapbox feature has a blank label")]
    BlankLabel,
}

/// Decodes a Mapbox Geocoding API v6 response body into selectable candidates.
///
/// Returns `ParseFailed` for any structural problem: a non-FeatureCollection envelope,
/// non-Point geometry, out-of-range coordinates, a blank feature id, blank feature_type,
/// or a blank label.
///
/// Areas (city, district, region, country) are built from the feature's own identity and its
/// `context` object. A context entry with a blank mapbox_id or name is skipped rather than
/// failing the parse, since a bad context entry should not prevent the main feature from being recorded.
pub fn parse(body: &str) -> Result<Vec<Candidate>, ParseFailed> {
    let response: Response = serde_json::from_str(body)?;
    response.features.into_iter().map(decode_feature).collect()
}

// ---- Mapbox wire shapes ----

/// Accepts only `type: "FeatureCollection"`; serde rejects any other value.
#[derive(Deserialize)]
struct Response {
    #[serde(rename = "type")]
    _kind: FeatureCollectionTag,
    features: Vec<Feature>,
}

#[derive(Deserialize)]
enum FeatureCollectionTag {
    FeatureCollection,
}

#[derive(Deserialize)]
struct Feature {
    geometry: Geometry,
    properties: Properties,
}

/// Discriminates by `type` before attempting coordinate deserialization; a Polygon or any
/// other non-Point geometry deserializes cleanly into `Other` rather than failing with a
/// misleading serde type error on the `coordinates` field.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Geometry {
    Point { coordinates: Vec<f64> },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Properties {
    mapbox_id: String,
    feature_type: String,
    full_address: Option<String>,
    name: String,
    context: Option<ContextObject>,
}

#[derive(Deserialize)]
struct ContextObject {
    /// City context (Mapbox key `"place"`). Present when the feature is inside a named city.
    place: Option<ContextEntry>,
    district: Option<ContextEntry>,
    region: Option<ContextEntry>,
    country: Option<ContextEntry>,
}

#[derive(Deserialize)]
struct ContextEntry {
    mapbox_id: String,
    name: String,
}

// ---- Decoding ----

fn decode_feature(f: Feature) -> Result<Candidate, ParseFailed> {
    let coordinates = match f.geometry {
        Geometry::Point { coordinates } => coordinates,
        Geometry::Other => return Err(ParseFailed::WrongGeometry),
    };
    let &[longitude, latitude, ..] = coordinates.as_slice() else {
        return Err(ParseFailed::InvalidCoordinates);
    };
    if !(-180.0_f64..=180.0).contains(&longitude) || !(-90.0_f64..=90.0).contains(&latitude) {
        return Err(ParseFailed::InvalidCoordinates);
    }
    let feature_id = f.properties.mapbox_id.trim().to_owned();
    if feature_id.is_empty() {
        return Err(ParseFailed::BlankId);
    }
    let kind = f.properties.feature_type.trim().to_owned();
    if kind.is_empty() {
        return Err(ParseFailed::BlankKind);
    }
    // `feature_name` is the plain name used as the own-identity area label.
    // `label` is the display label for the Candidate (full_address when present).
    let feature_name = f.properties.name.trim().to_owned();
    let label = f.properties.full_address.unwrap_or_else(|| feature_name.clone());
    let label = label.trim().to_owned();
    if label.is_empty() {
        return Err(ParseFailed::BlankLabel);
    }
    let own_level = kind_to_level(&kind);
    // Context areas fill levels not covered by the feature's own identity.
    // own_level is excluded from context so the selected feature takes precedence.
    let mut areas = decode_context(f.properties.context, own_level);
    if let Some(level) = own_level {
        // Own identity is first so callers find it at a predictable position.
        areas.insert(0, Area { level, feature_id: feature_id.clone(), label: feature_name });
    }
    let precision = kind_to_precision(&kind);
    Ok(Candidate::new(PROVIDER, feature_id, label, kind, precision, Point { longitude, latitude }, areas))
}

/// Maps a Mapbox `feature_type` to a provider-agnostic [`PointPrecision`].
/// This is the sole boundary where Mapbox feature-type strings are interpreted for precision.
fn kind_to_precision(kind: &str) -> PointPrecision {
    match kind { // standard: Mapbox Geocoding API v6 feature types (docs.mapbox.com/api/search/geocoding/#feature-types); `poi` is Mapbox Search Box API (docs.mapbox.com/api/search/search-box/)
        "address" | "poi" => PointPrecision::ExactVenue,
        "street" | "neighborhood" | "locality" | "postcode" | "place" | "district" => PointPrecision::City,
        _ => PointPrecision::Coarse,
    }
}

/// Maps a Mapbox `feature_type` to the `AreaLevel` for that feature's own identity.
/// Only the four levels that have a schema representation are mapped; all others return `None`.
fn kind_to_level(kind: &str) -> Option<AreaLevel> {
    match kind { // standard: Mapbox Geocoding API v6 response, feature_type values place, district, region, country (docs.mapbox.com/api/search/geocoding/#feature-types)
        "place" => Some(AreaLevel::City),
        "district" => Some(AreaLevel::District),
        "region" => Some(AreaLevel::Region),
        "country" => Some(AreaLevel::Country),
        _ => None,
    }
}

/// Extracts city (place), district, region and country from the context object.
/// A context entry with a blank mapbox_id or name is silently skipped.
/// `exclude` names the level already covered by the feature's own identity; that level is
/// not extracted from context so the selected feature always takes precedence.
fn decode_context(ctx: Option<ContextObject>, exclude: Option<AreaLevel>) -> Vec<Area> {
    let Some(ctx) = ctx else {
        return vec![];
    };
    // Ordered city → district → region → country; Mapbox uses "place" for city.
    let entries: [(AreaLevel, Option<ContextEntry>); 4] = [
        (AreaLevel::City,     ctx.place),
        (AreaLevel::District, ctx.district),
        (AreaLevel::Region,   ctx.region),
        (AreaLevel::Country,  ctx.country),
    ];
    let mut areas = Vec::new();
    for (level, entry) in entries {
        if exclude == Some(level) { continue; }
        if let Some(e) = entry {
            let feature_id = e.mapbox_id.trim().to_owned();
            let label = e.name.trim().to_owned();
            if !feature_id.is_empty() && !label.is_empty() {
                areas.push(Area { level, feature_id, label });
            }
        }
    }
    areas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygon_geometry_returns_wrong_geometry() {
        // Real-shaped Mapbox response with a Polygon geometry; observed in production.
        // The old flat Geometry struct attempted Vec<f64> and produced a misleading
        // "not valid JSON" error before the type check could fire.
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[-122.4,37.7],[-122.5,37.8],[-122.4,37.7]]]
                },
                "properties": {
                    "mapbox_id": "place.123",
                    "feature_type": "region",
                    "name": "San Francisco Bay Area"
                }
            }]
        }"#;
        assert!(matches!(parse(body), Err(ParseFailed::WrongGeometry)));
    }

    #[test]
    fn context_district_and_region_extracted() -> Result<(), Box<dyn std::error::Error>> {
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "geometry": {"type": "Point", "coordinates": [-121.3153, 38.7521]},
                "properties": {
                    "mapbox_id": "place.roseville",
                    "feature_type": "place",
                    "full_address": "Roseville, CA 95678, United States",
                    "name": "Roseville",
                    "context": {
                        "district": {
                            "mapbox_id": "district.placer",
                            "name": "Placer County"
                        },
                        "region": {
                            "mapbox_id": "region.california",
                            "name": "California"
                        },
                        "country": {
                            "mapbox_id": "country.us",
                            "country_code": "US",
                            "name": "United States"
                        }
                    }
                }
            }]
        }"#;
        let candidates = parse(body)?;
        let [c] = candidates.as_slice() else {
            return Err("expected exactly one candidate".into());
        };
        // city (own), district, region, country
        assert_eq!(c.areas.len(), 4, "city (own identity), district, region, country extracted");
        let city = c.areas.iter().find(|a| a.level == AreaLevel::City).ok_or("city missing")?;
        assert_eq!(city.feature_id, "place.roseville");
        assert_eq!(city.label, "Roseville", "own identity uses properties.name");
        let district = c.areas.iter().find(|a| a.level == AreaLevel::District).ok_or("district missing")?;
        assert_eq!(district.feature_id, "district.placer");
        assert_eq!(district.label, "Placer County");
        let region = c.areas.iter().find(|a| a.level == AreaLevel::Region).ok_or("region missing")?;
        assert_eq!(region.feature_id, "region.california");
        assert_eq!(region.label, "California");
        let country = c.areas.iter().find(|a| a.level == AreaLevel::Country).ok_or("country missing")?;
        assert_eq!(country.feature_id, "country.us");
        assert_eq!(country.label, "United States");
        // display label still uses full_address
        assert_eq!(c.label, "Roseville, CA 95678, United States");
        Ok(())
    }

    #[test]
    fn context_absent_gives_own_city_only() -> Result<(), Box<dyn std::error::Error>> {
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "geometry": {"type": "Point", "coordinates": [-119.5593, 36.0977]},
                "properties": {
                    "mapbox_id": "place.corcoran",
                    "feature_type": "place",
                    "name": "Corcoran"
                }
            }]
        }"#;
        let candidates = parse(body)?;
        let [c] = candidates.as_slice() else {
            return Err("expected exactly one candidate".into());
        };
        // No context key but the feature itself is a city.
        let [area] = c.areas.as_slice() else {
            return Err(format!("expected exactly one area, got {}", c.areas.len()).into());
        };
        assert_eq!(area.level, AreaLevel::City, "no context → own city only");
        assert_eq!(area.feature_id, "place.corcoran");
        Ok(())
    }

    #[test]
    fn context_blank_entry_fields_skipped() -> Result<(), Box<dyn std::error::Error>> {
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "geometry": {"type": "Point", "coordinates": [-121.3153, 38.7521]},
                "properties": {
                    "mapbox_id": "place.test",
                    "feature_type": "place",
                    "name": "Test",
                    "context": {
                        "district": {"mapbox_id": "", "name": ""},
                        "region": {"mapbox_id": "region.ca", "name": "California"}
                    }
                }
            }]
        }"#;
        let candidates = parse(body)?;
        let [c] = candidates.as_slice() else {
            return Err("expected exactly one candidate".into());
        };
        // own city + region; blank district skipped
        assert_eq!(c.areas.len(), 2);
        let city = c.areas.iter().find(|a| a.level == AreaLevel::City).ok_or("city missing")?;
        assert_eq!(city.feature_id, "place.test");
        let region = c.areas.iter().find(|a| a.level == AreaLevel::Region).ok_or("region missing")?;
        assert_eq!(region.feature_id, "region.ca");
        Ok(())
    }
}
