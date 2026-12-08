-- budget: the one baseline (organs/budget-detail.md, Storage, revision 19). Schema `budget`, owned by
-- budget alone. Every `*_micro_usd` column is 1_000_000 per dollar. It replaces v1's 13 migrations.
--
-- Two widths, on purpose. A reservation's own amounts (hold, charge, recorded) are ONE call's money:
-- `bigint`, because one `Usd` is an i64 of micro-dollars. A COUNTER (payer_day, allowance, meter) is a
-- SUM of many calls: `numeric(38,0)`, exact, so two maximal bills add up instead of overflowing a
-- bigint and leaving a settle that can never land. Only a read that wants a counter as one `Usd`
-- can refuse it (LedgerFault::AmountOutOfRange); the money itself is always recorded.

CREATE SCHEMA budget;

CREATE TABLE budget.payer (
  payer              uuid        PRIMARY KEY,
  day_cap_kind       text        NOT NULL CHECK (day_cap_kind IN ('limited','unmetered')),
  day_cap_micro_usd  bigint      CHECK (day_cap_micro_usd >= 0),
  -- immutable; written by `open` from the payer's TYPE, never chosen by a caller
  use_kind           text        NOT NULL CHECK (use_kind IN ('ambient','metered')),
  set_at             timestamptz NOT NULL,
  CHECK ((day_cap_kind = 'limited') = (day_cap_micro_usd IS NOT NULL))
);

-- Counters. `unconfirmed` = open + Unknown holds. Unknown closes never touch these rows (Rule U).
-- A payer_day row is created by the payer's first reserve of that UTC day.
CREATE TABLE budget.payer_day (
  payer uuid NOT NULL REFERENCES budget.payer, day date NOT NULL,
  spent_micro_usd           numeric(38,0) NOT NULL DEFAULT 0 CHECK (spent_micro_usd >= 0),
  unconfirmed_micro_usd     numeric(38,0) NOT NULL DEFAULT 0 CHECK (unconfirmed_micro_usd BETWEEN 0 AND spent_micro_usd),
  ambient_overrun_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (ambient_overrun_micro_usd >= 0),
  PRIMARY KEY (payer, day));

CREATE TABLE budget.allowance (
  allowance uuid PRIMARY KEY, payer uuid NOT NULL REFERENCES budget.payer,
  spent_micro_usd       numeric(38,0) NOT NULL DEFAULT 0 CHECK (spent_micro_usd >= 0),
  unconfirmed_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (unconfirmed_micro_usd BETWEEN 0 AND spent_micro_usd),
  opened_at timestamptz NOT NULL, UNIQUE (allowance, payer));
-- NO cap column: the cap is sum(grant), so a grant never locks this row.

CREATE TABLE budget.grant (
  allowance uuid NOT NULL REFERENCES budget.allowance, seq integer NOT NULL CHECK (seq >= 1),
  add_micro_usd bigint NOT NULL CHECK (add_micro_usd > 0 OR seq = 1),
  idempotency_key text CHECK (length(idempotency_key) BETWEEN 1 AND 200),
  granted_at timestamptz NOT NULL,
  PRIMARY KEY (allowance, seq), UNIQUE (allowance, idempotency_key),
  CHECK ((seq = 1) = (idempotency_key IS NULL)));
CREATE VIEW budget.allowance_cap AS
  SELECT allowance, sum(add_micro_usd) AS max_micro_usd FROM budget.grant GROUP BY allowance;

CREATE TABLE budget.meter (
  meter uuid PRIMARY KEY, allowance uuid NOT NULL REFERENCES budget.allowance,
  -- a NESTED cap's own max (0 is legal, every reserve is Limit::Meter); NULL for a ROOT cap, which the allowance bounds
  max_micro_usd bigint CHECK (max_micro_usd >= 0),
  spent_micro_usd       numeric(38,0) NOT NULL DEFAULT 0 CHECK (spent_micro_usd >= 0),
  unconfirmed_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (unconfirmed_micro_usd BETWEEN 0 AND spent_micro_usd),
  state text NOT NULL CHECK (state IN ('open','sealed')),
  sealed_reason text CHECK (sealed_reason IN ('finished','swept')), sealed_at timestamptz,
  overrun_at timestamptz, overrun_micro_usd numeric(38,0) NOT NULL DEFAULT 0 CHECK (overrun_micro_usd >= 0),
  overrun_kind text CHECK (overrun_kind IN ('split','flat')),
  opened_at timestamptz NOT NULL, UNIQUE (meter, allowance),
  parent uuid,
  -- the 3 is `MAX_NEST_DEPTH` in src/cap.rs (the contract's ruling); change both together
  depth smallint NOT NULL CHECK (depth BETWEEN 0 AND 3),
  -- the derived WorkKey uuid, root caps only: what a sweep hands the liveness organ
  work_key uuid UNIQUE,
  FOREIGN KEY (parent, allowance) REFERENCES budget.meter (meter, allowance),
  CHECK (parent IS DISTINCT FROM meter),
  CHECK ((parent IS NULL) = (max_micro_usd IS NULL)),
  CHECK ((parent IS NULL) = (work_key IS NOT NULL)),
  CHECK ((parent IS NULL) = (depth = 0)),
  CHECK (CASE state WHEN 'open'   THEN sealed_reason IS NULL AND sealed_at IS NULL
                    WHEN 'sealed' THEN sealed_reason IS NOT NULL AND sealed_at IS NOT NULL END),
  CHECK ((overrun_at IS NULL) = (overrun_micro_usd = 0)), CHECK ((overrun_at IS NULL) = (overrun_kind IS NULL)));

-- One row = one paid call attempt, closed exactly once. `held` IS the upper bound. The row's OWNER
-- is (payer, allowance), immutable; a tombstone keeps it. `meter` is the LEAF cap the call went
-- through. `attempt` is the nonce of the minting call, the only thing a void compares. `ended` says
-- how the call ended (ok, err, lost). `listed` says the cost was a LIST PRICE (`at_price`), not a
-- provider's word. `charged_micro_usd` is what the call COST, so it is NULL while the row is open and
-- NULL for an Unknown close: an Unknown close is counted at its hold (the view says so), but the hold
-- is not a cost and no column may say it is.
CREATE TABLE budget.reservation (
  id uuid PRIMARY KEY, payer uuid NOT NULL REFERENCES budget.payer, allowance uuid, meter uuid,
  day date NOT NULL,
  held_micro_usd bigint NOT NULL CHECK (held_micro_usd >= 0),
  hold_kind text CHECK (hold_kind IN ('split','flat')),
  attempt uuid,
  charge text CHECK (charge IN ('stated','unknown','unclaimed','voided','replayed')),
  charged_micro_usd bigint CHECK (charged_micro_usd >= 0),
  ended text CHECK (ended IN ('ok','err','lost')),
  listed boolean,
  recorded_micro_usd bigint CHECK (recorded_micro_usd >= 0),
  created_at timestamptz NOT NULL, settled_at timestamptz,
  FOREIGN KEY (allowance, payer) REFERENCES budget.allowance (allowance, payer),
  FOREIGN KEY (meter, allowance) REFERENCES budget.meter (meter, allowance),
  CHECK ((allowance IS NULL) = (meter IS NULL)),
  CHECK ((settled_at IS NULL) = (charge IS NULL)),                       -- law L1
  CHECK ((charge IS NULL OR charge = 'unknown') = (charged_micro_usd IS NULL)),
  CHECK ((charge IS NULL OR charge IN ('voided','replayed')) = (ended IS NULL)),            -- law L19
  CHECK (COALESCE(charge IN ('stated','unclaimed'), false) = (listed IS NOT NULL)),         -- law L20
  CHECK (listed IS NOT TRUE OR charged_micro_usd > 0),
  CHECK ((charge IS NOT DISTINCT FROM 'replayed') = (attempt IS NULL)),
  CHECK (charge IS DISTINCT FROM 'voided'  OR charged_micro_usd = 0),
  CHECK (charge IS DISTINCT FROM 'replayed' OR (charged_micro_usd = 0 AND recorded_micro_usd IS NOT NULL AND held_micro_usd = 0)),
  CHECK (charge IS NOT DISTINCT FROM 'replayed' OR recorded_micro_usd IS NULL),
  CHECK ((charge IS NOT DISTINCT FROM 'replayed') = (hold_kind IS NULL)),
  CHECK (charge IS NOT DISTINCT FROM 'replayed' OR held_micro_usd > 0));

-- Indexes, each with the query it serves (DETAIL, Storage).
CREATE INDEX payer_day_day_idx ON budget.payer_day (day);
CREATE INDEX meter_allowance_idx ON budget.meter (allowance);
CREATE INDEX meter_parent_idx ON budget.meter (parent) WHERE parent IS NOT NULL;
CREATE INDEX meter_overrun_idx ON budget.meter (overrun_at) WHERE overrun_at IS NOT NULL;
CREATE INDEX reservation_open_age_idx ON budget.reservation (created_at, id) WHERE charge IS NULL;
CREATE INDEX reservation_meter_open_idx ON budget.reservation (meter) WHERE charge IS NULL;
CREATE INDEX reservation_meter_idx ON budget.reservation (meter, created_at, id) WHERE meter IS NOT NULL;
CREATE INDEX reservation_allowance_idx ON budget.reservation (allowance) WHERE allowance IS NOT NULL;
CREATE INDEX reservation_payer_day_idx ON budget.reservation (payer, day);
CREATE INDEX reservation_payer_day_open_idx ON budget.reservation (payer, day) WHERE charge IS NULL;
CREATE INDEX reservation_payer_day_flag_idx ON budget.reservation (payer, day) WHERE charge IN ('unknown','unclaimed');

-- The ONE derivation of a charge. `cost_of`, `spend`, `spend_each`, `today`, `audit` and the laws
-- read only this view.
CREATE VIEW budget.reservation_charge AS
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
       CASE WHEN listed IS TRUE THEN charged_micro_usd ELSE 0 END AS listed_micro_usd
FROM budget.reservation;

-- Triggers: the outside-writer guard. A violation is `LedgerFault::Constraint` (class 23).
CREATE FUNCTION budget.guard_payer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.use_kind <> OLD.use_kind THEN
    RAISE EXCEPTION 'payer.use_kind is immutable' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER payer_guard BEFORE UPDATE ON budget.payer FOR EACH ROW EXECUTE FUNCTION budget.guard_payer();

CREATE FUNCTION budget.guard_allowance() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    IF (SELECT use_kind FROM budget.payer WHERE payer = NEW.payer) IS DISTINCT FROM 'metered' THEN
      RAISE EXCEPTION 'an allowance must name a metered payer' USING ERRCODE = '23514';
    END IF;
  ELSIF NEW.payer <> OLD.payer THEN
    RAISE EXCEPTION 'allowance.payer is immutable' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER allowance_guard BEFORE INSERT OR UPDATE ON budget.allowance FOR EACH ROW EXECUTE FUNCTION budget.guard_allowance();

CREATE FUNCTION budget.guard_meter() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p budget.meter;
BEGIN
  IF TG_OP = 'INSERT' THEN
    IF NEW.parent IS NOT NULL THEN
      SELECT * INTO p FROM budget.meter WHERE meter = NEW.parent;
      IF NOT FOUND OR NEW.depth <> p.depth + 1 THEN
        RAISE EXCEPTION 'a nested cap sits one level below its parent' USING ERRCODE = '23514';
      END IF;
      IF p.state <> 'open' AND NEW.state = 'open' THEN
        RAISE EXCEPTION 'a nested cap is not born open under a sealed parent' USING ERRCODE = '23514';
      END IF;
    END IF;
    RETURN NEW;
  END IF;
  IF NEW.allowance <> OLD.allowance THEN
    RAISE EXCEPTION 'meter.allowance is immutable' USING ERRCODE = '23514';
  END IF;
  IF NEW.parent IS DISTINCT FROM OLD.parent OR NEW.depth <> OLD.depth THEN
    RAISE EXCEPTION 'meter.parent and meter.depth are immutable' USING ERRCODE = '23514';
  END IF;
  IF OLD.state = 'sealed' AND (NEW.state <> 'sealed' OR NEW.sealed_reason <> OLD.sealed_reason) THEN
    RAISE EXCEPTION 'a sealed meter stays sealed with its first reason' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER meter_guard BEFORE INSERT OR UPDATE ON budget.meter FOR EACH ROW EXECUTE FUNCTION budget.guard_meter();

CREATE FUNCTION budget.guard_reservation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    IF NEW.meter IS NULL AND (SELECT use_kind FROM budget.payer WHERE payer = NEW.payer) IS DISTINCT FROM 'ambient' THEN
      RAISE EXCEPTION 'a meterless reservation must name an ambient payer' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
  END IF;
  IF NEW.id <> OLD.id OR NEW.payer <> OLD.payer OR NEW.allowance IS DISTINCT FROM OLD.allowance
     OR NEW.meter IS DISTINCT FROM OLD.meter
     OR NEW.day <> OLD.day OR NEW.held_micro_usd <> OLD.held_micro_usd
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
CREATE TRIGGER reservation_guard BEFORE INSERT OR UPDATE ON budget.reservation FOR EACH ROW EXECUTE FUNCTION budget.guard_reservation();

-- ---------------------------------------------------------------------------------------------
-- The three hot functions. Each is one autocommit call and one statement; the lock order is the
-- function body (allowance, the meter chain root to leaf, payer_day, then the reservation row),
-- never a planner outcome.
-- ---------------------------------------------------------------------------------------------

-- The settle table for a FINAL row (or an Unknown row meeting Unknown): the answer without a lock.
CREATE FUNCTION budget.final_answer(v budget.reservation, p_kind text, p_cost bigint, p_returned text)
RETURNS TABLE (o_outcome text, o_charged bigint) LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN
  IF v.charge = 'replayed' THEN
    RETURN QUERY SELECT 'conflict'::text, 0::bigint; RETURN;
  END IF;
  IF v.charge = 'voided' THEN
    IF p_kind = 'unknown' THEN RETURN QUERY SELECT 'already'::text, 0::bigint;
    ELSE RETURN QUERY SELECT 'conflict'::text, 0::bigint; END IF;
    RETURN;
  END IF;
  IF v.charge = 'unknown' THEN  -- only reached with an Unknown incoming; an Unknown close states no charge
    RETURN QUERY SELECT 'already_unknown'::text, NULL::bigint; RETURN;
  END IF;
  -- stated / unclaimed
  IF p_kind = 'unknown' THEN
    RETURN QUERY SELECT 'already'::text, v.charged_micro_usd;
  ELSIF p_cost = v.charged_micro_usd AND v.ended = p_returned THEN
    RETURN QUERY SELECT 'already'::text, v.charged_micro_usd;
  ELSE
    RETURN QUERY SELECT 'conflict'::text, v.charged_micro_usd;
  END IF;
END $$;

CREATE FUNCTION budget.ms_since(t0 timestamptz) RETURNS double precision LANGUAGE sql AS
  $$ SELECT extract(epoch FROM clock_timestamp() - t0) * 1000.0 $$;

-- The meters from the root down to `p_leaf` (depth ascending). `parent` is immutable, so an
-- unlocked read of the chain is sound.
CREATE FUNCTION budget.meter_chain(p_leaf uuid) RETURNS uuid[] LANGUAGE plpgsql STABLE AS $$
DECLARE chain uuid[] := ARRAY[]::uuid[]; cur uuid := p_leaf;
BEGIN
  WHILE cur IS NOT NULL LOOP
    chain := cur || chain;
    SELECT parent INTO cur FROM budget.meter WHERE meter = cur;
  END LOOP;
  RETURN chain;
END $$;

CREATE FUNCTION budget.reserve(
  p_id uuid, p_ambient boolean, p_payer uuid, p_meter uuid,
  p_amount bigint, p_hold_kind text, p_attempt uuid, p_now timestamptz, p_lock_timeout_ms integer)
RETURNS TABLE (
  o_outcome text,
  o_charge text, o_charged bigint, o_held bigint, o_hold_kind text, o_ended text, o_recorded bigint,
  o_limit text, o_cap numeric, o_spent numeric, o_unconfirmed numeric,
  o_sealed_reason text,
  o_wait_allowance_ms double precision, o_wait_meter_ms double precision, o_wait_day_ms double precision)
LANGUAGE plpgsql AS $$
DECLARE
  v_payer uuid; v_allowance uuid; v_day date := (p_now AT TIME ZONE 'UTC')::date;
  v_row budget.reservation; v_m budget.meter; v_pay budget.payer; v_pd budget.payer_day;
  v_a_spent numeric; v_a_unconf numeric; v_cap numeric; v_chain uuid[]; t0 timestamptz; n integer; i integer;
BEGIN
  PERFORM set_config('lock_timeout', p_lock_timeout_ms::text || 'ms', true);
  o_wait_allowance_ms := 0; o_wait_meter_ms := 0; o_wait_day_ms := 0;

  -- 0. pre: the payer exists (UnknownPayer), the meter exists (UnknownMeter): plain reads, no lock.
  IF p_ambient THEN
    SELECT * INTO v_pay FROM budget.payer WHERE payer = p_payer AND use_kind = 'ambient';
    IF NOT FOUND THEN o_outcome := 'unknown_payer'; RETURN NEXT; RETURN; END IF;
    v_payer := p_payer;
  ELSE
    SELECT m.allowance, a.payer INTO v_allowance, v_payer
      FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance WHERE m.meter = p_meter;
    IF NOT FOUND THEN o_outcome := 'unknown_meter'; RETURN NEXT; RETURN; END IF;
    SELECT * INTO v_pay FROM budget.payer WHERE payer = v_payer;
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
    SELECT spent_micro_usd, unconfirmed_micro_usd INTO v_a_spent, v_a_unconf
      FROM budget.allowance WHERE allowance = v_allowance FOR NO KEY UPDATE;
    o_wait_allowance_ms := budget.ms_since(t0);
    t0 := clock_timestamp();
    FOR i IN 1..array_length(v_chain, 1) LOOP
      PERFORM 1 FROM budget.meter WHERE meter = v_chain[i] FOR NO KEY UPDATE;
    END LOOP;
    o_wait_meter_ms := budget.ms_since(t0);
  END IF;
  t0 := clock_timestamp();
  INSERT INTO budget.payer_day (payer, day) VALUES (v_payer, v_day) ON CONFLICT (payer, day) DO NOTHING;
  SELECT * INTO v_pd FROM budget.payer_day WHERE payer = v_payer AND day = v_day FOR NO KEY UPDATE;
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

  -- 3. lifecycle (Sealed, from the leaf), then Overrun and Meter leaf upward, Allowance, PayerDay.
  IF NOT p_ambient THEN
    SELECT * INTO v_m FROM budget.meter WHERE meter = p_meter;
    IF v_m.state = 'sealed' THEN
      o_outcome := 'sealed'; o_sealed_reason := v_m.sealed_reason; RETURN NEXT; RETURN;
    END IF;
    SELECT max_micro_usd INTO v_cap FROM budget.allowance_cap WHERE allowance = v_allowance;
    IF v_cap IS NULL THEN
      -- a missing cap is never "no cap": the API cannot make an allowance without its opening grant
      RAISE EXCEPTION 'allowance % has no grant', v_allowance USING ERRCODE = 'XX001';
    END IF;
    FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(v_chain) ORDER BY depth DESC LOOP
      IF v_m.overrun_at IS NOT NULL THEN
        o_outcome := 'exhausted'; o_limit := 'overrun';
        o_cap := COALESCE(v_m.max_micro_usd, LEAST(v_cap, 9223372036854775807::numeric));
        o_spent := v_m.spent_micro_usd; o_unconfirmed := v_m.unconfirmed_micro_usd;
        RETURN NEXT; RETURN;
      END IF;
    END LOOP;
    FOR v_m IN SELECT * FROM budget.meter WHERE meter = ANY(v_chain) ORDER BY depth DESC LOOP
      IF v_m.max_micro_usd IS NOT NULL AND v_m.spent_micro_usd + p_amount > v_m.max_micro_usd THEN
        o_outcome := 'exhausted'; o_limit := 'meter'; o_cap := v_m.max_micro_usd;
        o_spent := v_m.spent_micro_usd; o_unconfirmed := v_m.unconfirmed_micro_usd;
        RETURN NEXT; RETURN;
      END IF;
    END LOOP;
    IF v_a_spent + p_amount > v_cap THEN
      o_outcome := 'exhausted'; o_limit := 'allowance';
      o_cap := LEAST(v_cap, 9223372036854775807::numeric);
      o_spent := v_a_spent; o_unconfirmed := v_a_unconf;
      RETURN NEXT; RETURN;
    END IF;
  END IF;
  IF v_pay.day_cap_kind = 'limited' AND v_pd.spent_micro_usd + p_amount > v_pay.day_cap_micro_usd THEN
    o_outcome := 'exhausted'; o_limit := 'payer_day'; o_cap := v_pay.day_cap_micro_usd;
    o_spent := v_pd.spent_micro_usd; o_unconfirmed := v_pd.unconfirmed_micro_usd;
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

CREATE FUNCTION budget.settle(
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
  -- settle and void run with a bounded wait, not an unbounded one: a stuck lock is a fault the
  -- outbox retries.
  PERFORM set_config('lock_timeout', p_lock_timeout_ms::text || 'ms', true);
  o_wait_allowance_ms := 0; o_wait_meter_ms := 0; o_wait_day_ms := 0;
  -- The two kinds take disjoint parameters, and the unused ones are NULL, never a stand-in value
  -- ($0, delivered, ok) that would read as a statement about the call. A caller that mixes them is
  -- a bug, refused here rather than guessed at.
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

  -- A final row, or an Unknown row meeting Unknown: answered from the unlocked read, no lock.
  IF (v.charge IS NOT NULL AND v.charge <> 'unknown') OR (v.charge = 'unknown' AND p_kind = 'unknown') THEN
    SELECT * INTO ans FROM budget.final_answer(v, p_kind, p_cost, p_returned);
    o_outcome := ans.o_outcome; o_held := v.held_micro_usd; o_charged := ans.o_charged; RETURN NEXT; RETURN;
  END IF;

  IF p_kind = 'unknown' THEN
    -- open + Unknown: the reservation row only; counters never move (Rule U). No charge is written:
    -- the row is counted at its hold, and the hold is not a cost.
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

  -- open or Unknown + Stated: allowance, the meter chain, payer_day, THEN the reservation.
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
  PERFORM 1 FROM budget.payer_day WHERE payer = v.payer AND day = v.day FOR NO KEY UPDATE;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'reservation % has no payer_day row', p_id USING ERRCODE = 'XX001';
  END IF;
  o_wait_day_ms := budget.ms_since(t0);
  SELECT * INTO v FROM budget.reservation WHERE id = p_id FOR NO KEY UPDATE;

  IF v.charge IS NOT NULL AND v.charge <> 'unknown' THEN
    SELECT * INTO ans FROM budget.final_answer(v, p_kind, p_cost, p_returned);
    o_outcome := ans.o_outcome; o_held := v.held_micro_usd; o_charged := ans.o_charged; RETURN NEXT; RETURN;
  END IF;

  -- counters: spent += m - held, unconfirmed -= held, on every level; the overrun excess is
  -- already inside spent. The delta is numeric: the counters are, and a sum of maximal bills is
  -- exact rather than a bigint overflow.
  IF v.meter IS NOT NULL THEN
    UPDATE budget.allowance SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE allowance = v.allowance;
    UPDATE budget.meter SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
        unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE meter = ANY(v_chain);
  END IF;
  UPDATE budget.payer_day SET spent_micro_usd = spent_micro_usd + (p_cost::numeric - v.held_micro_usd),
      unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE payer = v.payer AND day = v.day;
  IF p_cost > v.held_micro_usd THEN
    excess := p_cost::numeric - v.held_micro_usd;
    IF v.meter IS NOT NULL THEN
      -- the cap the call went through stops; first writer wins `at` and `kind`; `excess` accumulates
      UPDATE budget.meter SET overrun_at = COALESCE(overrun_at, p_now), overrun_kind = COALESCE(overrun_kind, v.hold_kind),
          overrun_micro_usd = overrun_micro_usd + excess WHERE meter = v.meter;
    ELSE
      UPDATE budget.payer_day SET ambient_overrun_micro_usd = ambient_overrun_micro_usd + excess WHERE payer = v.payer AND day = v.day;
    END IF;
  END IF;
  v_kind_after := CASE p_delivery WHEN 'received' THEN 'stated' WHEN 'unreceived' THEN 'unclaimed' END;
  UPDATE budget.reservation SET charge = v_kind_after, charged_micro_usd = p_cost, ended = p_returned,
      listed = p_listed, settled_at = p_now WHERE id = p_id;
  o_outcome := CASE WHEN v.charge = 'unknown' THEN 'corrected' ELSE 'closed' END;
  o_held := v.held_micro_usd; o_charged := p_cost;
  RETURN NEXT;
END $$;

CREATE FUNCTION budget.void(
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
    -- No row: a born-closed tombstone keeps the hold, the route and this attempt, so a reserve
    -- that commits late replays Voided and counts nothing.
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
    -- a reserve committed in between: continue as for an existing row
    SELECT * INTO v FROM budget.reservation WHERE id = p_id;
  END IF;

  IF v.charge IS NOT NULL THEN
    -- a void never overwrites evidence, whichever attempt
    o_outcome := 'already'; RETURN NEXT; RETURN;
  END IF;
  IF v.attempt IS DISTINCT FROM p_attempt THEN
    -- another attempt's live hold (a pay_once racer): untouched, no lock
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
  PERFORM 1 FROM budget.payer_day WHERE payer = v.payer AND day = v.day FOR NO KEY UPDATE;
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
  UPDATE budget.payer_day SET spent_micro_usd = spent_micro_usd - v.held_micro_usd,
      unconfirmed_micro_usd = unconfirmed_micro_usd - v.held_micro_usd WHERE payer = v.payer AND day = v.day;
  UPDATE budget.reservation SET charge = 'voided', charged_micro_usd = 0, settled_at = p_now WHERE id = p_id;
  o_outcome := 'released'; o_held := v.held_micro_usd;
  RETURN NEXT;
END $$;
