-- places: canonical area name index, one row per (provider, feature_id).
-- Populated from every provider response — both accepted candidates and unchosen ones — so
-- area names (states, counties, countries) are held as map knowledge even when the place that
-- surfaced them was never saved.
--
-- `name` is the exact label the provider gave ("Minnesota").
-- `qualified` is the fully scoped label built at record time ("Minnesota, United States").
-- Name resolution matches a typed name against `name` or `qualified` exactly, or against any leading run of whole
-- comma-separated components of `qualified` ("Marin County, California" reads "Marin County, California, United States").
-- No ILIKE, no substring match: a partial word ("Marin County, Calif") matches nothing.
-- Only one of these rows exists per provider feature: an ON CONFLICT DO NOTHING on (provider,
-- feature_id) keeps the first recording; the qualified name does not change for a given feature.
--
-- Idempotent: CREATE TABLE IF NOT EXISTS.

CREATE TABLE IF NOT EXISTS places.known_area (
    provider    TEXT NOT NULL,
    feature_id  TEXT NOT NULL,
    level       TEXT NOT NULL CHECK (level IN ('city', 'district', 'region', 'country')),
    name        TEXT NOT NULL,
    -- Fully scoped name, e.g. "Ramsey County, Minnesota, United States" or "Minnesota, United States".
    -- An area query matches `name` or `qualified` exactly, or a leading run of whole components of
    -- `qualified` (cut on ", " borders), without fuzzy matching.
    qualified   TEXT NOT NULL,
    PRIMARY KEY (provider, feature_id)
);

-- Case-insensitive exact lookup: WHERE lower(name) = lower($1) or lower(qualified) = lower($1).
-- These indexes serve those two equality arms; the whole-component prefix arm is not index-served.
CREATE INDEX IF NOT EXISTS known_area_name_lower ON places.known_area (lower(name));
CREATE INDEX IF NOT EXISTS known_area_qualified_lower ON places.known_area (lower(qualified));
