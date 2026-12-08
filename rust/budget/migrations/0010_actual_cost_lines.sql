-- budget step 10: actual-cost lines.
--
-- An actual-cost line bills the caller's full true share with zero absorbed, so the payer pays
-- exactly what the work cost rather than being capped at the set-aside amount. The set-aside
-- and held-counter logic are identical to a legacy capped line; only the billing formula differs.
--
-- New column:
--   budget.line.actual_cost  boolean NOT NULL DEFAULT false
--     false = legacy capped (absorbed takes overruns), true = actual-cost (share billed in full).
--     Existing rows default to false; their billing behaviour is unchanged.
--
-- CHECK update:
--   The existing unnamed CHECK (billed <= amount) is located by its definition in pg_constraint
--   and replaced with the named CHECK line_actual_cost_bills_uncapped
--   (actual_cost OR billed <= amount) so actual-cost lines can bill beyond the set-aside amount.
--
-- New trigger function and trigger:
--   budget.guard_actual_cost_line() — guards actual_cost immutability, in the same style as
--   the existing guard_line trigger; the existing guard_line trigger is left untouched.
--   The function is new, so to_regproc('budget.guard_actual_cost_line') is the has_run sentinel.

ALTER TABLE budget.line ADD COLUMN actual_cost boolean NOT NULL DEFAULT false;

-- Find the auto-generated name of the CHECK (billed <= amount) constraint (Postgres names it
-- line_check1 when it is the second table-level check on budget.line, but we look it up by
-- definition so the migration is not fragile to any naming assumption) and drop it.
DO $$
DECLARE
  v_name name;
BEGIN
  SELECT conname INTO STRICT v_name
    FROM pg_constraint
   WHERE conrelid = 'budget.line'::regclass
     AND contype   = 'c'
     AND pg_get_constraintdef(oid) LIKE '%billed <= amount%';
  EXECUTE format('ALTER TABLE budget.line DROP CONSTRAINT %I', v_name);
END $$;

-- Named replacement: legacy lines keep the original cap; actual-cost lines may bill > amount.
ALTER TABLE budget.line
  ADD CONSTRAINT line_actual_cost_bills_uncapped
  CHECK (actual_cost OR billed <= amount);

-- Guard actual_cost immutability.  The existing line_guard trigger covers the other immutable
-- columns; a separate trigger function keeps the original guard untouched and gives has_run a
-- new, unambiguous name to probe.
CREATE FUNCTION budget.guard_actual_cost_line() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    RAISE EXCEPTION 'a line is never deleted' USING ERRCODE = '23514';
  END IF;
  IF NEW.actual_cost <> OLD.actual_cost THEN
    RAISE EXCEPTION 'line.actual_cost is immutable' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;

CREATE TRIGGER line_actual_cost_guard
  BEFORE UPDATE OR DELETE ON budget.line
  FOR EACH ROW EXECUTE FUNCTION budget.guard_actual_cost_line();
