-- places: area context from provider, one row per (place_id, level).
-- Each level is recorded independently; a later replay that supplies a previously-missing level
-- adds it without disturbing the ones already present.
-- Idempotent: CREATE TABLE IF NOT EXISTS.

CREATE TABLE IF NOT EXISTS places.place_area (
    place_id    UUID    NOT NULL REFERENCES places.place(id),
    level       TEXT    NOT NULL CHECK (level IN ('city', 'district', 'region', 'country')),
    feature_id  TEXT    NOT NULL,
    label       TEXT    NOT NULL,
    CONSTRAINT place_area_one_per_level UNIQUE (place_id, level)
);
