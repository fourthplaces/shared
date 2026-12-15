-- budget 0016: shard daily counters for `day_cap_kind = 'unmetered'` payers across 32 rows
-- (`budget.payer_day_shard`) so high-concurrency unmetered payers (such as `ops_payer`) do not
-- serialize every reserve/settle/void on a single `budget.payer_day` row.
--
-- `day_cap_kind = 'limited'` payers stay on the single `budget.payer_day` row unchanged (strict
-- daily cap enforcement, UTC midnight rollover, `reset_budget_period`, carried purchases).
-- Each reservation records its immutable `day_shard` (`NULL` = `budget.payer_day`, `0..31` =
-- `budget.payer_day_shard`), so `settle` and `void` always update the exact row `reserve` wrote
-- even if an admin changes `day_cap_kind` mid-day. `day_admission`, `audit`, and `today` sum both
-- tables cleanly so conservation (L2) holds across every cap transition.

CREATE TABLE budget.payer_day_shard (
  payer uuid NOT NULL REFERENCES budget.payer,
  day date NOT NULL,
  shard smallint NOT NULL CHECK (shard BETWEEN 0 AND 31),
  spent_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (spent_micro_usd >= 0),
  unconfirmed_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (unconfirmed_micro_usd BETWEEN 0 AND spent_micro_usd),
  ambient_overrun_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (ambient_overrun_micro_usd >= 0),
  PRIMARY KEY (payer, day, shard)
);

CREATE INDEX payer_day_shard_day_idx ON budget.payer_day_shard (day);

ALTER TABLE budget.reservation ADD COLUMN day_shard smallint;
ALTER TABLE budget.reservation
  ADD CONSTRAINT reservation_day_shard_check
  CHECK (day_shard IS NULL OR day_shard BETWEEN 0 AND 31) NOT VALID;
ALTER TABLE budget.reservation VALIDATE CONSTRAINT reservation_day_shard_check;

CREATE OR REPLACE FUNCTION budget.guard_reservation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    IF NEW.meter IS NULL AND (SELECT use_kind FROM budget.payer WHERE payer = NEW.payer) IS DISTINCT FROM 'ambient' THEN
      RAISE EXCEPTION 'a meterless reservation must name an ambient payer' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
  END IF;
  IF NEW.id <> OLD.id OR NEW.payer <> OLD.payer OR NEW.allowance IS DISTINCT FROM OLD.allowance
     OR NEW.meter IS DISTINCT FROM OLD.meter
     OR NEW.day <> OLD.day OR NEW.day_shard IS DISTINCT FROM OLD.day_shard
     OR NEW.held_micro_usd <> OLD.held_micro_usd
     OR NEW.hold_kind IS DISTINCT FROM OLD.hold_kind OR NEW.attempt IS DISTINCT FROM OLD.attempt
     OR NEW.created_at <> OLD.created_at THEN
    RAISE EXCEPTION 'reservation route and hold columns are immutable' USING ERRCODE = '23514';
  END IF;
  -- Only an open row closes, and only a closed `unknown` row may change again (a correction).
  IF OLD.charge IS NOT NULL AND OLD.charge <> 'unknown' AND NEW IS DISTINCT FROM OLD THEN
    RAISE EXCEPTION 'a final reservation never changes' USING ERRCODE = '23514';
  END IF;
  IF OLD.charge = 'unknown' AND NEW.charge NOT IN ('unknown','stated','unclaimed') THEN
    RAISE EXCEPTION 'an unknown reservation corrects to stated or unclaimed only' USING ERRCODE = '23514';
  END IF;
  IF OLD.ended IS NOT NULL AND NEW.ended IS DISTINCT FROM OLD.ended
     AND NOT (OLD.ended = 'lost' AND NEW.ended IN ('ok','err')) THEN
    RAISE EXCEPTION 'reservation.ended is written once; only lost may become ok or err' USING ERRCODE = '23514';
  END IF;
  IF OLD.listed IS NOT NULL AND NEW.listed IS DISTINCT FROM OLD.listed THEN
    RAISE EXCEPTION 'reservation.listed is written once' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION budget.day_admission(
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
  shard_sum AS (
    SELECT COALESCE(SUM(s.spent_micro_usd), 0::numeric) AS spent,
           COALESCE(SUM(s.unconfirmed_micro_usd), 0::numeric) AS unconf
      FROM budget.payer_day_shard s
     WHERE s.payer = p_payer AND s.day = p_day
  ),
  active AS (
    SELECT COALESCE((SELECT generation FROM day_row), 0) AS gen,
           COALESCE((SELECT spent_micro_usd FROM day_row), 0::numeric)
             + (SELECT spent FROM shard_sum) AS day_spent,
           COALESCE((SELECT unconfirmed_micro_usd FROM day_row), 0::numeric)
             + (SELECT unconf FROM shard_sum) AS day_unconf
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
  v_cap_kind text; v_shard smallint;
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
  -- Reading `day_cap_kind` under FOR SHARE also prevents `set_day_cap` from flipping between
  -- `limited` (single `payer_day` row) and `unmetered` (sharded `payer_day_shard`) mid-reserve.
  SELECT day_cap_kind INTO v_cap_kind FROM budget.payer WHERE payer = v_payer FOR SHARE;

  -- 2. the counter locks, in lock order: allowance, the meter chain root to leaf, payer_day (or payer_day_shard).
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
  IF v_cap_kind = 'unmetered' THEN
    -- Deterministic shard from `p_id` (bitwise mask avoids abs(INT_MIN) overflow), so concurrent
    -- racers on the same idempotency key serialize on the exact same shard and meet at step 2b.
    v_shard := (hashtext(p_id::text) & 31)::smallint;
    INSERT INTO budget.payer_day_shard (payer, day, shard)
    VALUES (v_payer, v_day, v_shard) ON CONFLICT (payer, day, shard) DO NOTHING;
    PERFORM 1 FROM budget.payer_day_shard
     WHERE payer = v_payer AND day = v_day AND shard = v_shard FOR NO KEY UPDATE;
  ELSE
    v_shard := NULL;
    INSERT INTO budget.payer_day (payer, day) VALUES (v_payer, v_day) ON CONFLICT (payer, day) DO NOTHING;
    PERFORM 1 FROM budget.payer_day WHERE payer = v_payer AND day = v_day FOR NO KEY UPDATE;
  END IF;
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
  INSERT INTO budget.reservation (id, payer, allowance, meter, day, day_shard, held_micro_usd, hold_kind, attempt, created_at)
  VALUES (p_id, v_payer, v_allowance, p_meter, v_day, v_shard, p_amount, p_hold_kind, p_attempt, p_now)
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
  IF v_shard IS NOT NULL THEN
    UPDATE budget.payer_day_shard
       SET spent_micro_usd = spent_micro_usd + p_amount,
           unconfirmed_micro_usd = unconfirmed_micro_usd + p_amount
     WHERE payer = v_payer AND day = v_day AND shard = v_shard;
  ELSE
    UPDATE budget.payer_day
       SET spent_micro_usd = spent_micro_usd + p_amount,
           unconfirmed_micro_usd = unconfirmed_micro_usd + p_amount
     WHERE payer = v_payer AND day = v_day;
  END IF;
  o_outcome := 'admitted'; o_held := p_amount;
  RETURN NEXT;
END $$;

CREATE OR REPLACE FUNCTION budget.settle(
  p_id uuid, p_kind text, p_cost bigint, p_listed boolean, p_delivery text, p_returned text,
  p_ended text, p_now timestamptz, p_lock_timeout_ms integer)
RETURNS TABLE (
  o_outcome text, o_held bigint, o_charged bigint,
  o_wait_allowance_ms double precision, o_wait_meter_ms double precision, o_wait_day_ms double precision)
LANGUAGE plpgsql AS $$
DECLARE
  v budget.reservation; ans record; t0 timestamptz; n integer; excess numeric; v_chain uuid[]; i integer;
  v_kind_after text;
BEGIN
  PERFORM set_config('lock_timeout', p_lock_timeout_ms::text || 'ms', true);
  o_wait_allowance_ms := 0; o_wait_meter_ms := 0; o_wait_day_ms := 0;
  IF p_kind = 'stated' THEN
    IF p_cost IS NULL OR p_listed IS NULL OR p_ended IS NOT NULL
       OR p_delivery IS NULL OR p_delivery NOT IN ('received','unreceived')
       OR p_returned IS NULL OR p_returned NOT IN ('ok','err') THEN
      RAISE EXCEPTION 'settle %: a stated settle takes cost, listed, delivery and returned, and no ended', p_id USING ERRCODE = '22023';
    END IF;
  ELSIF p_kind = 'unknown' THEN
    IF p_ended IS NULL OR p_cost IS NOT NULL OR p_listed IS NOT NULL
       OR p_delivery IS NOT NULL OR p_returned IS NOT NULL THEN
      RAISE EXCEPTION 'settle %: an unknown settle takes ended and nothing else', p_id USING ERRCODE = '22023';
    END IF;
  ELSE
    RAISE EXCEPTION 'settle %: unknown kind %', p_id, p_kind USING ERRCODE = '22023';
  END IF;
  SELECT * INTO v FROM budget.reservation WHERE id = p_id;
  IF NOT FOUND THEN
    o_outcome := 'unknown_reservation'; RETURN NEXT; RETURN;
  END IF;

  IF (v.charge IS NOT NULL AND v.charge <> 'unknown') OR (v.charge = 'unknown' AND p_kind = 'unknown') THEN
    SELECT * INTO ans FROM budget.final_answer(v, p_kind, p_cost, p_returned);
    o_outcome := ans.o_outcome; o_held := v.held_micro_usd; o_charged := ans.o_charged; RETURN NEXT; RETURN;
  END IF;

  IF p_kind = 'unknown' THEN
    UPDATE budget.reservation SET charge = 'unknown', ended = p_ended, settled_at = p_now
      WHERE id = p_id AND charge IS NULL;
    GET DIAGNOSTICS n = ROW_COUNT;
    IF n = 1 THEN
      o_outcome := 'closed_unknown'; o_held := v.held_micro_usd; RETURN NEXT; RETURN;
    END IF;
    SELECT * INTO v FROM budget.reservation WHERE id = p_id;
    SELECT * INTO ans FROM budget.final_answer(v, p_kind, p_cost, p_returned);
    o_outcome := ans.o_outcome; o_held := v.held_micro_usd; o_charged := ans.o_charged; RETURN NEXT; RETURN;
  END IF;

  -- open or Unknown + Stated: allowance, the meter chain, payer_day (or payer_day_shard), THEN the reservation.
  IF v.meter IS NOT NULL THEN
    v_chain := budget.meter_chain(v.meter);
    t0 := clock_timestamp();
    PERFORM 1 FROM budget.allowance WHERE allowance = v.allowance FOR NO KEY UPDATE;
    o_wait_allowance_ms := budget.ms_since(t0);
    t0 := clock_timestamp();
    FOR i IN 1..array_length(v_chain, 1) LOOP
      PERFORM 1 FROM budget.meter WHERE meter = v_chain[i] FOR NO KEY UPDATE;
    END LOOP;
    o_wait_meter_ms := budget.ms_since(t0);
  END IF;
  t0 := clock_timestamp();
  IF v.day_shard IS NOT NULL THEN
    PERFORM 1 FROM budget.payer_day_shard
     WHERE payer = v.payer AND day = v.day AND shard = v.day_shard FOR NO KEY UPDATE;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'reservation % has no payer_day_shard row', p_id USING ERRCODE = 'XX001';
    END IF;
  ELSE
    PERFORM 1 FROM budget.payer_day WHERE payer = v.payer AND day = v.day FOR NO KEY UPDATE;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'reservation % has no payer_day row', p_id USING ERRCODE = 'XX001';
    END IF;
  END IF;
  o_wait_day_ms := budget.ms_since(t0);
  SELECT * INTO v FROM budget.reservation WHERE id = p_id FOR NO KEY UPDATE;

  IF v.charge IS NOT NULL AND v.charge <> 'unknown' THEN
    SELECT * INTO ans FROM budget.final_answer(v, p_kind, p_cost, p_returned);
    o_outcome := ans.o_outcome; o_held := v.held_micro_usd; o_charged := ans.o_charged; RETURN NEXT; RETURN;
  END IF;

  IF v.meter IS NOT NULL THEN
    UPDATE budget.allowance SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE allowance = v.allowance;
    UPDATE budget.meter SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE meter = ANY(v_chain);
  END IF;
  IF v.day_shard IS NOT NULL THEN
    UPDATE budget.payer_day_shard
       SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
           unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd
     WHERE payer = v.payer AND day = v.day AND shard = v.day_shard;
  ELSE
    UPDATE budget.payer_day
       SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
           unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd
     WHERE payer = v.payer AND day = v.day;
  END IF;
  IF p_cost > v.held_micro_usd THEN
    excess := p_cost::numeric - v.held_micro_usd;
    IF v.meter IS NOT NULL THEN
      UPDATE budget.meter SET overrun_at = COALESCE(overrun_at, p_now), overrun_kind = COALESCE(overrun_kind, v.hold_kind),
          overrun_micro_usd = overrun_micro_usd + excess WHERE meter = v.meter;
    ELSIF v.day_shard IS NOT NULL THEN
      UPDATE budget.payer_day_shard
         SET ambient_overrun_micro_usd = ambient_overrun_micro_usd + excess
       WHERE payer = v.payer AND day = v.day AND shard = v.day_shard;
    ELSE
      UPDATE budget.payer_day
         SET ambient_overrun_micro_usd = ambient_overrun_micro_usd + excess
       WHERE payer = v.payer AND day = v.day;
    END IF;
  END IF;
  v_kind_after := CASE p_delivery WHEN 'received' THEN 'stated' WHEN 'unreceived' THEN 'unclaimed' END;
  UPDATE budget.reservation SET charge = v_kind_after, charged_micro_usd = p_cost, ended = p_returned,
      listed = p_listed, settled_at = p_now WHERE id = p_id;
  o_outcome := CASE WHEN v.charge = 'unknown' THEN 'corrected' ELSE 'closed' END;
  o_held := v.held_micro_usd; o_charged := p_cost;
  RETURN NEXT;
END $$;

CREATE OR REPLACE FUNCTION budget.void(
  p_id uuid, p_ambient boolean, p_payer uuid, p_meter uuid,
  p_amount bigint, p_hold_kind text, p_attempt uuid, p_now timestamptz, p_lock_timeout_ms integer)
RETURNS TABLE (
  o_outcome text, o_held bigint,
  o_wait_allowance_ms double precision, o_wait_meter_ms double precision, o_wait_day_ms double precision)
LANGUAGE plpgsql AS $$
DECLARE
  v budget.reservation; v_payer uuid; v_allowance uuid; t0 timestamptz; n integer; v_chain uuid[]; i integer;
BEGIN
  PERFORM set_config('lock_timeout', p_lock_timeout_ms::text || 'ms', true);
  o_wait_allowance_ms := 0; o_wait_meter_ms := 0; o_wait_day_ms := 0;
  SELECT * INTO v FROM budget.reservation WHERE id = p_id;
  IF NOT FOUND THEN
    IF p_ambient THEN
      v_payer := p_payer;
    ELSE
      SELECT m.allowance, a.payer INTO v_allowance, v_payer
        FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance WHERE m.meter = p_meter;
      IF NOT FOUND THEN
        o_outcome := 'already'; RETURN NEXT; RETURN;
      END IF;
    END IF;
    INSERT INTO budget.reservation (id, payer, allowance, meter, day, held_micro_usd, hold_kind, attempt,
                                    charge, charged_micro_usd, created_at, settled_at)
    VALUES (p_id, v_payer, v_allowance, p_meter, (p_now AT TIME ZONE 'UTC')::date, p_amount, p_hold_kind, p_attempt,
            'voided', 0, p_now, p_now)
    ON CONFLICT (id) DO NOTHING;
    GET DIAGNOSTICS n = ROW_COUNT;
    IF n = 1 THEN
      o_outcome := 'tombstoned'; RETURN NEXT; RETURN;
    END IF;
    SELECT * INTO v FROM budget.reservation WHERE id = p_id;
  END IF;

  IF v.charge IS NOT NULL THEN
    o_outcome := 'already'; RETURN NEXT; RETURN;
  END IF;
  IF v.attempt IS DISTINCT FROM p_attempt THEN
    o_outcome := 'not_yours'; RETURN NEXT; RETURN;
  END IF;

  IF v.meter IS NOT NULL THEN
    v_chain := budget.meter_chain(v.meter);
    t0 := clock_timestamp();
    PERFORM 1 FROM budget.allowance WHERE allowance = v.allowance FOR NO KEY UPDATE;
    o_wait_allowance_ms := budget.ms_since(t0);
    t0 := clock_timestamp();
    FOR i IN 1..array_length(v_chain, 1) LOOP
      PERFORM 1 FROM budget.meter WHERE meter = v_chain[i] FOR NO KEY UPDATE;
    END LOOP;
    o_wait_meter_ms := budget.ms_since(t0);
  END IF;
  t0 := clock_timestamp();
  IF v.day_shard IS NOT NULL THEN
    PERFORM 1 FROM budget.payer_day_shard
     WHERE payer = v.payer AND day = v.day AND shard = v.day_shard FOR NO KEY UPDATE;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'reservation % has no payer_day_shard row', p_id USING ERRCODE = 'XX001';
    END IF;
  ELSE
    PERFORM 1 FROM budget.payer_day WHERE payer = v.payer AND day = v.day FOR NO KEY UPDATE;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'reservation % has no payer_day row', p_id USING ERRCODE = 'XX001';
    END IF;
  END IF;
  o_wait_day_ms := budget.ms_since(t0);
  SELECT * INTO v FROM budget.reservation WHERE id = p_id FOR NO KEY UPDATE;
  IF v.charge IS NOT NULL THEN
    o_outcome := 'already'; RETURN NEXT; RETURN;
  END IF;

  IF v.meter IS NOT NULL THEN
    UPDATE budget.allowance SET spent_micro_usd = spent_micro_usd - v.held_micro_usd,
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE allowance = v.allowance;
    UPDATE budget.meter SET spent_micro_usd = spent_micro_usd - v.held_micro_usd,
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE meter = ANY(v_chain);
  END IF;
  IF v.day_shard IS NOT NULL THEN
    UPDATE budget.payer_day_shard
       SET spent_micro_usd = spent_micro_usd - v.held_micro_usd,
           unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd
     WHERE payer = v.payer AND day = v.day AND shard = v.day_shard;
  ELSE
    UPDATE budget.payer_day
       SET spent_micro_usd = spent_micro_usd - v.held_micro_usd,
           unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd
     WHERE payer = v.payer AND day = v.day;
  END IF;
  UPDATE budget.reservation SET charge = 'voided', charged_micro_usd = 0, settled_at = p_now WHERE id = p_id;
  o_outcome := 'released'; o_held := v.held_micro_usd;
  RETURN NEXT;
END $$;
