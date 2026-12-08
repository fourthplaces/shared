-- budget step 13: credit moves from one wallet to another (Craig approved the design 2026-12-02, for a Workspace that is closed handing its remaining credit on).
-- Budget's own words only: payer, wallet, top-up, line. It never learns workspace, space or closure.
--
-- A wallet's balance was `topped_up - billed`. Money that arrives from another wallet is not a top-up (no customer paid, Root Signal gave nothing) and money that
-- leaves is not a bill (no work cost it), so each gets its own counter and the balance becomes
--     topped_up + transferred_in - billed - transferred_out
-- `topped_up` and `billed` keep their meaning: the daily totals, which sum top-up rows and billed lines, are untouched. Existing wallets start both new counters at 0, so
-- every balance already stored reads exactly as before. Like the other counters, both are projections that `audit_wallet` rebuilds from rows (`credit_transfer`, below).
ALTER TABLE budget.wallet
  ADD COLUMN transferred_in  numeric(38,0) NOT NULL DEFAULT 0 CHECK (transferred_in >= 0),
  ADD COLUMN transferred_out numeric(38,0) NOT NULL DEFAULT 0 CHECK (transferred_out >= 0);

-- One row is the whole transfer: both wallets, the number each wallet drew for it from `next_seq`, the amount and the time. A transfer cannot be written as one side, because
-- there is no row for one side; the activity page reads this row from either wallet (`from_seq` for the one it left, `to_seq` for the one it reached). `transfer_credit_in` writes both
-- counters and this row in ONE statement, under both wallet rows FOR UPDATE, so a half-written transfer cannot be committed.
--
-- A payer is a one-way hash of the caller's noun (`Payer::of`), so once the caller's own record of the source is gone nothing could recover it. The receipt therefore keeps the two
-- nouns' own ids, written in the same statement as the payers they were hashed into, so the activity page can say which noun sat at the far end.
CREATE TABLE budget.credit_transfer (
  from_payer   uuid        NOT NULL REFERENCES budget.wallet,
  from_noun_id uuid        NOT NULL,
  from_seq     bigint      NOT NULL CHECK (from_seq >= 1),
  to_payer     uuid        NOT NULL REFERENCES budget.wallet,
  to_noun_id   uuid        NOT NULL,
  to_seq       bigint      NOT NULL CHECK (to_seq >= 1),
  amount       bigint      NOT NULL CHECK (amount > 0),
  -- the ledger's clock, read AFTER both wallet locks; display only (the order is each wallet's seq)
  at           timestamptz NOT NULL,
  CHECK (from_payer <> to_payer),
  CHECK (from_noun_id <> to_noun_id),
  -- also the activity page's index for the wallet it left, and for the one it reached, read backwards
  PRIMARY KEY (from_payer, from_seq),
  UNIQUE (to_payer, to_seq));

-- A receipt is never changed or removed, as a top-up is not: an outside UPDATE would show only if a counter happened to disagree.
CREATE FUNCTION budget.guard_credit_transfer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'a credit transfer is never changed' USING ERRCODE = '23514';
END $$;
CREATE TRIGGER credit_transfer_guard BEFORE UPDATE OR DELETE ON budget.credit_transfer FOR EACH ROW EXECUTE FUNCTION budget.guard_credit_transfer();
