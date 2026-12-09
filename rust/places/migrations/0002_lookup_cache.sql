-- places: response cache for forward geocode queries.
-- key: the canonical request URL built by reqwest with q, permanent, autocomplete and limit params but no token,
--   e.g. "https://api.mapbox.com/search/geocode/v6/forward?q=san+francisco&permanent=true&autocomplete=false&limit=10"
--   q is lowercased and whitespace-collapsed (accents preserved); base_url is included so a loopback
--   replay server never matches production records.
-- body: raw JSON response body from Mapbox; an empty FeatureCollection is a valid, cacheable answer.
-- Idempotent: IF NOT EXISTS.

CREATE TABLE IF NOT EXISTS places.lookup_cache (
    key     TEXT    NOT NULL PRIMARY KEY,
    body    TEXT    NOT NULL
);
