-- budget step 4: the workspace wallet (session records 2026-10-16-blueprint/mm2/build-night/wallet/design.md v4.2, section 9). A wallet is
-- a payer's top-ups minus what its work really cost it; a line is money set aside for one piece of work. Budget's own words only: payer,
-- line, unit, allowance, bill. It never learns request, search, turn or workspace (modules Rule 15): the unit id is the caller's id for
-- one set-aside ask, stored and never read.
--
-- Widths follow 0001: one amount is `bigint` (one `Usd`), a COUNTER is `numeric(38,0)` so a sum of many bills cannot overflow.
--
-- The three counters of `wallet` are projections that `audit_wallet` rebuilds from the rows below (data-model Rule 7). `next_seq` is not:
-- it is the ONE number that orders every top-up and every line of a payer, drawn only by `top_up` and `set_aside_in`, each holding this
-- row FOR UPDATE, which is also the lock the debt bound rests on. Held until the commit, so numbers come out in commit order and a
-- keyset page that stops at `seq < cursor` can never skip a row that commits later (a SEQUENCE would not give that).
CREATE TABLE budget.wallet (
  payer     uuid          PRIMARY KEY REFERENCES budget.payer,
  topped_up numeric(38,0) NOT NULL DEFAULT 0 CHECK (topped_up >= 0),
  billed    numeric(38,0) NOT NULL DEFAULT 0 CHECK (billed >= 0),
  -- held >= 0 carries the debt bound: money left only ever falls at a set-aside, and a set-aside needs it above zero
  held      numeric(38,0) NOT NULL DEFAULT 0 CHECK (held >= 0),
  next_seq  bigint        NOT NULL DEFAULT 1 CHECK (next_seq >= 1));

-- kind says why the money came: a customer paid, Root Signal gave it (the opening credit), or Root Signal fixed a wrong bill. The
-- reference is the operator's `--ref` as typed, because the idempotency key is a hash of it and the words would be gone for good.
-- It is an IDENTIFIER and not prose: the guard below forbids UPDATE and DELETE, so what is typed here is here for good and is shown
-- to the customer.
CREATE TABLE budget.top_up (
  payer           uuid        NOT NULL REFERENCES budget.wallet,
  seq             bigint      NOT NULL CHECK (seq >= 1),
  amount          bigint      NOT NULL CHECK (amount > 0),
  kind            text        NOT NULL CHECK (kind IN ('payment','credit','correction')),
  reference       text        NOT NULL CHECK (reference ~ '^[A-Za-z0-9._:/#-]{1,200}$'),
  idempotency_key text        NOT NULL,
  -- the ledger's clock, read AFTER the wallet lock; display only (the order is `seq`)
  at              timestamptz NOT NULL,
  PRIMARY KEY (payer, seq), UNIQUE (payer, idempotency_key));

-- `line` alone is the key: one line has one payer, so `bill` finds a part's wallet from the part. `allowance_id` is the allowance a
-- bill was taken from (equal to budget.reservation.allowance), with no foreign key: a unit whose money never opened has no allowance
-- row and is billed zero.
CREATE TABLE budget.line (
  line         uuid        PRIMARY KEY,
  payer        uuid        NOT NULL REFERENCES budget.wallet,
  seq          bigint      NOT NULL CHECK (seq >= 1),
  unit_id      uuid        NOT NULL,
  amount       bigint      NOT NULL CHECK (amount > 0),
  allowance_id uuid,
  state        text        NOT NULL CHECK (state IN ('set_aside','billed','released')),
  billed       bigint,
  absorbed     bigint,
  set_aside_at timestamptz NOT NULL,
  ended_at     timestamptz,
  CHECK ((state = 'billed') = (billed IS NOT NULL) AND (billed IS NULL) = (absorbed IS NULL)
         AND (state = 'billed') = (allowance_id IS NOT NULL) AND (state = 'set_aside') = (ended_at IS NULL)),
  -- the whole debt proof rests on this one: a bill never passes its line
  CHECK (billed <= amount),
  -- also the activity page's index, read backwards
  UNIQUE (payer, seq));

-- the day totals sum billed lines by the day `bill` ran
CREATE INDEX line_billed ON budget.line (payer, ended_at) WHERE state = 'billed';

-- Outside-writer guards, in the style of 0001's: a violation is class 23. Without them a stray UPDATE would show only if a counter
-- happened to disagree.
CREATE FUNCTION budget.guard_wallet() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    RAISE EXCEPTION 'a wallet is never deleted' USING ERRCODE = '23514';
  END IF;
  IF NEW.payer <> OLD.payer THEN
    RAISE EXCEPTION 'wallet.payer is immutable' USING ERRCODE = '23514';
  END IF;
  IF NEW.next_seq < OLD.next_seq THEN
    RAISE EXCEPTION 'wallet.next_seq is never lowered' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER wallet_guard BEFORE UPDATE OR DELETE ON budget.wallet FOR EACH ROW EXECUTE FUNCTION budget.guard_wallet();

CREATE FUNCTION budget.guard_top_up() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'a top-up is never changed' USING ERRCODE = '23514';
END $$;
CREATE TRIGGER top_up_guard BEFORE UPDATE OR DELETE ON budget.top_up FOR EACH ROW EXECUTE FUNCTION budget.guard_top_up();

CREATE FUNCTION budget.guard_line() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    RAISE EXCEPTION 'a line is never deleted' USING ERRCODE = '23514';
  END IF;
  IF NEW.line <> OLD.line OR NEW.payer <> OLD.payer OR NEW.unit_id <> OLD.unit_id OR NEW.amount <> OLD.amount
     OR NEW.seq <> OLD.seq OR NEW.set_aside_at <> OLD.set_aside_at THEN
    RAISE EXCEPTION 'a line''s identity, amount, number and set_aside_at are immutable' USING ERRCODE = '23514';
  END IF;
  IF OLD.state <> 'set_aside' AND NEW IS DISTINCT FROM OLD THEN
    RAISE EXCEPTION 'a line ends once' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER line_guard BEFORE UPDATE OR DELETE ON budget.line FOR EACH ROW EXECUTE FUNCTION budget.guard_line();
