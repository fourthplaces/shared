-- Settlement copies the reservation's hold kind onto the meter when the bill exceeds the hold.
CREATE FUNCTION budget.is_hold_kind(kind text) RETURNS boolean
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN kind IN ('split', 'flat', 'purchase');

ALTER TABLE budget.reservation
    DROP CONSTRAINT reservation_hold_kind_check,
    ADD CONSTRAINT reservation_hold_kind_check CHECK (budget.is_hold_kind(hold_kind));

ALTER TABLE budget.meter
    DROP CONSTRAINT meter_overrun_kind_check,
    ADD CONSTRAINT meter_overrun_kind_check CHECK (budget.is_hold_kind(overrun_kind));
