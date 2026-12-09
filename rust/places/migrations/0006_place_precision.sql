-- places: typed precision tier on every saved place row, populated by the provider adapter at
-- save time so bounding-box, circle, and geographic-summary queries never hard-code provider
-- `kind` strings.
--
-- Stored values:
--   'exact_venue' — street address or point of interest (matches circle + EXACT_VENUE + CITY_OR_FINER)
--   'city'        — street, neighborhood, locality, postcode, city, or district (matches CITY_OR_FINER)
--   'coarse'      — region, country, or coarser centroid (matches ANY_CENTROID only)
--
-- No permanent column default: after backfilling rows where `precision IS NULL`, `SET NOT NULL`
-- forces every future writer to classify precision explicitly rather than silently falling back
-- to `'coarse'`.
--
-- Idempotent: `0006_place_precision.sql` itself takes zero DDL locks, scans 0 rows, and never
-- overwrites existing classifications (so future adapter kind additions are preserved) once
-- `precision` is NOT NULL and checked. (`Places::migrate` still replays prior migrations in order.)

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_attribute
        WHERE attrelid = 'places.place'::regclass
          AND attname = 'precision'
          AND NOT attisdropped
    ) THEN
        ALTER TABLE places.place ADD COLUMN precision text;
    END IF;

    IF EXISTS (
        SELECT 1
        FROM pg_attribute
        WHERE attrelid = 'places.place'::regclass
          AND attname = 'precision'
          AND NOT attisdropped
          AND NOT attnotnull
    ) THEN
        UPDATE places.place
        SET precision = CASE
            WHEN provider = 'mapbox' AND kind IN ('address', 'poi') THEN 'exact_venue'
            WHEN provider = 'mapbox' AND kind IN ('street', 'neighborhood', 'locality', 'postcode', 'place', 'district') THEN 'city'
            ELSE 'coarse'
        END
        WHERE precision IS NULL;

        ALTER TABLE places.place
            ALTER COLUMN precision SET NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'place_precision_check'
          AND conrelid = 'places.place'::regclass
    ) THEN
        ALTER TABLE places.place
            ADD CONSTRAINT place_precision_check
            CHECK (precision IN ('exact_venue', 'city', 'coarse'));
    END IF;
END $$;
