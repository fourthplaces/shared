-- budget 0002: started jobs (BUDGET-F8-PLAN.md sections 2.2 and 2.3).
--
-- "Does this hold fit?" was written inside `budget.reserve`. A start check that asks the same question without
-- buying anything would be a second copy of those four tests, and the two would drift: a check that says "room"
-- for a call `pay` then refuses. So the decision moves into ONE function, `budget.admission_verdict`, and `reserve`
-- and `room_for` both call it. The body of the decision is 0001's step 3, moved. Two things are new in it, and
-- both are for a job that has already started (`p_past`, the most a call may pass a limit by): the limit is
-- weighed at `limit + p_past`, and an overrun an earlier call caused is not a stop. A plain call passes NULL
-- and is weighed exactly as before.
--
-- The migration is written once, whole, so the Rust steps that follow it (the start check, then the line)
-- never edit a migration a database may already have run: `budget::pg::migrate` keys this step on
-- `budget.verdict` and would skip an edited file on any database that has the type.

-- What the decision says. `lim` and not `limit`, which is reserved. `outcome` is 'ok', 'sealed' or 'exhausted'
-- from `admission_verdict`; `room_for` adds 'unknown_payer' and 'unknown_meter'. The three numbers are
-- `numeric` because a counter is a sum and can exceed one bigint.
CREATE TYPE budget.verdict AS (
  outcome text, lim text, cap numeric, spent numeric, unconfirmed numeric, sealed_reason text);

-- The one decision, in the order 0001 had it: sealed (from the leaf), Overrun and Meter leaf upward, Allowance,
-- PayerDay. It is VOLATILE on purpose (the default): `reserve` calls it after taking the counter locks and
-- relies on every statement taking a fresh snapshot, and a STABLE function would read the snapshot of the
-- statement that called it, which began before the locks were granted.
--
-- It takes no lock and writes nothing, so the start check can call it with none held. A payer with no
-- payer_day row yet today has spent nothing today: that is zero, not a damaged ledger, and `reserve` has
-- always created the row before asking.
--
-- A row this function needs that is not there is the ledger lying (a meter always has its allowance, an
-- allowance its grant, an allowance and a meter their payer): it raises, as 0001 does for a missing grant,
-- because a NULL counter compared with `>` is NULL and would read as "no limit".
CREATE FUNCTION budget.admission_verdict(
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
    FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(v_chain) ORDER BY depth DESC LOOP
      IF v_m.max_micro_usd IS NOT NULL
         AND v_m.spent_micro_usd + p_amount > v_m.max_micro_usd::numeric + COALESCE(p_past, 0) THEN
        v.outcome := 'exhausted'; v.lim := 'meter'; v.cap := v_m.max_micro_usd;
        v.spent := v_m.spent_micro_usd; v.unconfirmed := v_m.unconfirmed_micro_usd;
        RETURN v;
      END IF;
    END LOOP;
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

-- The start check: "would a call of this amount be admitted right now?", at every level, asked of the same
-- decision `reserve` uses. Reads only: no lock, no row, not even the payer_day row `reserve` creates, so it can
-- never hold a writer up and it leaves the ledger as it found it. It resolves the route as `reserve` does
-- (step 0 there); an unknown payer or meter is an outcome here and not an exception, because the caller turns
-- each into its own typed answer.
CREATE FUNCTION budget.room_for(
  p_ambient boolean, p_payer uuid, p_meter uuid, p_amount bigint, p_now timestamptz)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_payer uuid; v_allowance uuid;
BEGIN
  IF p_ambient THEN
    PERFORM 1 FROM budget.payer WHERE payer = p_payer AND use_kind = 'ambient';
    IF NOT FOUND THEN v.outcome := 'unknown_payer'; RETURN v; END IF;
    v_payer := p_payer;
  ELSE
    SELECT m.allowance, a.payer INTO v_allowance, v_payer
      FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance WHERE m.meter = p_meter;
    IF NOT FOUND THEN v.outcome := 'unknown_meter'; RETURN v; END IF;
  END IF;
  RETURN budget.admission_verdict(
    p_ambient, v_payer, v_allowance, p_meter, (p_now AT TIME ZONE 'UTC')::date, p_amount, NULL);
END $$;

-- `reserve` with the decision moved out and one new parameter, `p_past`: NULL for a plain call. The old
-- nine-argument function goes, because a ten-argument function with a default would make a nine-argument call
-- ambiguous. Steps 0 to 2b and 4 to 5 are 0001's, line for line; the counter reads in step 2 became plain
-- locks (`PERFORM`) because step 3 now reads the counters itself, after the locks.
DROP FUNCTION budget.reserve(uuid, boolean, uuid, uuid, bigint, text, uuid, timestamptz, integer);

CREATE FUNCTION budget.reserve(
  p_id uuid, p_ambient boolean, p_payer uuid, p_meter uuid,
  p_amount bigint, p_hold_kind text, p_attempt uuid, p_now timestamptz, p_lock_timeout_ms integer, p_past bigint)
RETURNS TABLE (
  o_outcome text,
  o_charge text, o_charged bigint, o_held bigint, o_hold_kind text, o_ended text, o_recorded bigint,
  o_limit text, o_cap numeric, o_spent numeric, o_unconfirmed numeric,
  o_sealed_reason text,
  o_wait_allowance_ms double precision, o_wait_meter_ms double precision, o_wait_day_ms double precision)
LANGUAGE plpgsql AS $$
DECLARE
  v_payer uuid; v_allowance uuid; v_day date := (p_now AT TIME ZONE 'UTC')::date;
  v_row budget.reservation; v_v budget.verdict; v_chain uuid[]; t0 timestamptz; n integer; i integer;
BEGIN
  PERFORM set_config('lock_timeout', p_lock_timeout_ms::text || 'ms', true);
  o_wait_allowance_ms := 0; o_wait_meter_ms := 0; o_wait_day_ms := 0;

  -- 0. pre: the payer exists (UnknownPayer), the meter exists (UnknownMeter): plain reads, no lock.
  IF p_ambient THEN
    PERFORM 1 FROM budget.payer WHERE payer = p_payer AND use_kind = 'ambient';
    IF NOT FOUND THEN o_outcome := 'unknown_payer'; RETURN NEXT; RETURN; END IF;
    v_payer := p_payer;
  ELSE
    SELECT m.allowance, a.payer INTO v_allowance, v_payer
      FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance WHERE m.meter = p_meter;
    IF NOT FOUND THEN o_outcome := 'unknown_meter'; RETURN NEXT; RETURN; END IF;
  END IF;

  -- 1. Rule I: identity before lifecycle or any cap. The row's owner is (payer, allowance).
  SELECT * INTO v_row FROM budget.reservation WHERE id = p_id;
  IF FOUND THEN
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance THEN
      o_outcome := 'owned_elsewhere';
    ELSE
      o_outcome := 'replayed'; o_charge := v_row.charge; o_charged := v_row.charged_micro_usd;
      o_held := v_row.held_micro_usd; o_hold_kind := v_row.hold_kind; o_ended := v_row.ended; o_recorded := v_row.recorded_micro_usd;
    END IF;
    RETURN NEXT; RETURN;
  END IF;

  -- 2. the counter locks, in lock order: allowance, the meter chain root to leaf, payer_day.
  IF NOT p_ambient THEN
    v_chain := budget.meter_chain(p_meter);
    t0 := clock_timestamp();
    PERFORM 1 FROM budget.allowance WHERE allowance = v_allowance FOR NO KEY UPDATE;
    o_wait_allowance_ms := budget.ms_since(t0);
    t0 := clock_timestamp();
    FOR i IN 1..array_length(v_chain, 1) LOOP
      PERFORM 1 FROM budget.meter WHERE meter = v_chain[i] FOR NO KEY UPDATE;
    END LOOP;
    o_wait_meter_ms := budget.ms_since(t0);
  END IF;
  t0 := clock_timestamp();
  INSERT INTO budget.payer_day (payer, day) VALUES (v_payer, v_day) ON CONFLICT (payer, day) DO NOTHING;
  PERFORM 1 FROM budget.payer_day WHERE payer = v_payer AND day = v_day FOR NO KEY UPDATE;
  o_wait_day_ms := budget.ms_since(t0);

  -- 2b. Rule I again, under the locks. A racer on the same key that waited behind the first one meets
  -- its committed row here and is told `replayed`, not refused for the money that row holds. The
  -- first racer committed before it released these locks, and this statement takes a fresh snapshot.
  SELECT * INTO v_row FROM budget.reservation WHERE id = p_id;
  IF FOUND THEN
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance THEN
      o_outcome := 'owned_elsewhere';
    ELSE
      o_outcome := 'replayed'; o_charge := v_row.charge; o_charged := v_row.charged_micro_usd;
      o_held := v_row.held_micro_usd; o_hold_kind := v_row.hold_kind; o_ended := v_row.ended; o_recorded := v_row.recorded_micro_usd;
    END IF;
    RETURN NEXT; RETURN;
  END IF;

  -- 3. does the call fit? The one decision, shared with the start check (`budget.room_for`). A refusal
  -- keeps the verdict's own words: 'sealed' and 'exhausted' are also reserve's outcomes.
  v_v := budget.admission_verdict(p_ambient, v_payer, v_allowance, p_meter, v_day, p_amount, p_past);
  IF v_v.outcome <> 'ok' THEN
    o_outcome := v_v.outcome; o_limit := v_v.lim; o_cap := v_v.cap; o_spent := v_v.spent;
    o_unconfirmed := v_v.unconfirmed; o_sealed_reason := v_v.sealed_reason;
    RETURN NEXT; RETURN;
  END IF;

  -- 4. THE INSERT DECIDES THE COUNTERS. It runs after the locks and BEFORE any counter update; the
  -- counter updates run only when it inserted a row (a tombstone takes no counter lock).
  INSERT INTO budget.reservation (id, payer, allowance, meter, day, held_micro_usd, hold_kind, attempt, created_at)
  VALUES (p_id, v_payer, v_allowance, p_meter, v_day, p_amount, p_hold_kind, p_attempt, p_now)
  ON CONFLICT (id) DO NOTHING;
  GET DIAGNOSTICS n = ROW_COUNT;
  IF n = 0 THEN
    SELECT * INTO v_row FROM budget.reservation WHERE id = p_id;
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance THEN
      o_outcome := 'owned_elsewhere';
    ELSE
      o_outcome := 'replayed'; o_charge := v_row.charge; o_charged := v_row.charged_micro_usd;
      o_held := v_row.held_micro_usd; o_hold_kind := v_row.hold_kind; o_ended := v_row.ended; o_recorded := v_row.recorded_micro_usd;
    END IF;
    RETURN NEXT; RETURN;
  END IF;
  IF NOT p_ambient THEN
    UPDATE budget.allowance SET spent_micro_usd = spent_micro_usd + p_amount, unconfirmed_micro_usd = unconfirmed_micro_usd + p_amount
      WHERE allowance = v_allowance;
    UPDATE budget.meter SET spent_micro_usd = spent_micro_usd + p_amount, unconfirmed_micro_usd = unconfirmed_micro_usd + p_amount
      WHERE meter = ANY(v_chain);
  END IF;
  UPDATE budget.payer_day SET spent_micro_usd = spent_micro_usd + p_amount, unconfirmed_micro_usd = unconfirmed_micro_usd + p_amount
    WHERE payer = v_payer AND day = v_day;
  o_outcome := 'admitted'; o_held := p_amount;
  RETURN NEXT;
END $$;
