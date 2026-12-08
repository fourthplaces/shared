-- budget 0009: soft allocation.
--
-- A hard allowance (opened with `CapLedger::allowance`) stops calls once the total reaches its cap.
-- A soft allocation (opened with `CapLedger::allocation`) is a TARGET: `pay`/`pay_once` succeed past
-- it, and `Spend::should_wind_down` signals when the counted total has reached the target.
--
-- One column, `is_soft`, records which kind each allowance is. `admission_verdict` skips the
-- allowance limit check for soft allowances: they never refuse a call, only signal.
--
-- `guard_allowance_mode` prevents the mode from changing once a row is written: a hard cap cannot
-- become a soft allocation and vice versa. It is also the sentinel `has_run` looks for to decide
-- whether this step ran (a column cannot be queried by `to_regclass`/`to_regproc`).

ALTER TABLE budget.allowance
    ADD COLUMN is_soft BOOLEAN NOT NULL DEFAULT FALSE;

-- A trigger that refuses any UPDATE that would change `is_soft`. The column is set once at INSERT
-- and is never updated: the kind of an allowance is fixed when it is created.
CREATE FUNCTION budget.guard_allowance_mode()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.is_soft IS DISTINCT FROM OLD.is_soft THEN
    RAISE EXCEPTION 'allowance mode (is_soft) cannot change once set'
      USING ERRCODE = 'check_violation';
  END IF;
  RETURN NEW;
END;
$$;

CREATE TRIGGER guard_allowance_mode
  BEFORE UPDATE ON budget.allowance
  FOR EACH ROW EXECUTE FUNCTION budget.guard_allowance_mode();

-- Replace `admission_verdict` to skip the allowance limit check when `is_soft = TRUE`, and to
-- skip the overrun stop on the root meter of a soft allocation. The payer-day cap and all named
-- nested meter caps remain hard.
CREATE OR REPLACE FUNCTION budget.admission_verdict(
  p_ambient boolean, p_payer uuid, p_allowance uuid, p_meter uuid, p_day date, p_amount bigint, p_past bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_m budget.meter;
  v_a_spent numeric; v_a_unconf numeric; v_cap numeric; v_a_is_soft boolean; v_chain uuid[];
BEGIN
  v.outcome := 'ok';
  IF NOT p_ambient THEN
    SELECT * INTO v_m FROM budget.meter WHERE meter = p_meter;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'meter % does not exist', p_meter USING ERRCODE = 'XX001';
    END IF;
    IF v_m.state = 'sealed' THEN
      v.outcome := 'sealed'; v.sealed_reason := v_m.sealed_reason; RETURN v;
    END IF;
    SELECT max_micro_usd INTO v_cap FROM budget.allowance_cap WHERE allowance = p_allowance;
    IF v_cap IS NULL THEN
      -- a missing cap is never "no cap": the API cannot make an allowance without its opening grant
      RAISE EXCEPTION 'allowance % has no grant', p_allowance USING ERRCODE = 'XX001';
    END IF;
    SELECT spent_micro_usd, unconfirmed_micro_usd, is_soft INTO v_a_spent, v_a_unconf, v_a_is_soft
      FROM budget.allowance WHERE allowance = p_allowance;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'allowance % does not exist', p_allowance USING ERRCODE = 'XX001';
    END IF;
    v_chain := budget.meter_chain(p_meter);
    FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(v_chain) ORDER BY depth DESC LOOP
      -- For a soft allocation, overrun on the root meter (parent IS NULL) is a target overage,
      -- not a stop: required work must continue. Named nested caps still enforce their limits.
      IF v_m.overrun_at IS NOT NULL AND p_past IS NULL
         AND NOT (v_a_is_soft AND v_m.parent IS NULL) THEN
        v.outcome := 'exhausted'; v.lim := 'overrun';
        v.cap := COALESCE(v_m.max_micro_usd, LEAST(v_cap, 9223372036854775807::numeric));
        v.spent := v_m.spent_micro_usd; v.unconfirmed := v_m.unconfirmed_micro_usd;
        RETURN v;
      END IF;
    END LOOP;
    v := budget.meter_verdict(v_chain, p_amount);
    IF v.outcome <> 'ok' THEN
      RETURN v;
    END IF;
    -- Soft allocations are targets, not hard stops: skip the allowance limit check.
    IF NOT v_a_is_soft AND v_a_spent + p_amount > v_cap + COALESCE(p_past, 0) THEN
      v.outcome := 'exhausted'; v.lim := 'allowance';
      v.cap := LEAST(v_cap, 9223372036854775807::numeric);
      v.spent := v_a_spent; v.unconfirmed := v_a_unconf;
      RETURN v;
    END IF;
  END IF;
  RETURN budget.day_verdict(p_payer, p_day, p_amount);
END;
$$;
