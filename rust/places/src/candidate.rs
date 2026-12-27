/// A geographic point. Longitude is first, following GeoJSON (RFC 7946 §3.1.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Degrees east of the prime meridian. Range: [-180, 180].
    pub longitude: f64,
    /// Degrees north of the equator. Range: [-90, 90].
    pub latitude: f64,
}

/// The administrative level of a context area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AreaLevel {
    /// A city or municipality (Mapbox feature_type/context key `"place"`).
    City,
    District,
    Region,
    /// Top-level country context. Used for building qualified names (e.g. "Minnesota, United States").
    Country,
}

impl AreaLevel {
    const ALL: [Self; 4] = [Self::City, Self::District, Self::Region, Self::Country];

    /// The stored name of the level, the one the `level` CHECK constraints in migrations 0003 and 0004 allow.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::City => "city",
            Self::District => "district",
            Self::Region => "region",
            Self::Country => "country",
        }
    }

    /// Reads a stored name back by asking each level for its own, so the two directions cannot drift apart.
    pub(crate) fn from_str(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == s)
    }
}

/// A map identity area a candidate belongs to (city, district, region, or country).
///
/// Carried by a `Candidate` as parsed from the provider response; stored in `places.place_area`.
#[derive(Clone, Debug)]
pub struct Area {
    pub level: AreaLevel,
    pub feature_id: String,
    pub label: String,
}

/// Stored spatial granularity of a place row, classified once by the provider adapter at parse time.
///
/// Queries filter on this typed column rather than inspecting provider-specific `kind` strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointPrecision {
    /// A specific street address or point of interest.
    ExactVenue,
    /// A street, neighborhood, locality, postcode, city, or district.
    City,
    /// A region, country, or coarser administrative centroid.
    Coarse,
}

impl PointPrecision {
    const ALL: [Self; 3] = [Self::ExactVenue, Self::City, Self::Coarse];

    /// The stored column value enforced by `place_precision_check` in migration 0006.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactVenue => "exact_venue",
            Self::City => "city",
            Self::Coarse => "coarse",
        }
    }

    /// Reads a stored column value back by asking each variant for its own spelling.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }
}

/// A selectable candidate returned by an adapter from a provider response.
///
/// Constructed only by adapter modules inside this crate. The caller picks which one to save.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub(crate) provider: &'static str,
    pub(crate) feature_id: String,
    pub(crate) label: String,
    /// The provider's own feature kind, e.g. `"place"`, `"address"`. Nonempty, validated at parse time.
    pub(crate) kind: String,
    /// Provider-agnostic spatial granularity classified by the adapter at parse time.
    pub(crate) precision: PointPrecision,
    pub(crate) point: Point,
    /// Map identity areas this candidate belongs to (city, district, region, country).
    /// Always present after parse; may be empty when the feature kind has no level mapping
    /// and the response carried no matching context entries.
    pub(crate) areas: Vec<Area>,
}

impl Candidate {
    pub(crate) fn new(
        provider: &'static str,
        feature_id: String,
        label: String,
        kind: String,
        precision: PointPrecision,
        point: Point,
        areas: Vec<Area>,
    ) -> Self {
        Self { provider, feature_id, label, kind, precision, point, areas }
    }

    /// The provider name, e.g. `"mapbox"`.
    pub fn provider(&self) -> &str {
        self.provider
    }

    /// The provider's own id for this feature.
    pub fn feature_id(&self) -> &str {
        &self.feature_id
    }

    /// Human-readable display label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The provider's feature kind, e.g. `"place"`, `"address"`. Nonempty.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The provider-agnostic spatial granularity classified by the adapter.
    pub fn precision(&self) -> PointPrecision {
        self.precision
    }

    /// The sourced point. Longitude is first (GeoJSON order).
    pub fn point(&self) -> Point {
        self.point
    }

    /// Map identity areas this candidate belongs to (city, district, region, country). May be empty.
    pub fn areas(&self) -> &[Area] {
        &self.areas
    }

    /// Typed administrative level when this candidate itself IS an administrative area
    /// (`City`, `District`, `Region`, or `Country`), independent of raw provider `kind` strings.
    /// Returns `None` for venues, street addresses, neighborhoods, postcodes, and other sub-city
    /// or non-administrative features.
    pub fn own_area_level(&self) -> Option<AreaLevel> {
        self.areas
            .iter()
            .find(|a| a.feature_id == self.feature_id)
            .map(|a| a.level)
    }
}
