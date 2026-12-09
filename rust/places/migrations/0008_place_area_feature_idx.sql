-- places: B-tree covering index on `place_area (feature_id, place_id)` so
-- `found_on` (`resolve_area` / `resolve_area_by_id`) index-only scans by `feature_id`
-- instead of sequentially scanning `places.place_area`.
--
-- Idempotent: IF NOT EXISTS. Runs inside `Places::migrate`'s advisory-locked transaction.

CREATE INDEX IF NOT EXISTS place_area_feature_id_place_id_idx
    ON places.place_area (feature_id, place_id);
