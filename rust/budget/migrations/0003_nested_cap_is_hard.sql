-- budget 0003: a run's own cap is a hard cap, even for a job that has started (founder 2026-10-20, "Go ahead with one and two.").
--
-- Step 0002 weighed every limit a started job meets at `limit + p_past`, a nested cap's own `max_micro_usd` included. That gave the
-- overshoot (the most a started job may pass a limit by: one number, $1 for the app) to every cap the job opens under itself, and a
-- cap opened for a run is the share the run was handed: a run given $0.13 could reach $1.13. The overshoot was approved once for the
-- job, against the limits the job has itself, the allowance and the payer's day. This step keeps it there and nowhere else.
--
-- A new file and not an edit of 0002, because `budget::pg::migrate` keys each step on something the step makes and would skip an
-- edited file on any database that already ran it. 0003 makes a function, `budget.meter_verdict`, and that is what the runner looks for.
-- Why the meter test is a function of its own and not one line less in `admission_verdict`: `meter_verdict` is handed the chain and the
-- amount and nothing else. It has no `p_past`, so a nested cap cannot be given the overshoot by a later edit that forgets which level
-- may take it; the rule is held by the signature. The order of the decision is 0002's, line for line: sealed, Overrun, Meter (leaf
-- upward), Allowance, PayerDay.

-- The nested caps of one call's chain, each weighed at its own limit and no further, deepest first, so the cap closest to the call names
-- the refusal. `ok` when every one has room. Reads only and takes no lock, like the decision that calls it, and VOLATILE (the default) for
-- the same reason: `reserve` calls it after taking the counter locks and relies on every statement taking a fresh snapshot.
-- A root cap has no `max_micro_usd` (the allowance is its bound), so it is not weighed here.
CREATE FUNCTION budget.meter_verdict(p_chain uuid[], p_amount bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_m budget.meter;
BEGIN
  v.outcome := 'ok';
  FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(p_chain) ORDER BY depth DESC LOOP
    IF v_m.max_micro_usd IS NOT NULL
       AND v_m.spent_micro_usd + p_amount > v_m.max_micro_usd::numeric THEN
      v.outcome := 'exhausted'; v.lim := 'meter'; v.cap := v_m.max_micro_usd;
      v.spent := v_m.spent_micro_usd; v.unconfirmed := v_m.unconfirmed_micro_usd;
      RETURN v;
    END IF;
  END LOOP;
  RETURN v;
END $$;

-- 0002's decision with the nested-cap test handed to `meter_verdict`. Everything else is 0002's: `p_past` still lifts the allowance and
-- the payer's day, and its NULL still means a plain call, weighed at the limit and stopped by an earlier overrun. The signature and the
-- return type are 0002's, so `reserve` and `room_for` keep calling it unchanged.
CREATE OR REPLACE FUNCTION budget.admission_verdict(
  p_ambient boolean, p_payer uuid, p_allowance uuid, p_meter uuid, p_day date, p_amount bigint, p_past bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_m budget.meter; v_pay budget.payer;
  v_a_spent numeric; v_a_unconf numeric; v_cap numeric; v_chain uuid[]; v_d_spent numeric; v_d_unconf numeric;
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
     AND v_d_spent + p_amount > v_pay.day_cap_micro_usd::numeric + COALESCE(p_past, 0) THEN
    v.outcome := 'exhausted'; v.lim := 'payer_day'; v.cap := v_pay.day_cap_micro_usd;
    v.spent := v_d_spent; v.unconfirmed := v_d_unconf;
    RETURN v;
  END IF;
  RETURN v;
END $$;
