use serde::Deserialize;

use crate::candidate::{Area, AreaLevel, Candidate, Point, PointPrecision};
pub use crate::mapbox::ParseFailed;

const PROVIDER: &str = "pelias";

/// Decodes a Pelias `/v1/search` GeoJSON response body (compatible with both self-hosted Pelias
/// and managed Geocode Earth) into selectable candidates backed by Who's On First area identities.
///
/// Returns `ParseFailed` for any structural problem: a non-FeatureCollection envelope,
/// non-Point geometry, out-of-range coordinates, a blank `gid`, blank `layer`, or blank label.
///
/// Areas (`city`, `district`, `region`, `country`) are extracted from the feature's own identity
/// and its canonical Who's On First hierarchy fields (`locality_gid`, `county_gid`,
/// `region_gid`, `country_gid`/`dependency_gid`). Any ancestor with a blank gid or label is skipped
/// rather than failing the parse.
pub fn parse(body: &str) -> Result<Vec<Candidate>, ParseFailed> {
    let response: Response = serde_json::from_str(body)?;
    response.features.into_iter().map(decode_feature).collect()
}

// ---- Pelias wire shapes ----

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

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Geometry {
    Point { coordinates: Vec<f64> },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Properties {
    #[serde(default)]
    gid: String,
    #[serde(default)]
    layer: String,
    #[serde(default)]
    name: String,
    label: Option<String>,
    locality: Option<String>,
    locality_gid: Option<String>,
    county: Option<String>,
    county_gid: Option<String>,
    region: Option<String>,
    region_gid: Option<String>,
    country: Option<String>,
    country_gid: Option<String>,
    dependency: Option<String>,
    dependency_gid: Option<String>,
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
    let feature_id = f.properties.gid.trim().to_owned();
    if feature_id.is_empty() {
        return Err(ParseFailed::BlankId);
    }
    let kind = f.properties.layer.trim().to_owned();
    if kind.is_empty() {
        return Err(ParseFailed::BlankKind);
    }
    let feature_name = f.properties.name.trim().to_owned();
    let label = f
        .properties
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| feature_name.clone());
    if label.is_empty() {
        return Err(ParseFailed::BlankLabel);
    }

    // Only Who's On First features own canonical administrative area identities; GeoNames/OSM
    // features still inherit WOF ancestor areas from `decode_hierarchy` without creating duplicate
    // same-name areas in `places.known_area`.
    let own_level = if feature_id.starts_with("whosonfirst:") {
        layer_to_level(&kind)
    } else {
        None
    };
    let mut areas = decode_hierarchy(&f.properties, own_level);
    if let Some(level) = own_level {
        let own_label = if feature_name.is_empty() {
            label.clone()
        } else {
            feature_name
        };
        areas.insert(
            0,
            Area {
                level,
                feature_id: feature_id.clone(),
                label: own_label,
            },
        );
    }
    let precision = layer_to_precision(&kind);
    Ok(Candidate::new(
        PROVIDER,
        feature_id,
        label,
        kind,
        precision,
        Point {
            longitude,
            latitude,
        },
        areas,
    ))
}

/// Maps a Pelias `layer` to a provider-agnostic [`PointPrecision`].
fn layer_to_precision(layer: &str) -> PointPrecision {
    match layer {
        "address" | "venue" => PointPrecision::ExactVenue,
        "street"
        | "neighbourhood"
        | "borough"
        | "locality"
        | "localadmin"
        | "county"
        | "macrocounty"
        | "postalcode" => PointPrecision::City,
        _ => PointPrecision::Coarse,
    }
}

/// Maps a Pelias `layer` to the canonical `AreaLevel` for that feature's own identity.
///
/// Only the four canonical Who's On First administrative tiers (`locality`, `county`, `region`,
/// `country`) map to `AreaLevel` so distinct WOF tiers (such as `locality` vs `localadmin`,
/// `region` vs `macroregion`, or `country` vs `dependency`) never collide under one level and make
/// area names ambiguous within a single provider.
fn layer_to_level(layer: &str) -> Option<AreaLevel> {
    match layer {
        "locality" => Some(AreaLevel::City),
        "county" => Some(AreaLevel::District),
        "region" => Some(AreaLevel::Region),
        "country" => Some(AreaLevel::Country),
        _ => None,
    }
}

fn canonical_wof_pair(
    gid: Option<&str>,
    name: Option<&str>,
    expected_wof_layer: &str,
) -> Option<(String, String)> {
    let id = gid?.trim();
    let label = name?.trim();
    if id.is_empty() || label.is_empty() {
        return None;
    }
    if let Some(rest) = id.strip_prefix("whosonfirst:") {
        if !rest.starts_with(expected_wof_layer) {
            return None;
        }
    }
    Some((id.to_owned(), label.to_owned()))
}

fn decode_hierarchy(props: &Properties, exclude: Option<AreaLevel>) -> Vec<Area> {
    let entries: [(AreaLevel, Option<(String, String)>); 4] = [
        (
            AreaLevel::City,
            canonical_wof_pair(props.locality_gid.as_deref(), props.locality.as_deref(), "locality:"),
        ),
        (
            AreaLevel::District,
            canonical_wof_pair(props.county_gid.as_deref(), props.county.as_deref(), "county:"),
        ),
        (
            AreaLevel::Region,
            canonical_wof_pair(props.region_gid.as_deref(), props.region.as_deref(), "region:"),
        ),
        (
            AreaLevel::Country,
            canonical_wof_pair(props.country_gid.as_deref(), props.country.as_deref(), "country:")
                .or_else(|| {
                    canonical_wof_pair(
                        props.dependency_gid.as_deref(),
                        props.dependency.as_deref(),
                        "dependency:",
                    )
                }),
        ),
    ];

    let mut areas = Vec::new();
    for (level, entry) in entries {
        if exclude == Some(level) {
            continue;
        }
        if let Some((feature_id, label)) = entry {
            areas.push(Area {
                level,
                feature_id,
                label,
            });
        }
    }
    areas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locality_extracts_full_wof_hierarchy_and_precision() -> Result<(), Box<dyn std::error::Error>> {
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [14.2681, 40.8518] },
                "properties": {
                    "gid": "whosonfirst:locality:101752855",
                    "layer": "locality",
                    "name": "Naples",
                    "label": "Naples, Campania, Italy",
                    "locality": "Naples",
                    "locality_gid": "whosonfirst:locality:101752855",
                    "county": "Metropolitan City of Naples",
                    "county_gid": "whosonfirst:county:102072687",
                    "region": "Campania",
                    "region_gid": "whosonfirst:region:85685261",
                    "country": "Italy",
                    "country_gid": "whosonfirst:country:85633253"
                }
            }]
        }"#;
        let candidates = parse(body)?;
        let [c] = candidates.as_slice() else {
            return Err("expected 1 candidate".into());
        };
        assert_eq!(c.provider(), "pelias");
        assert_eq!(c.feature_id(), "whosonfirst:locality:101752855");
        assert_eq!(c.label(), "Naples, Campania, Italy");
        assert_eq!(c.kind(), "locality");
        assert_eq!(c.precision(), PointPrecision::City);
        assert_eq!(c.own_area_level(), Some(AreaLevel::City));
        let [city, district, region, country] = c.areas() else {
            return Err(format!("expected 4 areas, got {}", c.areas().len()).into());
        };
        assert_eq!(city.level, AreaLevel::City);
        assert_eq!(city.feature_id, "whosonfirst:locality:101752855");
        assert_eq!(city.label, "Naples");
        assert_eq!(district.level, AreaLevel::District);
        assert_eq!(district.feature_id, "whosonfirst:county:102072687");
        assert_eq!(region.level, AreaLevel::Region);
        assert_eq!(region.feature_id, "whosonfirst:region:85685261");
        assert_eq!(country.level, AreaLevel::Country);
        assert_eq!(country.feature_id, "whosonfirst:country:85633253");
        Ok(())
    }

    #[test]
    fn venue_classifies_as_exact_venue_without_aliasing_localadmin_into_city() -> Result<(), Box<dyn std::error::Error>> {
        let body = r#"{
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [-73.9615, 40.6251] },
                "properties": {
                    "gid": "openstreetmap:venue:node/12345",
                    "layer": "venue",
                    "name": "Di Fara Pizza",
                    "label": "Di Fara Pizza, New York, NY, USA",
                    "locality": "New York",
                    "locality_gid": "whosonfirst:locality:85977539",
                    "localadmin": "New York",
                    "localadmin_gid": "whosonfirst:localadmin:404521211",
                    "region": "New York",
                    "region_gid": "whosonfirst:region:85688543",
                    "country": "United States",
                    "country_gid": "whosonfirst:country:85633793"
                }
            }]
        }"#;
        let candidates = parse(body)?;
        let [c] = candidates.as_slice() else {
            return Err("expected 1 candidate".into());
        };
        assert_eq!(c.precision(), PointPrecision::ExactVenue);
        assert_eq!(c.own_area_level(), None);
        let [city, region, country] = c.areas() else {
            return Err(format!("expected 3 areas, got {}", c.areas().len()).into());
        };
        assert_eq!(city.level, AreaLevel::City);
        assert_eq!(city.feature_id, "whosonfirst:locality:85977539");
        assert_eq!(region.level, AreaLevel::Region);
        assert_eq!(country.level, AreaLevel::Country);
        Ok(())
    }

    #[test]
    fn rejects_non_point_geometry_and_blank_required_fields() {
        let poly = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,1],[0,0]]]},"properties":{"gid":"g","layer":"region","name":"X"}}]}"#;
        assert!(matches!(parse(poly), Err(ParseFailed::WrongGeometry)));

        let blank_gid = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[0,0]},"properties":{"gid":"  ","layer":"region","name":"X"}}]}"#;
        assert!(matches!(parse(blank_gid), Err(ParseFailed::BlankId)));

        let blank_layer = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[0,0]},"properties":{"gid":"g","layer":"","name":"X"}}]}"#;
        assert!(matches!(parse(blank_layer), Err(ParseFailed::BlankKind)));

        let blank_label = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"Point","coordinates":[0,0]},"properties":{"gid":"g","layer":"region","name":"","label":"  "}}]}"#;
        assert!(matches!(parse(blank_label), Err(ParseFailed::BlankLabel)));
    }
}
