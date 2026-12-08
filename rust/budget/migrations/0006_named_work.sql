-- budget 0006: work that outlives one worker (docs/plans/v2/organs/budget.contract.md).
--
-- A callback cap ends when its closure returns. Named work is saved by its caller and recovered by the next
-- worker, so one column says which lifetime a row has. `callback` is the truth for every row already here and
-- for every insert by a binary older than this file, so the default reads no history wrongly.
--
-- Named work is closed only by its own `close`, under current authority, and that seal is `finished`. The
-- check makes a sweep of named work impossible in the table itself: `seal_swept` refuses first in this build,
-- and a binary older than this file, whose sweep knows nothing of `opened_by`, fails loudly here instead of
-- closing funding another worker is using.
ALTER TABLE budget.meter
  ADD COLUMN opened_by text NOT NULL DEFAULT 'callback' CHECK (opened_by IN ('callback', 'named')),
  ADD CONSTRAINT meter_named_work_is_never_swept CHECK (NOT (opened_by = 'named' AND sealed_reason = 'swept'));

-- Who owns a row's end and how much it was given are fixed when it is opened: a recovered scope that could take
-- a new limit would be a new grant of money. `UPDATE OF` keeps this off the reserve path, which updates only
-- counters. This function is also what `budget::pg::migrate` asks after, because a column cannot be asked for.
CREATE FUNCTION budget.guard_meter_lifecycle() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.opened_by <> OLD.opened_by THEN
    RAISE EXCEPTION 'meter.opened_by is immutable' USING ERRCODE = '23514';
  END IF;
  IF NEW.max_micro_usd IS DISTINCT FROM OLD.max_micro_usd THEN
    RAISE EXCEPTION 'meter.max_micro_usd is immutable' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER meter_lifecycle_guard BEFORE UPDATE OF opened_by, max_micro_usd ON budget.meter
  FOR EACH ROW EXECUTE FUNCTION budget.guard_meter_lifecycle();
