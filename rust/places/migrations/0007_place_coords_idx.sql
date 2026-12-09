-- places: B-tree coordinate indexes so bounding-box (`append_bbox_place_ids_to`) and
-- circle (`find_in_circle_on`) reads range-scan by latitude/longitude instead of full-scanning
-- `places.place` with Haversine math on every row.
--
-- Idempotent: IF NOT EXISTS. Runs inside `Places::migrate`'s advisory-locked transaction.

CREATE INDEX IF NOT EXISTS place_precision_lat_lon_idx
    ON places.place (precision, latitude, longitude);

CREATE INDEX IF NOT EXISTS place_lat_lon_idx
    ON places.place (latitude, longitude);
