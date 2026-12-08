ALTER TABLE budget.reservation DROP CONSTRAINT reservation_hold_kind_check,
    ADD CONSTRAINT reservation_hold_kind_check CHECK (hold_kind IN ('split', 'flat', 'purchase'));

CREATE INDEX reservation_outstanding_purchase ON budget.reservation (payer)
    WHERE hold_kind = 'purchase' AND (charge IS NULL OR charge = 'unknown');

-- Earlier periods retain the eventual bill. Until it arrives the obligation still occupies room.
CREATE FUNCTION budget.outstanding_purchases(p_payer uuid, p_day date, p_generation integer)
RETURNS numeric LANGUAGE sql STABLE AS $$
    SELECT coalesce(sum(held_micro_usd), 0) FROM budget.reservation
     WHERE payer = p_payer AND (day, generation) <> (p_day, p_generation)
       AND hold_kind = 'purchase' AND (charge IS NULL OR charge = 'unknown')
$$;

CREATE OR REPLACE FUNCTION budget.day_verdict(p_payer uuid, p_day date, p_amount bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_pay budget.payer;
  v_carried numeric; v_gen integer; v_d_spent numeric; v_d_unconf numeric;
BEGIN
  v.outcome := 'ok';
  SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'payer % does not exist', p_payer USING ERRCODE = 'XX001';
  END IF;
  IF v_pay.day_cap_kind <> 'limited' THEN RETURN v; END IF;

  -- Read active generation and whole-day counter from payer_day.
  SELECT generation, spent_micro_usd, unconfirmed_micro_usd INTO v_gen, v_d_spent, v_d_unconf
    FROM budget.payer_day WHERE payer = p_payer AND day = p_day;
  IF NOT FOUND THEN
    -- Lazy empty day: no spending yet, generation is implicitly 0.
    v_gen := 0; v_d_spent := 0; v_d_unconf := 0;
  END IF;

  IF v_gen > 0 THEN
    -- Post-reset: recompute from the view's one derivation for the active generation only.
    SELECT COALESCE(SUM(counted_micro_usd), 0), COALESCE(SUM(unconfirmed_micro_usd), 0)
      INTO v_d_spent, v_d_unconf
      FROM budget.reservation_charge
     WHERE payer = p_payer AND day = p_day AND generation = v_gen;
  END IF;

  v_carried := budget.outstanding_purchases(p_payer, p_day, v_gen);
  v_d_spent := v_d_spent + v_carried;
  v_d_unconf := v_d_unconf + v_carried;
  IF v_d_spent + p_amount > v_pay.day_cap_micro_usd::numeric THEN
    v.outcome := 'exhausted'; v.lim := 'payer_day'; v.cap := v_pay.day_cap_micro_usd;
    v.spent := v_d_spent; v.unconfirmed := v_d_unconf;
  END IF;
  RETURN v;
END $$;

CREATE OR REPLACE FUNCTION budget.reset_budget_period(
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

  -- FOR SHARE prevents a concurrent cap change from racing past the eligibility check: a cap
  -- update needs FOR UPDATE on this row, so it blocks until this transaction commits.
  SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer FOR SHARE;
  IF NOT FOUND THEN
    o_outcome := 'no_limit'; o_period := NULL; o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  IF v_pay.day_cap_kind <> 'limited' OR v_pay.day_cap_micro_usd IS NULL
     OR v_pay.day_cap_micro_usd <= 0 THEN
    o_outcome := 'no_limit'; o_period := NULL; o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  -- Ensure a payer_day row exists for today before we lock it. If reserve() is running
  -- concurrently, one INSERT wins and the other sees ON CONFLICT DO NOTHING; the FOR UPDATE
  -- below then serialises both.
  INSERT INTO budget.payer_day (payer, day)
    VALUES (p_payer, v_today)
    ON CONFLICT (payer, day) DO NOTHING;

  -- Lock the row. FOUND is guaranteed because we just ensured it exists.
  SELECT generation INTO v_gen
    FROM budget.payer_day WHERE payer = p_payer AND day = v_today
  FOR UPDATE;

  -- Exact opaque token equality: any mismatch (wrong day, wrong generation, malformed) is
  -- period_changed so the caller re-reads. IS DISTINCT FROM treats NULL as not-matching.
  IF p_expected_period IS DISTINCT FROM (v_today::text || '|' || v_gen::text) THEN
    o_outcome := 'period_changed';
    o_period := v_today::text || '|' || v_gen::text;
    o_cap := 0; RETURN NEXT; RETURN;
  END IF;

  -- Advance the generation. Existing reservations retain their old generation tag; new ones will
  -- be tagged with the new generation by the reservation_before_insert trigger.
  UPDATE budget.payer_day SET generation = generation + 1
   WHERE payer = p_payer AND day = v_today;

  o_outcome := 'reset';
  o_period := v_today::text || '|' || (v_gen + 1)::text;
  o_cap := greatest(0, v_pay.day_cap_micro_usd - budget.outstanding_purchases(p_payer, v_today, v_gen + 1));
  RETURN NEXT;
END $$;

CREATE OR REPLACE FUNCTION budget.reserve(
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
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance OR
       ((p_hold_kind = 'purchase' OR v_row.hold_kind = 'purchase') AND
        (v_row.hold_kind IS DISTINCT FROM p_hold_kind OR v_row.meter IS DISTINCT FROM p_meter)) THEN
      o_outcome := 'owned_elsewhere';
    ELSE
      o_outcome := 'replayed'; o_charge := v_row.charge; o_charged := v_row.charged_micro_usd;
      o_held := v_row.held_micro_usd; o_hold_kind := v_row.hold_kind; o_ended := v_row.ended; o_recorded := v_row.recorded_micro_usd;
    END IF;
    RETURN NEXT; RETURN;
  END IF;

  -- Outstanding purchases compete across UTC days. Their owner takes the exclusive lock
  -- before choosing their admission day. Local calls share it, then take the usual counter locks.
  PERFORM FROM budget.payer WHERE payer = v_payer FOR SHARE;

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
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance OR
       ((p_hold_kind = 'purchase' OR v_row.hold_kind = 'purchase') AND
        (v_row.hold_kind IS DISTINCT FROM p_hold_kind OR v_row.meter IS DISTINCT FROM p_meter)) THEN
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
    IF v_row.payer <> v_payer OR v_row.allowance IS DISTINCT FROM v_allowance OR
       ((p_hold_kind = 'purchase' OR v_row.hold_kind = 'purchase') AND
        (v_row.hold_kind IS DISTINCT FROM p_hold_kind OR v_row.meter IS DISTINCT FROM p_meter)) THEN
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
