-- budget 0008: workspace budget periods for dev reset.
--
-- A "period" is one admission window within a calendar day. Generation 0 is implicit (the day's
-- first period; all existing rows). An explicit reset advances the generation so reservations
-- admitted before and after the reset are tagged separately. After a reset, day_verdict measures
-- only the active-generation reservations, leaving prior spending in history but outside the new
-- period's admission count.
--
-- New columns:
--   budget.payer_day.generation  — active generation for this payer-day (DEFAULT 0)
--   budget.reservation.generation — generation this reservation was admitted under (DEFAULT 0)
--
-- New trigger:
--   budget.reservation_before_insert — tags each new reservation from payer_day.generation
--
-- Updated view:
--   budget.reservation_charge — adds generation so period scans can filter by it
--
-- Updated function:
--   budget.day_verdict — generation-aware; gen 0 uses the payer_day counter (fast path);
--     gen > 0 recomputes from reservation rows (dev post-reset; small workload)
--
-- New indexes:
--   payer_day_generation_idx    — fast "has this payer ever reset?" check for wallet_in
--   reservation_payer_day_gen_idx — covers the post-reset generation scan in day_verdict
--
-- New function:
--   budget.reset_budget_period — atomically advances the generation under the payer_day row lock

-- Active generation: 0 for all existing rows (DEFAULT). No backfill needed.
ALTER TABLE budget.payer_day ADD COLUMN generation integer NOT NULL DEFAULT 0;

-- Which generation each reservation was admitted in: 0 for all existing rows.
ALTER TABLE budget.reservation ADD COLUMN generation integer NOT NULL DEFAULT 0;

-- Tag new reservations with the payer_day's active generation. reserve() holds a NO KEY UPDATE
-- lock on the payer_day row before inserting a reservation, so the trigger reads a consistent
-- generation. If no payer_day row exists yet (lazy empty day), generation = 0 is correct.
CREATE OR REPLACE FUNCTION budget.set_reservation_generation()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  SELECT generation INTO NEW.generation
    FROM budget.payer_day
   WHERE payer = NEW.payer AND day = NEW.day;
  IF NOT FOUND THEN
    NEW.generation := 0;
  END IF;
  RETURN NEW;
END $$;

CREATE TRIGGER reservation_before_insert
  BEFORE INSERT ON budget.reservation
  FOR EACH ROW EXECUTE FUNCTION budget.set_reservation_generation();

-- Add generation to the one derivation of a charge so period scans can filter.
CREATE OR REPLACE VIEW budget.reservation_charge AS
SELECT id, payer, allowance, meter, day, created_at, settled_at,
       COALESCE(charge, 'held') AS charge_kind, ended, listed,
       CASE WHEN charge IS NULL OR charge = 'unknown' THEN held_micro_usd
            WHEN charge IN ('stated','unclaimed') THEN charged_micro_usd
            ELSE 0 END AS counted_micro_usd,
       CASE WHEN charge IS NULL OR charge = 'unknown' THEN held_micro_usd ELSE 0 END AS unconfirmed_micro_usd,
       CASE WHEN charge IS NULL OR charge = 'unknown' THEN held_micro_usd
            WHEN charge IN ('stated','unclaimed') THEN charged_micro_usd
            WHEN charge = 'replayed' THEN recorded_micro_usd
            ELSE 0 END AS amount_micro_usd,
       held_micro_usd, hold_kind,
       CASE WHEN charge IN ('stated','unclaimed') THEN greatest(charged_micro_usd - held_micro_usd, 0) ELSE 0 END AS excess_micro_usd,
       CASE WHEN listed IS TRUE THEN charged_micro_usd ELSE 0 END AS listed_micro_usd,
       generation
FROM budget.reservation;

-- Generation-aware day verdict. Gen 0: use the pre-aggregated payer_day counter (fast, all
-- existing code paths). Gen > 0: recompute from reservation rows for the active generation only
-- (dev post-reset; spend counters in payer_day are whole-day totals across all generations and
-- are NOT used for admission after a reset).
CREATE OR REPLACE FUNCTION budget.day_verdict(p_payer uuid, p_day date, p_amount bigint)
RETURNS budget.verdict LANGUAGE plpgsql AS $$
DECLARE
  v budget.verdict; v_pay budget.payer;
  v_gen integer; v_d_spent numeric; v_d_unconf numeric;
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

  IF v_d_spent + p_amount > v_pay.day_cap_micro_usd::numeric THEN
    v.outcome := 'exhausted'; v.lim := 'payer_day'; v.cap := v_pay.day_cap_micro_usd;
    v.spent := v_d_spent; v.unconfirmed := v_d_unconf;
  END IF;
  RETURN v;
END $$;

-- Fast "has this payer ever done a reset?" check used by wallet_in for DailyBudget state.
CREATE INDEX payer_day_generation_idx ON budget.payer_day (payer) WHERE generation > 0;

-- Covers the post-reset generation scan in day_verdict (payer, day, generation = active_gen).
CREATE INDEX reservation_payer_day_gen_idx ON budget.reservation (payer, day, generation)
  WHERE generation > 0;

-- Atomically advance the generation for one payer's current day, under the payer_day row lock.
--
-- Returns one row:
--   o_outcome = 'reset'          success; o_period = new period token; o_cap = day cap in µ$
--   o_outcome = 'period_changed' token did not match current state; o_period = current token
--   o_outcome = 'no_limit'       payer is unmetered or has no positive finite cap
--
-- The payer_day FOR UPDATE lock serialises with reserve(), which holds the same row FOR NO KEY
-- UPDATE while inserting a reservation, so this UPDATE lock and reserve() block each other and
-- a reservation is never tagged with a generation that is about to be superseded.
CREATE FUNCTION budget.reset_budget_period(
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
  o_cap := v_pay.day_cap_micro_usd;
  RETURN NEXT;
END $$;
