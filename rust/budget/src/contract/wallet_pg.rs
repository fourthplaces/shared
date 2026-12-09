//! C92: the parts of the wallet that are Postgres facts. The tables refuse an outside writer; one lock, the wallet's row, orders every
//! writer and numbers every row; a session's time zone cannot move a day label; a read is the statements it says it is.

use std::str::FromStr;
use std::time::Duration;

use futures_util::future::join_all;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::Row;

use crate::config::Setup;
use crate::ids::{AllowanceKey, Cap, Day, DayCap, LineId, Noun, Payer, UnitId};
use crate::reads::Ceiling;
use crate::pg::PgLedger;
use crate::usd::Usd;
use crate::wallet::{
    Activity, Balance, SetAside, DailyTotal, BillOptions, Billing, CreditTransfer, Line, ActivityOptions, ToppedUp, TopUpKind,
    TransferDirection, TransferRefusal, BudgetReset, WalletCoverage, WalletCounter, WalletState, Wallets,
};

use super::fixture::{suite_policy, Fixture};
use super::kit::*;
use super::pgonly::statements::{arm, mark, statements};
use super::spans::SpanLog;
use super::wallet::{bill_one, everything, fresh, idem, now_of, tu, wallet_of};

pub(super) async fn c92(fx: &Fixture) {
    the_tables_refuse_an_outside_writer(fx).await;
    one_lock_numbers_every_row_and_a_rolled_back_call_hands_its_numbers_back(fx).await;
    the_wallet_row_is_the_one_lock_and_a_read_never_waits(fx).await;
    eight_top_ups_under_one_key_at_once_credit_once(fx).await;
    a_bill_locks_the_wallets_it_bills_in_payer_order(fx).await;
    the_day_label_does_not_move_with_the_session_time_zone(fx).await;
    audit_sees_a_counter_that_no_longer_matches_its_rows(fx).await;
    a_transfer_moves_a_whole_balance_once_as_one_receipt_both_wallets_show(fx).await;
    a_read_is_the_statements_it_says_it_is(fx).await;
    after_reset_a_zero_prepaid_balance_does_not_refuse_a_set_aside(fx).await;
    daily_budget_period_ignores_zero_cap_and_missing_payer(fx).await;
    set_closed_work_hold_reduces_held_to_ceiling_and_frees_credit(fx).await;
    post_reset_admission_and_negative_reset_headroom(fx).await;
}

/// One transfer in its own transaction, committed whatever the answer: a refusal wrote nothing, so committing it keeps nothing.
async fn transferred(fx: &Fixture, from: &NounWallet, to: &NounWallet, micro: i64) -> CreditTransfer {
    let mut tx = fx.pg().pool.begin().await.must();
    let answer = fx.pg().ledger.transfer_credit_in(&mut tx, &from.noun, &to.noun, Cap::new(usd(micro)).must()).await.must();
    tx.commit().await.must();
    answer
}

/// A wallet made the way the app makes one: from a noun, so the transfer is given nouns and the test can compare the ids it keeps with the ones it was given.
struct NounWallet {
    noun: TestNoun,
    payer: Payer,
}

struct TestNoun(uuid::Uuid);

impl Noun for TestNoun {
    fn noun_id(&self) -> uuid::Uuid {
        self.0
    }
}

async fn noun_wallet(fx: &Fixture, topped: i64) -> NounWallet {
    let noun = TestNoun(uuid::Uuid::new_v4());
    let payer = Payer::of(&noun);
    fx.declare_capped(payer, DayCap::Unmetered).await;
    assert_eq!(fx.ledger.open_wallet(payer).await, Ok(crate::reads::Applied::Now));
    if topped > 0 {
        assert_eq!(fx.ledger.top_up(payer, tu(topped, TopUpKind::Credit, "opening"), idem("opening")).await, Ok(ToppedUp::Now));
    }
    NounWallet { noun, payer }
}

async fn a_transfer_moves_a_whole_balance_once_as_one_receipt_both_wallets_show(fx: &Fixture) {
    let (source, destination) = (noun_wallet(fx, 1_000).await, noun_wallet(fx, 250).await);
    let (source_noun, destination_noun) = (source.noun.0, destination.noun.0);
    assert_eq!(transferred(fx, &source, &source, 1_000).await, CreditTransfer::Refused(TransferRefusal::SamePayer));
    // A stale amount: the caller decided on a balance the source no longer has.
    assert!(matches!(transferred(fx, &source, &destination, 999).await, CreditTransfer::Refused(TransferRefusal::SourceChanged(_))), "less than the balance");
    assert!(matches!(transferred(fx, &source, &destination, 1_001).await, CreditTransfer::Refused(TransferRefusal::SourceChanged(_))), "more than the balance");
    let holding = noun_wallet(fx, 1_000).await;
    fx.set_aside_of(holding.payer, &[fresh(100)]).await.must();
    assert!(matches!(transferred(fx, &holding, &destination, 1_000).await, CreditTransfer::Refused(TransferRefusal::SourceChanged(_))), "a line is set aside");
    assert_eq!(now_of(fx, destination.payer).await.balance, Balance::InCredit(usd(250)), "refusals moved nothing");
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.credit_transfer WHERE from_payer = $1 OR to_payer = $1")
        .bind(destination.payer)
        .fetch_one(&fx.pg().pool)
        .await
        .must();
    assert_eq!(receipts, 0, "refusals wrote no receipt");

    let CreditTransfer::Moved(receipt) = transferred(fx, &source, &destination, 1_000).await else {
        panic!("a source that holds exactly the expected balance was refused");
    };
    assert_eq!((receipt.from, receipt.to, receipt.amount), (source.payer, destination.payer, usd(1_000)));
    assert_eq!(now_of(fx, source.payer).await.balance, Balance::InCredit(Usd::ZERO));
    assert_eq!(now_of(fx, destination.payer).await.balance, Balance::InCredit(usd(1_250)));
    assert!(fx.ledger.audit_wallet(source.payer).await.must().is_empty());
    assert!(fx.ledger.audit_wallet(destination.payer).await.must().is_empty());
    // The receipt keeps the nouns it was given beside the payers made from them, in one row.
    let kept: (uuid::Uuid, uuid::Uuid, uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("SELECT from_payer, from_noun_id, to_payer, to_noun_id FROM budget.credit_transfer WHERE from_payer = $1")
            .bind(source.payer)
            .fetch_one(&fx.pg().pool)
            .await
            .must();
    assert_eq!(kept, (source.payer.uuid(), source_noun, destination.payer.uuid(), destination_noun));
    let left = everything(fx, source.payer).await;
    let reached = everything(fx, destination.payer).await;
    assert!(
        matches!(left.first(), Some(Activity::Transfer { direction: TransferDirection::Out, other, other_noun_id, amount, .. })
            if *other == destination.payer && *other_noun_id == destination_noun && *amount == usd(1_000)),
        "the wallet it left shows it going out, to the destination's own noun: {left:?}"
    );
    assert!(
        matches!(reached.first(), Some(Activity::Transfer { direction: TransferDirection::In, other, other_noun_id, amount, .. })
            if *other == source.payer && *other_noun_id == source_noun && *amount == usd(1_000)),
        "the wallet it reached shows it coming in, from the source's own noun: {reached:?}"
    );
    // The daily totals are top-ups and bills: a transfer is neither.
    let days = fx.ledger.daily_totals(destination.payer, std::num::NonZeroU8::MIN).await.must();
    assert_eq!(days.first().map(|d| (d.topped_up, d.billed)), Some((usd(250), Usd::ZERO)));
    // A repeat finds the source empty: the credit cannot move twice.
    assert!(matches!(transferred(fx, &source, &destination, 1_000).await, CreditTransfer::Refused(TransferRefusal::SourceChanged(_))));
    refused(fx, &format!("UPDATE budget.credit_transfer SET amount = amount + 1 WHERE from_payer = '{}'", source.payer.uuid()), "a receipt is never changed").await;
    refused(fx, &format!("DELETE FROM budget.credit_transfer WHERE from_payer = '{}'", source.payer.uuid()), "a receipt is never deleted").await;
    // A receipt without its original nouns cannot be written.
    refused(
        fx,
        &format!("INSERT INTO budget.credit_transfer (from_payer, from_seq, to_payer, to_seq, amount, at) VALUES ('{}', 99, '{}', 99, 1, now())", holding.payer.uuid(), destination.payer.uuid()),
        "a receipt with no noun ids",
    )
    .await;

    // A balance Budget cannot state after the credit is added is refused whole.
    let (small, nearly_full) = (noun_wallet(fx, 10).await, noun_wallet(fx, i64::MAX - 5).await);
    assert!(matches!(transferred(fx, &small, &nearly_full, 10).await, CreditTransfer::Refused(TransferRefusal::DestinationTooLarge(_))));
    assert_eq!(now_of(fx, small.payer).await.balance, Balance::InCredit(usd(10)), "the source kept its credit");
}

/// The refusal of a statement, as a class-23 SQLSTATE (a constraint or a guard).
async fn refused(fx: &Fixture, sql: &str, what: &str) {
    match sqlx::query(sql).execute(&fx.pg().pool).await {
        Err(sqlx::Error::Database(d)) => assert!(
            d.code().is_some_and(|c| c.starts_with("23")),
            "{what}: refused, but not by a constraint or a guard: {d}"
        ),
        other => panic!("{what}: an outside writer was not refused: {other:?}"),
    }
}

async fn the_tables_refuse_an_outside_writer(fx: &Fixture) {
    let p = wallet_of(fx, 1_000_000).await;
    let other = wallet_of(fx, 1_000_000).await;
    let (open, billed) = (fresh(500), fresh(500));
    fx.set_aside_of(p, &[open, billed]).await.must();
    bill_one(fx, &billed, 100, "c92-guard").await;
    let before = now_of(fx, p).await;
    let (o, b, id) = (open.line_id.uuid(), billed.line_id.uuid(), p.uuid());
    let guards = [
        ("a top-up is never changed", format!("UPDATE budget.top_up SET amount = amount + 1 WHERE payer = '{id}'")),
        ("a top-up is never deleted", format!("DELETE FROM budget.top_up WHERE payer = '{id}'")),
        ("a line is never deleted", format!("DELETE FROM budget.line WHERE line = '{o}'")),
        ("a line's amount is immutable", format!("UPDATE budget.line SET amount = amount + 1 WHERE line = '{o}'")),
        ("a line's number is immutable", format!("UPDATE budget.line SET seq = seq + 100 WHERE line = '{o}'")),
        ("a line's set_aside_at is immutable", format!("UPDATE budget.line SET set_aside_at = now() WHERE line = '{o}'")),
        ("a line's payer is immutable", format!("UPDATE budget.line SET payer = '{}' WHERE line = '{o}'", other.uuid())),
        ("a line ends once", format!("UPDATE budget.line SET absorbed = absorbed + 1 WHERE line = '{b}'")),
        ("a billed line is not released afterwards", format!("UPDATE budget.line SET state = 'released', billed = NULL, absorbed = NULL, allowance_id = NULL WHERE line = '{b}'")),
        ("a bill never passes its line", format!("UPDATE budget.line SET state = 'billed', billed = amount + 1, absorbed = 0, allowance_id = '{o}', ended_at = now() WHERE line = '{o}'")),
        ("a wallet is never deleted", format!("DELETE FROM budget.wallet WHERE payer = '{id}'")),
        ("a wallet's number is never lowered", format!("UPDATE budget.wallet SET next_seq = next_seq - 1 WHERE payer = '{id}'")),
        ("a wallet's payer is immutable", format!("UPDATE budget.wallet SET payer = '{}' WHERE payer = '{id}'", crate::fakes::test_payer().uuid())),
        ("a counter is never negative", format!("UPDATE budget.wallet SET held = -1 WHERE payer = '{id}'")),
        ("a reference with a newline", format!("INSERT INTO budget.top_up VALUES ('{id}', 99, 1, 'credit', E'a\\nb', 'k-nl', now())")),
        ("a reference with markup", format!("INSERT INTO budget.top_up VALUES ('{id}', 99, 1, 'credit', '<b>x</b>', 'k-ml', now())")),
        ("a reference of 201 characters", format!("INSERT INTO budget.top_up VALUES ('{id}', 99, 1, 'credit', repeat('a', 201), 'k-201', now())")),
        ("a top-up of nothing", format!("INSERT INTO budget.top_up VALUES ('{id}', 99, 0, 'credit', 'zero', 'k-0', now())")),
        ("a line with no amount", format!("INSERT INTO budget.line (line, payer, seq, unit_id, amount, state, set_aside_at) VALUES (gen_random_uuid(), '{id}', 99, gen_random_uuid(), 0, 'set_aside', now())")),
        ("a billed line with no allowance", format!("INSERT INTO budget.line (line, payer, seq, unit_id, amount, state, billed, absorbed, set_aside_at, ended_at) VALUES (gen_random_uuid(), '{id}', 99, gen_random_uuid(), 5, 'billed', 1, 0, now(), now())")),
        ("a line number used twice", format!("INSERT INTO budget.line (line, payer, seq, unit_id, amount, state, set_aside_at) SELECT gen_random_uuid(), payer, seq, unit_id, amount, state, set_aside_at FROM budget.line WHERE line = '{o}'")),
    ];
    for (what, sql) in &guards {
        refused(fx, sql, what).await;
    }
    assert_eq!(now_of(fx, p).await, before, "no refused statement moved a counter");
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    assert_eq!(everything(fx, p).await.len(), 3, "the top-up and the two lines, untouched");
}

async fn counts(fx: &Fixture, p: Payer) -> (i64, i64, i64, i64, i64) {
    let row = sqlx::query(
        "SELECT count(*), count(DISTINCT seq), coalesce(max(seq), 0), coalesce(min(seq), 0),
                (SELECT next_seq FROM budget.wallet WHERE payer = $1)
           FROM (SELECT seq FROM budget.line WHERE payer = $1 UNION ALL SELECT seq FROM budget.top_up WHERE payer = $1) x",
    )
    .bind(p)
    .fetch_one(&fx.pg().pool)
    .await
    .must();
    (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))
}

async fn one_lock_numbers_every_row_and_a_rolled_back_call_hands_its_numbers_back(fx: &Fixture) {
    // Twelve set-asides of two lines and twelve top-ups, all at once on one payer: one counter numbers them 1..N with no repeat and no gap.
    let p = wallet_of(fx, 1_000_000_000).await;
    let asks: Vec<[Line; 2]> = (0..12).map(|_| [fresh(10), fresh(10)]).collect();
    let set_asides = join_all(asks.iter().map(|two| fx.set_aside_of(p, two)));
    let top_ups = join_all((0..12).map(|i| {
        let name = format!("many-{i}");
        async move {
            fx.ledger
                .top_up(p, tu(5, TopUpKind::Credit, &name), idem(&name))
                .await
        }
    }));
    let (set_aside, topped) = futures_util::future::join(set_asides, top_ups).await;
    assert!(set_aside.iter().all(|a| *a == Ok(SetAside::Now)), "{set_aside:?}");
    assert!(topped.iter().all(|t| *t == Ok(ToppedUp::Now)), "{topped:?}");
    // the opening top-up, 12 top-ups and 24 lines
    assert_eq!(counts(fx, p).await, (37, 37, 37, 1, 38));
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());

    // A caller's transaction that rolls back takes its numbers and its held money with it, because both move in that transaction.
    let before = (now_of(fx, p).await, counts(fx, p).await);
    let mut tx = fx.pg().pool.begin().await.must();
    let got = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100), fresh(100), fresh(100)], WalletCoverage::OpenWallet).await;
    assert_eq!(got, Ok(SetAside::Now));
    tx.rollback().await.must();
    assert_eq!((now_of(fx, p).await, counts(fx, p).await), before);
    // ... and one that commits with the work it pays for keeps them, the next set-aside numbering on from there.
    let mut tx = fx.pg().pool.begin().await.must();
    let got = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100), fresh(100), fresh(100)], WalletCoverage::OpenWallet).await;
    assert_eq!(got, Ok(SetAside::Now));
    tx.commit().await.must();
    assert_eq!(counts(fx, p).await, (40, 40, 40, 1, 41));
    assert_eq!(fx.set_aside_of(p, &[fresh(1)]).await, Ok(SetAside::Now));
    assert_eq!(counts(fx, p).await, (41, 41, 41, 1, 42));

    // A refusal inside the caller's transaction wrote nothing, so the caller drops it (or commits it: either way nothing is there).
    let broke = wallet_of(fx, 0).await;
    let mut tx = fx.pg().pool.begin().await.must();
    let got = fx.pg().ledger.set_aside_in(&mut tx, broke, &[fresh(100)], WalletCoverage::OpenWallet).await.must();
    assert!(matches!(got, SetAside::OutOfMoney(_)), "{got:?}");
    tx.commit().await.must();
    assert_eq!(counts(fx, broke).await, (0, 0, 0, 0, 1));
}

async fn the_wallet_row_is_the_one_lock_and_a_read_never_waits(fx: &Fixture) {
    // Money for exactly one set-aside: fifty cents is above zero, and the line is a dollar fifty.
    let p = wallet_of(fx, 500_000).await;
    let ledger = fx.pg().ledger.clone();
    let mut tx = fx.pg().pool.begin().await.must();
    assert_eq!(ledger.set_aside_in(&mut tx, p, &[fresh(1_500_000)], WalletCoverage::OpenWallet).await, Ok(SetAside::Now));
    // The set-aside holds the wallet's row until its caller commits. A reader sees the wallet as it was, at once.
    let seen = within("a read while a set-aside holds the wallet", fx.ledger.wallet(p)).await.must();
    assert_eq!(seen.held, Usd::ZERO, "the set-aside is not committed");
    let options = ActivityOptions { limit: nz(10), after: None };
    let page = within("an activity page while a set-aside holds the wallet", fx.ledger.activity(p, options)).await.must();
    assert_eq!(page.items.len(), 1, "only the opening top-up is committed");
    // Every writer of this wallet waits behind it.
    let asked = [fresh(1_500_000)];
    let second = fx.set_aside_of(p, &asked);
    tokio::pin!(second);
    assert!(tokio::time::timeout(Duration::from_millis(250), &mut second).await.is_err(), "a second set-aside waits");
    let top = fx.ledger.top_up(p, tu(7, TopUpKind::Credit, "waits"), idem("waits"));
    tokio::pin!(top);
    assert!(tokio::time::timeout(Duration::from_millis(250), &mut top).await.is_err(), "a top-up waits");
    tx.commit().await.must();
    // The second set-aside asked while the first held the lock, so it was weighed AFTER the first took its money: refused. Weighed before
    // the wait, it would have said yes to money the first set-aside had already set aside, and the wallet could owe two lines.
    let got = within("the second set-aside after the commit", second).await;
    assert!(matches!(got, Ok(SetAside::OutOfMoney(_))), "money left was checked before the lock: {got:?}");
    assert_eq!(within("the top-up after the commit", top).await, Ok(ToppedUp::Now));
    assert_eq!(now_of(fx, p).await.held, usd(1_500_000));
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
}

async fn eight_top_ups_under_one_key_at_once_credit_once(fx: &Fixture) {
    let p = wallet_of(fx, 0).await;
    // An outside connection holds the wallet while all eight ask, so every one of them has asked before any is answered. Each must then
    // find the key in the rows the first one wrote: read before the lock, they would all see no key and all but one would be refused
    // by the key's unique index as a ledger bug, when the answer to a retry of a top-up is "already".
    let mut hold = fx.pg().pool.begin().await.must();
    sqlx::query("SELECT 1 FROM budget.wallet WHERE payer = $1 FOR UPDATE")
        .bind(p)
        .fetch_all(&mut *hold)
        .await
        .must();
    let all = join_all((0..8).map(|_| fx.ledger.top_up(p, tu(500, TopUpKind::Credit, "same"), idem("same"))));
    tokio::pin!(all);
    assert!(tokio::time::timeout(Duration::from_millis(250), &mut all).await.is_err(), "every top-up waits for the wallet");
    hold.rollback().await.must();
    let got = within("the eight top-ups after the release", all).await;
    let now = got.iter().filter(|g| **g == Ok(ToppedUp::Now)).count();
    let already = got.iter().filter(|g| **g == Ok(ToppedUp::Already)).count();
    assert_eq!((now, already), (1, 7), "{got:?}");
    assert_eq!(now_of(fx, p).await.balance, crate::wallet::Balance::InCredit(usd(500)));
}

async fn a_bill_locks_the_wallets_it_bills_in_payer_order(fx: &Fixture) {
    // Postgres locks the rows of `WHERE payer = ANY(..) FOR UPDATE` in the order its scan meets them, and on a table this small that is
    // wherever the tuples happen to sit, not the payers' order: the `ORDER BY payer` is the only thing that fixes it. One wallet held
    // from outside proves the order only when the scan's own order happens to put a lower wallet after it, which is about half the
    // layouts with two wallets. So each wallet but the lowest is held in turn: to get through every hold, all the wallets below the
    // held one must be met before it, and that is true of every hold only when the scan's order is ascending. Five wallets make that
    // one layout in 120, and a bill that does not sort is caught in the other 119.
    let mut wallets = Vec::new();
    for _ in 0..5 {
        wallets.push(wallet_of(fx, 10_000).await);
    }
    wallets.sort_by_key(|p| p.uuid());
    for held_at in (1..wallets.len()).rev() {
        let lines: Vec<Line> = wallets.iter().map(|_| fresh(100)).collect();
        for (p, line) in wallets.iter().zip(&lines) {
            fx.set_aside_of(*p, std::slice::from_ref(line)).await.must();
        }
        let held = *wallets.get(held_at).must();
        let mut hold = fx.pg().pool.begin().await.must();
        sqlx::query("SELECT 1 FROM budget.wallet WHERE payer = $1 FOR UPDATE")
            .bind(held)
            .fetch_all(&mut *hold)
            .await
            .must();
        // The bill names the highest payer's line first, so it is not the order the bill was told either.
        let parts: Vec<_> = lines.iter().rev().map(|l| (l.line_id, usd(10))).collect();
        let bill = fx.ledger.bill(BillOptions {
            allowance: AllowanceKey::named("c92-order"),
            floor: Usd::ZERO,
            parts: &parts,
            release: &[],
            keys_dead: true,
        });
        tokio::pin!(bill);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut bill).await.is_err(),
            "the bill waits for the held wallet"
        );
        // Waiting for the held wallet, it already holds every wallet below it: wallets are locked in payer order and not in the order
        // the bill names them, so two bills that share wallets cannot each hold one and wait for the other. The bill needs a
        // moment to reach its locks, so each lower wallet is probed until it is found held; a bill that never takes one never makes
        // its probe fail.
        for lower in wallets.iter().take(held_at) {
            let mut found_held = false;
            for _ in 0..250 {
                let probe = sqlx::query("SELECT 1 FROM budget.wallet WHERE payer = $1 FOR UPDATE NOWAIT")
                    .bind(*lower)
                    .fetch_all(&fx.pg().pool)
                    .await;
                match probe {
                    Err(sqlx::Error::Database(d)) if d.code().as_deref() == Some("55P03") => {
                        found_held = true;
                        break;
                    }
                    Err(other) => panic!("the probe of a lower wallet failed for another reason: {other:?}"),
                    Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
            assert!(
                found_held,
                "a wallet below the held one stayed free for five seconds while the bill waited: the wallets are not locked in payer order"
            );
        }
        hold.rollback().await.must();
        assert!(matches!(within("the bill after the release", bill).await, Ok(Billing::Now(_))));
    }
    for p in wallets {
        assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    }
}

async fn the_day_label_does_not_move_with_the_session_time_zone(fx: &Fixture) {
    let p = wallet_of(fx, 100_000).await;
    // 23:30 UTC on 2026-01-01 and then 00:30 UTC on the second: two bills, two labels.
    fx.clock.advance(Duration::from_secs(11 * 3_600 + 1_800));
    let (a, b) = (fresh(1_000), fresh(1_000));
    fx.set_aside_of(p, &[a, b]).await.must();
    bill_one(fx, &a, 300, "c92-zone-a").await;
    fx.clock.advance(Duration::from_secs(3_600));
    bill_one(fx, &b, 800, "c92-zone-b").await;
    let jan1 = Day::from_ymd(2026, 1, 1).must();
    let jan2 = Day::from_ymd(2026, 1, 2).must();
    let want = vec![
        DailyTotal { day: jan2, topped_up: Usd::ZERO, billed: usd(800), absorbed: Usd::ZERO },
        DailyTotal { day: jan1, topped_up: usd(100_000), billed: usd(300), absorbed: Usd::ZERO },
    ];
    let two = std::num::NonZeroU8::new(2).must();
    // A server that is not set to UTC is a real case (initdb takes the machine's zone), and a test database defaults to UTC and would
    // never see it: so each zone gets a ledger of its own whose connections are in it.
    for zone in ["UTC", "America/Chicago", "Asia/Tokyo", "Pacific/Auckland"] {
        // sqlx opens every session with `TimeZone = UTC` as a startup parameter, which beats the `options` one, so the zone is set
        // after the connection is made.
        let options = PgConnectOptions::from_str(&fx.pg().scratch.url()).must();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(10))
            .after_connect(move |conn, _meta| {
                Box::pin(async move {
                    sqlx::query(&format!("SET TimeZone = '{zone}'"))
                        .execute(conn)
                        .await
                        .map(|_done| ())
                })
            })
            .connect_with(options)
            .await
            .must_with("connect in another time zone");
        let shown: String = sqlx::query_scalar("SHOW TimeZone").fetch_one(&pool).await.must();
        assert_eq!(shown, zone, "the session really is in that zone");
        let ledger = PgLedger::open(
            pool.clone(),
            Setup {
                policy: suite_policy(),
                clock: fx.clock.clock(),
                payers: &[],
            },
        )
        .await
        .must();
        assert_eq!(ledger.daily_totals(p, two).await, Ok(want.clone()), "{zone}");
        drop(ledger);
        pool.close().await;
    }
}

async fn audit_sees_a_counter_that_no_longer_matches_its_rows(fx: &Fixture) {
    let p = wallet_of(fx, 1_000).await;
    fx.set_aside_of(p, &[fresh(300)]).await.must();
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    // An outside writer moves each counter by hand; the audit names the counter and both numbers.
    for (counter, column) in [
        (WalletCounter::ToppedUp, "topped_up"),
        (WalletCounter::TransferredIn, "transferred_in"),
        (WalletCounter::Billed, "billed"),
        (WalletCounter::TransferredOut, "transferred_out"),
        (WalletCounter::Held, "held"),
    ] {
        let stored: String = sqlx::query_scalar(&format!("SELECT {column}::text FROM budget.wallet WHERE payer = $1"))
            .bind(p)
            .fetch_one(&fx.pg().pool)
            .await
            .must();
        let stored: i64 = stored.parse().must();
        sqlx::query(&format!("UPDATE budget.wallet SET {column} = {column} + 7 WHERE payer = $1"))
            .bind(p)
            .execute(&fx.pg().pool)
            .await
            .must();
        let drift = fx.ledger.audit_wallet(p).await.must();
        assert_eq!(drift.len(), 1, "{counter:?}: {drift:?}");
        let d = drift.first().must();
        assert_eq!(d.counter, counter);
        assert_eq!(d.stored, usd(stored + 7));
        assert_eq!(d.recomputed, usd(stored));
        sqlx::query(&format!("UPDATE budget.wallet SET {column} = {column} - 7 WHERE payer = $1"))
            .bind(p)
            .execute(&fx.pg().pool)
            .await
            .must();
        assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    }
}

async fn after_reset_a_zero_prepaid_balance_does_not_refuse_a_set_aside(fx: &Fixture) {
    // A payer with a $1 daily cap and no prepaid balance.
    let p = fx.capped_payer(DayCap::Limited(usd(1_000_000))).await;
    assert_eq!(fx.ledger.open_wallet(p).await, Ok(crate::reads::Applied::Now));

    // Empty prepaid balance: a research line is refused before the reset (OpenWallet and FullAmount both see Closed).
    let mut tx = fx.pg().pool.begin().await.must();
    let refused = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100)], WalletCoverage::OpenWallet).await.must();
    assert!(matches!(refused, SetAside::OutOfMoney(_)), "empty balance must refuse (OpenWallet) before reset: {refused:?}");
    tx.rollback().await.must();

    let mut tx = fx.pg().pool.begin().await.must();
    let refused_full = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100)], WalletCoverage::FullAmount).await.must();
    assert!(matches!(refused_full, SetAside::OutOfMoney(_)), "empty balance must refuse (FullAmount) before reset: {refused_full:?}");
    tx.rollback().await.must();

    // Advance the period; the payer is now on its daily cap, not its prepaid balance.
    let first_period = fx.pg().ledger.daily_budget_period(p).await.must().must_with("a limited payer has a period");
    let reset = fx.pg().ledger.reset_daily_budget(p, &first_period).await.must();
    assert!(
        matches!(reset, BudgetReset::Reset { remaining: crate::reads::Remaining::Left(left), .. } if left == usd(1_000_000)),
        "first reset must report exact remaining headroom: {reset:?}"
    );

    // A stale token is refused; the caller must re-read before retrying.
    assert_eq!(fx.pg().ledger.reset_daily_budget(p, &first_period).await.must(), BudgetReset::PeriodChanged);

    // Same zero prepaid balance — set_aside_in now succeeds because the daily cap is the gate (both coverage modes).
    let mut tx = fx.pg().pool.begin().await.must();
    let got = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100)], WalletCoverage::OpenWallet).await.must();
    assert_eq!(got, SetAside::Now, "daily-budget payer must pass set_aside_in (OpenWallet) with zero prepaid: {got:?}");
    tx.commit().await.must();

    let mut tx = fx.pg().pool.begin().await.must();
    let got_full = fx.pg().ledger.set_aside_in(&mut tx, p, &[fresh(100)], WalletCoverage::FullAmount).await.must();
    assert_eq!(got_full, SetAside::Now, "daily-budget payer must pass set_aside_in (FullAmount) with zero prepaid: {got_full:?}");
    tx.commit().await.must();

    // The wallet shows DailyBudget, not Closed.
    assert_eq!(now_of(fx, p).await.state, WalletState::DailyBudget);
}

async fn daily_budget_period_ignores_zero_cap_and_missing_payer(fx: &Fixture) {
    // A payer not in the database reports no period, not a fault.
    let missing = crate::fakes::test_payer();
    assert_eq!(fx.pg().ledger.daily_budget_period(missing).await, Ok(None));

    // A payer whose daily cap amount is zero is not eligible for a budget period.
    let zero_cap = fx.capped_payer(DayCap::Limited(usd(0))).await;
    assert_eq!(fx.pg().ledger.daily_budget_period(zero_cap).await, Ok(None));
}

async fn set_closed_work_hold_reduces_held_to_ceiling_and_frees_credit(fx: &Fixture) {
    let p = wallet_of(fx, 500_000).await;

    // An actual-cost line: the authorized amount is 266622, billing is not capped by it.
    let lid = LineId::from_uuid(uuid::Uuid::new_v4()).must();
    let uid = UnitId::from_uuid(uuid::Uuid::new_v4()).must();
    let line = Line::actual_cost(lid, uid, usd(266_622)).must();
    assert_eq!(fx.set_aside_of(p, &[line]).await, Ok(SetAside::Now));
    assert_eq!(now_of(fx, p).await.held, usd(266_622));

    // set_closed_work_hold_in adjusts the hold to the ceiling; the wallet releases the difference.
    let ceiling = Ceiling::new(usd(4_039));
    for _ in 0..2 {
        let mut tx = fx.pg().pool.begin().await.must();
        assert_eq!(
            fx.pg().ledger.set_closed_work_hold_in(&mut tx, p, lid, ceiling).await.must(),
            usd(4_039),
        );
        tx.commit().await.must();
        assert_eq!(now_of(fx, p).await.held, usd(4_039));
        assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    }
    let states = fx.ledger.lines(p, &[lid]).await.must();
    assert_eq!(states, [(lid, crate::wallet::LineState::SetAside { amount: usd(4_039) })]);

    // The freed credit (266622 - 4039 = 262583) is available: an independent line takes it with FullAmount.
    let new_line = fresh(262_583);
    let mut tx = fx.pg().pool.begin().await.must();
    let got = fx.pg().ledger.set_aside_in(&mut tx, p, &[new_line], WalletCoverage::FullAmount).await.must();
    tx.commit().await.must();
    assert_eq!(got, SetAside::Now);

    // Late actual 6100: the actual-cost line is billed at the real cost, past the closed ceiling of 4039.
    let parts = [(lid, usd(6_100))];
    let options = BillOptions {
        allowance: AllowanceKey::named("c92-actual-hold"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    assert!(matches!(fx.ledger.bill(options).await, Ok(Billing::Now(_))));
    assert_eq!(fx.ledger.bill(options).await, Ok(Billing::Already));
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    let states = fx.ledger.lines(p, &[lid]).await.must();
    assert!(matches!(
        states.first(),
        Some((id, crate::wallet::LineState::Billed { amount, billed, absorbed, .. }))
        if *id == lid && *amount == usd(266_622) && *billed == usd(6_100) && *absorbed == Usd::ZERO
    ));
    assert_eq!(now_of(fx, p).await.held, usd(262_583));
}

async fn a_read_is_the_statements_it_says_it_is(fx: &Fixture) {
    let p = wallet_of(fx, 10_000).await;
    fx.set_aside_of(p, &[fresh(100)]).await.must();
    let log = SpanLog::default();
    let _guard = log.install();
    arm(fx, &log).await;
    // The audit is ONE statement, so its counters and its sums are one snapshot: read apart, a set-aside committing between them would
    // report drift that is not there.
    mark(fx, &log).await;
    fx.ledger.audit_wallet(p).await.must();
    assert_eq!(statements(fx, &log).await, 1, "audit_wallet is one statement");
    mark(fx, &log).await;
    now_of(fx, p).await;
    assert_eq!(statements(fx, &log).await, 1, "wallet is one statement");
    mark(fx, &log).await;
    assert_eq!(fx.ledger.open_wallet(p).await, Ok(crate::reads::Applied::Already));
    assert_eq!(statements(fx, &log).await, 1, "open_wallet is one statement");
    // The wallet check is its own statement before the page, and the page is one: a wallet is never deleted, so nothing can change
    // between them.
    mark(fx, &log).await;
    let options = ActivityOptions { limit: nz(5), after: None };
    fx.ledger.activity(p, options).await.must();
    assert_eq!(statements(fx, &log).await, 2, "activity is the check and the page");
    mark(fx, &log).await;
    fx.ledger.daily_totals(p, std::num::NonZeroU8::new(7).must()).await.must();
    assert_eq!(statements(fx, &log).await, 2, "daily_totals is the check and the days");
}

async fn post_reset_admission_and_negative_reset_headroom(fx: &Fixture) {
    use crate::ledger::{Admin, Reads, Scope};
    use crate::reads::Remaining;

    let p = fx.capped_payer(DayCap::Limited(usd(1_000))).await;
    let al = fx.allowance(p, &crate::fakes::test_allowance_key(), usd(2_000)).await.must();
    let worker = super::work::Worker::on(&fx.pg().pool).await;
    let work_key = crate::ids::WorkKey::from(uuid::Uuid::new_v4());
    let work = al.work(&work_key, worker.authority()).await.must();

    // Spend 400 (settled) and hold an open purchase of 300 in generation 0.
    let spend = work.spend();
    spend.pay(crate::usd::Price::new(usd(400)).must(), || async { Ok::<_, crate::cost::MeteredFailure<()>>(crate::cost::MeteredReply::new((), crate::cost::CallCost::stated(usd(400)))) }).await.must();
    let _open = work.reserve_purchase(crate::ids::ReservationId::for_new_row(), crate::usd::Price::new(usd(300)).must()).await.must();

    let today = Day::of(fx.clock.now());
    let before = fx.pg().ledger.admission(Scope::PayerDay { payer: p.into(), day: today }).await.must();
    assert_eq!((before.counted.at_most(), before.unconfirmed), (usd(700), usd(300)));

    // Lower cap below carried open purchase (200 < 300), then reset the daily budget period.
    fx.pg().ledger.set_day_cap(p.into(), DayCap::Limited(usd(200))).await.must();
    let period = fx.pg().ledger.daily_budget_period(p).await.must().must_with("limited payer has a period");
    let reset = fx.pg().ledger.reset_daily_budget(p, &period).await.must();
    assert!(
        matches!(reset, BudgetReset::Reset { remaining: Remaining::Over(over), .. } if over == usd(100)),
        "carried 300 over 200 cap must report Remaining::Over(100), not clamped zero: {reset:?}"
    );

    // Post-reset: Reads::admission(PayerDay) excludes wiped gen-0 settled 400, retains carried 300.
    let after = fx.pg().ledger.admission(Scope::PayerDay { payer: p.into(), day: today }).await.must();
    assert_eq!(
        (after.counted.at_most(), after.unconfirmed),
        (usd(300), usd(300)),
        "post-reset PayerDay admission must match day_verdict (active generation + carried purchases)"
    );

    // Dated read on an earlier day excludes future-day open purchases (`<`), while live `day_verdict`
    // retains `<>` so a clock-skewed worker behind UTC midnight cannot bypass today's open purchase.
    let yesterday = today.pred().must();
    let past_adm = fx.pg().ledger.admission(Scope::PayerDay { payer: p.into(), day: yesterday }).await.must();
    assert_eq!(
        (past_adm.counted.at_most(), past_adm.unconfirmed),
        (Usd::ZERO, Usd::ZERO),
        "dated admission(yesterday) must not count today's open purchase"
    );
    let skewed_outcome: String = sqlx::query_scalar("SELECT (budget.day_verdict($1, $2, 1)).outcome")
        .bind(p.uuid())
        .bind(yesterday.date())
        .fetch_one(&fx.pg().pool)
        .await
        .must();
    assert_eq!(
        skewed_outcome, "exhausted",
        "live day_verdict must still count newer-day open purchases against clock-skewed workers"
    );
}
