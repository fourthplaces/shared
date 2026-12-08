-- budget 0005: a workspace day never borrows the allowance overshoot.

-- A payer day is a hard admission boundary, including started jobs. No overshoot parameter.
-- Reserve holds and unknown costs keep their UTC reservation day; actual provider overruns are
-- still recorded in full at settlement. This guarantees admission, not an external price bound.
CREATE FUNCTION budget.day_verdict(p_payer uuid, p_day date, p_amount bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_pay budget.payer; v_d_spent numeric; v_d_unconf numeric;
BEGIN
  v.outcome := 'ok';
  SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'payer % does not exist', p_payer USING ERRCODE = 'XX001';
  END IF;
  SELECT spent_micro_usd, unconfirmed_micro_usd INTO v_d_spent, v_d_unconf
    FROM budget.payer_day WHERE payer = p_payer AND day = p_day;
  IF NOT FOUND THEN
    v_d_spent := 0; v_d_unconf := 0;
  END IF;
  IF v_pay.day_cap_kind = 'limited'
     AND v_d_spent + p_amount > v_pay.day_cap_micro_usd::numeric THEN
    v.outcome := 'exhausted'; v.lim := 'payer_day'; v.cap := v_pay.day_cap_micro_usd;
    v.spent := v_d_spent; v.unconfirmed := v_d_unconf;
    RETURN v;
  END IF;
  RETURN v;
END $$;

CREATE OR REPLACE FUNCTION budget.admission_verdict(
  p_ambient boolean, p_payer uuid, p_allowance uuid, p_meter uuid, p_day date, p_amount bigint, p_past bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_m budget.meter;
  v_a_spent numeric; v_a_unconf numeric; v_cap numeric; v_chain uuid[];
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
    SELECT spent_micro_usd, unconfirmed_micro_usd INTO v_a_spent, v_a_unconf
      FROM budget.allowance WHERE allowance = p_allowance;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'allowance % does not exist', p_allowance USING ERRCODE = 'XX001';
    END IF;
    v_chain := budget.meter_chain(p_meter);
    FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(v_chain) ORDER BY depth DESC LOOP
      -- A job that has started is weighed only at its line: a call billed above its hold (an overrun) would
      -- otherwise end it at its next call, which is the half-done job this exists to prevent. The excess is
      -- already counted in `spent`, so the line bounds it.
      IF v_m.overrun_at IS NOT NULL AND p_past IS NULL THEN
        v.outcome := 'exhausted'; v.lim := 'overrun';
        v.cap := COALESCE(v_m.max_micro_usd, LEAST(v_cap, 9223372036854775807::numeric));
        v.spent := v_m.spent_micro_usd; v.unconfirmed := v_m.unconfirmed_micro_usd;
        RETURN v;
      END IF;
    END LOOP;
    -- A nested cap is weighed at its own limit for every call, a started job's included: it takes no `p_past`.
    v := budget.meter_verdict(v_chain, p_amount);
    IF v.outcome <> 'ok' THEN
      RETURN v;
    END IF;
    IF v_a_spent + p_amount > v_cap + COALESCE(p_past, 0) THEN
      v.outcome := 'exhausted'; v.lim := 'allowance';
      v.cap := LEAST(v_cap, 9223372036854775807::numeric);
      v.spent := v_a_spent; v.unconfirmed := v_a_unconf;
      RETURN v;
    END IF;
  END IF;
  RETURN budget.day_verdict(p_payer, p_day, p_amount);
END $$;
