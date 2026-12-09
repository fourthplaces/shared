-- places: schema and table for shared geographic places identified by a provider.
-- Idempotent: every statement uses IF NOT EXISTS. The advisory lock in migrate.rs covers concurrent starts.

CREATE SCHEMA IF NOT EXISTS places;

CREATE TABLE IF NOT EXISTS places.place (
    id          UUID    NOT NULL PRIMARY KEY,
    provider    TEXT    NOT NULL,
    feature_id  TEXT    NOT NULL,
    label       TEXT    NOT NULL,
    kind        TEXT    NOT NULL,
    longitude   FLOAT8  NOT NULL,
    latitude    FLOAT8  NOT NULL,
    -- One row per (provider, feature_id): accept is idempotent, concurrent accepts return the same id.
    CONSTRAINT place_one_per_provider_feature UNIQUE (provider, feature_id)
);
