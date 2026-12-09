-- places: a transactionally ordered counter of mutations to area identity, membership
-- and circle resolution. One row, bumped at most once per transaction that inserts,
-- updates, deletes or truncates a row in `place`, `known_area` or `place_area`.
--
-- Rollback-safe: the bump is an UPDATE inside the caller's transaction, rolled back
-- with it. A replay that changes no row (ON CONFLICT DO NOTHING on an existing key)
-- fires no row-level trigger and bumps nothing.
--
-- Once-per-transaction guard: `last_xid` stores the full 64-bit transaction ID
-- (xid8, PG16+) of the transaction that last bumped the counter. The WHERE clause
-- skips the UPDATE when the current xact already wrote the row. Unlike a session
-- GUC (set_config), a transaction ID cannot be forged or preset by a client, so
-- the bump is authoritative. On rollback the UPDATE rolls back with it, resetting
-- last_xid for the next attempt.
--
-- Idempotent: IF NOT EXISTS / ON CONFLICT / CREATE OR REPLACE / DROP IF EXISTS.

CREATE TABLE IF NOT EXISTS places.area_membership_order (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    last bigint NOT NULL CHECK (last >= 0),
    last_xid xid8
);
INSERT INTO places.area_membership_order (only_row, last) VALUES (true, 0)
ON CONFLICT DO NOTHING;

CREATE OR REPLACE FUNCTION places.bump_area_membership_seq() RETURNS trigger AS $$
BEGIN
  UPDATE places.area_membership_order
     SET last = last + 1,
         last_xid = pg_current_xact_id()
   WHERE only_row
     AND last_xid IS DISTINCT FROM pg_current_xact_id();
  RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- place: a new, changed or removed place affects circle resolution.
DROP TRIGGER IF EXISTS place_membership_seq_iud ON places.place;
CREATE TRIGGER place_membership_seq_iud
  AFTER INSERT OR UPDATE OR DELETE ON places.place
  FOR EACH ROW EXECUTE FUNCTION places.bump_area_membership_seq();

DROP TRIGGER IF EXISTS place_membership_seq_truncate ON places.place;
CREATE TRIGGER place_membership_seq_truncate
  AFTER TRUNCATE ON places.place
  FOR EACH STATEMENT EXECUTE FUNCTION places.bump_area_membership_seq();

-- known_area: a new or changed area identity affects area name resolution.
DROP TRIGGER IF EXISTS known_area_membership_seq_iud ON places.known_area;
CREATE TRIGGER known_area_membership_seq_iud
  AFTER INSERT OR UPDATE OR DELETE ON places.known_area
  FOR EACH ROW EXECUTE FUNCTION places.bump_area_membership_seq();

DROP TRIGGER IF EXISTS known_area_membership_seq_truncate ON places.known_area;
CREATE TRIGGER known_area_membership_seq_truncate
  AFTER TRUNCATE ON places.known_area
  FOR EACH STATEMENT EXECUTE FUNCTION places.bump_area_membership_seq();

-- place_area: a new or changed membership link affects which places an area holds.
DROP TRIGGER IF EXISTS place_area_membership_seq_iud ON places.place_area;
CREATE TRIGGER place_area_membership_seq_iud
  AFTER INSERT OR UPDATE OR DELETE ON places.place_area
  FOR EACH ROW EXECUTE FUNCTION places.bump_area_membership_seq();

DROP TRIGGER IF EXISTS place_area_membership_seq_truncate ON places.place_area;
CREATE TRIGGER place_area_membership_seq_truncate
  AFTER TRUNCATE ON places.place_area
  FOR EACH STATEMENT EXECUTE FUNCTION places.bump_area_membership_seq();
