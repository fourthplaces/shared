-- budget step 14: closed_work_hold records the restated hold of closed work beside amount, the
-- original authorisation, which is immutable. An ended line retains its last value unchanged.
-- NULL means never restated; the effective hold is coalesce(closed_work_hold, amount).
-- budget.line_hold wraps the coalesce; to_regproc('budget.line_hold') is the has-run sentinel.

ALTER TABLE budget.line ADD COLUMN closed_work_hold bigint;

ALTER TABLE budget.line
  ADD CONSTRAINT line_closed_work_hold_valid
  CHECK (closed_work_hold IS NULL OR (actual_cost AND closed_work_hold >= 0));

-- The effective hold of a line: the restated closed-work hold when set, or the original promised amount.
-- IMMUTABLE because it reads only the supplied row, no tables.
CREATE FUNCTION budget.line_hold(l budget.line) RETURNS bigint
  LANGUAGE sql IMMUTABLE AS $$
  SELECT COALESCE(l.closed_work_hold, l.amount)
$$;
