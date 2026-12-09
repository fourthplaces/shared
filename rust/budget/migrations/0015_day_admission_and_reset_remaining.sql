-- Share one single-statement active-generation + carried-purchase derivation between
-- `budget.day_verdict` (`p_include_future = true`, preserving `<>` midnight clock-skew safety)
-- and `Reads::admission(Scope::PayerDay)` (`p_include_future = false`, so dated reads only carry
-- earlier periods `<` and never mutate past days), and expose signed remaining headroom via
-- `budget.reset_budget_period_signed` while keeping `budget.reset_budget_period` backward-compatible
-- for overlapping binaries during rolling deploys.

CREATE FUNCTION budget.day_admission(
  p_payer uuid,
  p_day date,
  p_include_future boolean
)
RETURNS TABLE (o_spent_micro_usd numeric, o_unconfirmed_micro_usd numeric)
LANGUAGE sql AS $$
  WITH day_row AS (
    SELECT d.generation, d.spent_micro_usd, d.unconfirmed_micro_usd
      FROM budget.payer_day d
     WHERE d.payer = p_payer AND d.day = p_day
  ),
  active AS (
    SELECT COALESCE((SELECT generation FROM day_row), 0) AS gen,
           COALESCE((SELECT spent_micro_usd FROM day_row), 0::numeric) AS day_spent,
           COALESCE((SELECT unconfirmed_micro_usd FROM day_row), 0::numeric) AS day_unconf
  ),
  gen_charges AS (
    SELECT COALESCE(SUM(rc.counted_micro_usd), 0::numeric) AS spent,
           COALESCE(SUM(rc.unconfirmed_micro_usd), 0::numeric) AS unconf
      FROM budget.reservation_charge rc
      CROSS JOIN active a
     WHERE a.gen > 0
       AND rc.payer = p_payer
       AND rc.day = p_day
       AND rc.generation = a.gen
  ),
  carried AS (
    SELECT COALESCE(SUM(r.held_micro_usd), 0::numeric) AS held
      FROM budget.reservation r
      CROSS JOIN active a
     WHERE r.payer = p_payer
       AND r.hold_kind = 'purchase'
       AND (r.charge IS NULL OR r.charge = 'unknown')
       AND CASE
             WHEN p_include_future THEN (r.day, r.generation) <> (p_day, a.gen)
             ELSE (r.day, r.generation) < (p_day, a.gen)
           END
  )
  SELECT (CASE WHEN a.gen > 0 THEN gc.spent ELSE a.day_spent END) + c.held,
         (CASE WHEN a.gen > 0 THEN gc.unconf ELSE a.day_unconf END) + c.held
    FROM active a
    CROSS JOIN gen_charges gc
    CROSS JOIN carried c;
$$;

CREATE OR REPLACE FUNCTION budget.day_verdict(p_payer uuid, p_day date, p_amount bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict;
  v_pay budget.payer;
  v_d_spent numeric;
  v_d_unconf numeric;
BEGIN
  v.outcome := 'ok';
  SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'payer % does not exist', p_payer USING ERRCODE = 'XX001';
  END IF;
  IF v_pay.day_cap_kind <> 'limited' THEN RETURN v; END IF;

  -- Live admission includes all other-period open purchases (`p_include_future = true`) so a
  -- worker whose clock lags behind UTC midnight cannot bypass a newer day's open purchase.
  SELECT a.o_spent_micro_usd, a.o_unconfirmed_micro_usd
    INTO v_d_spent, v_d_unconf
    FROM budget.day_admission(p_payer, p_day, true) a;

  IF v_d_spent + p_amount > v_pay.day_cap_micro_usd::numeric THEN
    v.outcome := 'exhausted';
    v.lim := 'payer_day';
    v.cap := v_pay.day_cap_micro_usd;
    v.spent := v_d_spent;
    v.unconfirmed := v_d_unconf;
  END IF;
  RETURN v;
END $$;

CREATE FUNCTION budget.reset_budget_period_signed(
  p_payer uuid,
  p_expected_period text,
  p_now timestamptz
)
RETURNS TABLE (
  o_outcome text,
  o_period text,
  o_cap bigint
)
LANGUAGE plpgsql AS $$
DECLARE
  v_pay budget.payer;
  v_today date;
  v_gen integer;
BEGIN
  v_today := (p_now AT TIME ZONE 'UTC')::date;

  SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer FOR SHARE;
  IF NOT FOUND THEN
    o_outcome := 'no_limit'; o_period := NULL; o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  IF v_pay.day_cap_kind <> 'limited' OR v_pay.day_cap_micro_usd IS NULL
     OR v_pay.day_cap_micro_usd <= 0 THEN
    o_outcome := 'no_limit'; o_period := NULL; o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  INSERT INTO budget.payer_day (payer, day)
    VALUES (p_payer, v_today)
    ON CONFLICT (payer, day) DO NOTHING;

  SELECT generation INTO v_gen
    FROM budget.payer_day WHERE payer = p_payer AND day = v_today
  FOR UPDATE;

  IF p_expected_period IS DISTINCT FROM (v_today::text || '|' || v_gen::text) THEN
    o_outcome := 'period_changed';
    o_period := v_today::text || '|' || v_gen::text;
    o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  UPDATE budget.payer_day SET generation = generation + 1
   WHERE payer = p_payer AND day = v_today;

  o_outcome := 'reset';
  o_period := v_today::text || '|' || (v_gen + 1)::text;
  -- Signed remaining headroom: negative when carried outstanding purchases exceed day_cap.
  o_cap := (v_pay.day_cap_micro_usd::numeric - budget.outstanding_purchases(p_payer, v_today, v_gen + 1))::bigint;
  RETURN NEXT;
END $$;
