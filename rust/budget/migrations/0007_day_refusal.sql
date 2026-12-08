-- budget 0007: the first daily-limit refusal of named work, kept for the next worker (docs/plans/v2/organs/budget.contract.md).
--
-- A library can save its own coarse ending for a refused call, and the process can die before the app records why. This row is
-- committed before the refusal reaches any caller, so the exact answer outlives the worker that heard it. It holds one observed
-- refusal, not running counters, and the first row stands: its day is the day admission decided, however late it is read. The
-- limit is always the payer's day, so it is not a column.
CREATE TABLE budget.day_refusal (
  root_meter uuid PRIMARY KEY REFERENCES budget.meter (meter),
  day date NOT NULL,
  cap_micro_usd bigint NOT NULL CHECK (cap_micro_usd >= 0),
  settled_micro_usd bigint NOT NULL CHECK (settled_micro_usd >= 0),
  unconfirmed_micro_usd bigint NOT NULL CHECK (unconfirmed_micro_usd >= 0),
  asked_micro_usd bigint NOT NULL CHECK (asked_micro_usd >= 0)
);

-- Nothing outlives a callback's work to read a row, so a row hangs only off the root of named work.
CREATE FUNCTION budget.guard_day_refusal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM 1 FROM budget.meter WHERE meter = NEW.root_meter AND parent IS NULL AND opened_by = 'named';
  IF NOT FOUND THEN
    RAISE EXCEPTION 'budget.day_refusal needs the root of named work, not meter %', NEW.root_meter USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER day_refusal_guard BEFORE INSERT ON budget.day_refusal
  FOR EACH ROW EXECUTE FUNCTION budget.guard_day_refusal();
