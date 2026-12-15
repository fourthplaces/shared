-- places 0009: emit one constant-size (0-byte payload) statement-level PG NOTIFY whenever
-- `places.area_membership_order` advances (once per transaction mutating `place`, `known_area`,
-- or `place_area`) so co-located listeners wake immediately via `places::listen_for_changes_on`.

CREATE OR REPLACE FUNCTION places.notify_change() RETURNS trigger AS $$
BEGIN
    PERFORM pg_notify('places_change', '');
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS area_membership_order_notify ON places.area_membership_order;
CREATE TRIGGER area_membership_order_notify
    AFTER UPDATE ON places.area_membership_order
    FOR EACH STATEMENT
    EXECUTE FUNCTION places.notify_change();
