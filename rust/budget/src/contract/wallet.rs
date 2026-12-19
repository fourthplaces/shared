//! C87 to C91: the wallet, on both ledgers. What a wallet holds and says (C87), what a set-aside needs and what it sets aside (C88), when
//! and how a piece of work is billed (C89), what the activity lists and how it pages (C90), and the day totals (C91). C92 is the part
//! that is a Postgres fact (`wallet_pg.rs`).
//!
//! Money in these checks is plain micro-dollars. The words of the design's worked example (a $0.50 wallet, a $1.50 line, six asks at
//! once) are the numbers of C88.

use std::num::NonZeroU8;
use std::time::Duration;

use futures_util::future::join_all;
use uuid::Uuid;

use crate::cost::CallCost;
use crate::engine::Engine;
use crate::errors::{LedgerFault, ReadError, Sqlstate, WalletError};
use crate::fakes::{Op, Script};
use crate::ids::{
    AllowanceKey, AnyPayer, BadValue, Cap, Day, DayCap, IdemKey, LineId, Payer, Reference,
    UnitId, WorkKey,
};
use crate::reads::{Applied, Scope, Sum};
use crate::usd::Usd;
use crate::wallet::{
    AuditWallet, SetAside, Balance, Bill, DailyTotal, Activity, BillOptions, Billing, Line, LineState, ActivityOptions,
    ToppedUp, TopUp, TopUpKind, WalletNow, WalletState, Wallets,
};

use super::fixture::{Fixture, Kind, Unit};
use super::kit::*;

// ---- the kit ------------------------------------------------------------------------------------

pub(super) fn tu(amount: i64, kind: TopUpKind, reference: &str) -> TopUp {
    TopUp {
        amount: Cap::new(usd(amount)).must(),
        kind,
        reference: Reference::new(reference).must(),
    }
}

pub(super) fn idem(name: &str) -> IdemKey {
    IdemKey::from_test_name(name)
}

/// A line of its own, in a unit of its own.
pub(super) fn fresh(amount: i64) -> Line {
    in_unit(UnitId::from_uuid(Uuid::new_v4()).must(), amount)
}

/// A line of its own, in `unit`.
pub(super) fn in_unit(unit: UnitId, amount: i64) -> Line {
    Line::of(LineId::from_uuid(Uuid::new_v4()).must(), unit, usd(amount)).must()
}

/// A payer with an open wallet and `topped` paid in (nothing when zero).
pub(super) async fn wallet_of(fx: &Fixture, topped: i64) -> Payer {
    let p = fx.capped_payer(DayCap::Unmetered).await;
    assert_eq!(fx.ledger.open_wallet(p).await, Ok(Applied::Now));
    if topped > 0 {
        let first = fx
            .ledger
            .top_up(p, tu(topped, TopUpKind::Credit, "opening"), idem("opening"))
            .await;
        assert_eq!(first, Ok(ToppedUp::Now));
    }
    p
}

pub(super) async fn now_of(fx: &Fixture, p: Payer) -> WalletNow {
    fx.ledger.wallet(p).await.must()
}

fn in_credit(n: i64) -> Balance {
    Balance::InCredit(usd(n))
}

/// Every page of the activity, `limit` rows at a time. A cursor that never reaches the end is a failed check, not a hang.
pub(super) async fn pages(fx: &Fixture, p: Payer, limit: u32) -> Vec<Vec<Activity>> {
    let mut out = Vec::new();
    let mut after = None;
    for _ in 0..10_000 {
        let options = ActivityOptions {
            limit: nz(limit),
            after,
        };
        let page = fx.ledger.activity(p, options).await.must();
        out.push(page.items);
        match page.next {
            Some(c) => after = Some(c),
            None => return out,
        }
    }
    panic!("the activity never reached its last page: a cursor that does not move");
}

pub(super) async fn everything(fx: &Fixture, p: Payer) -> Vec<Activity> {
    pages(fx, p, 1_000).await.into_iter().flatten().collect()
}

/// The allowance's floor, the one figure a bill is split from.
async fn floor_of(fx: &Fixture, u: &Unit) -> Usd {
    fx.flush().await;
    fx.ledger
        .spend(Scope::Allowance(u.akey))
        .await
        .must()
        .sum()
        .bounds()
        .0
        .at_least()
}

/// Bills one line at `share`, on an allowance nobody opened, and says it landed.
pub(super) async fn bill_one(fx: &Fixture, l: &Line, share: i64, allowance: &'static str) {
    let parts = [(l.line_id, usd(share))];
    let f = BillOptions {
        allowance: never_opened(allowance),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    assert!(matches!(fx.ledger.bill(f).await, Ok(Billing::Now(_))));
}

/// An allowance no payer ever opened: the money of a unit that failed before it started has no floor, so it is billed zero.
fn never_opened(name: &'static str) -> AllowanceKey {
    AllowanceKey::named(name)
}

/// The ledger's own refusal of a repeated primary key: what a line id the ledger already holds comes back as.
fn is_a_repeated_key(e: &WalletError) -> bool {
    matches!(
        e,
        WalletError::Ledger(LedgerFault::Bug { sqlstate: Sqlstate::Code(c), .. }) if c == b"23505"
    )
}

// ---- authority for named-work checks ------------------------------------------------------------

/// An authority that always passes, for checks that need `Allowance::work` without a real worker.
pub(super) fn suite_authority(fx: &Fixture) -> crate::authority::Authority {
    match fx.kind() {
        Kind::Fake => fx.fake().authority().0,
        Kind::Pg => crate::pg::authority(std::sync::Arc::new(SuiteAuthority)),
    }
}

#[cfg(feature = "pg")]
struct SuiteAuthority;

#[cfg(feature = "pg")]
#[async_trait::async_trait]
impl crate::pg::PurchaseAuthority for SuiteAuthority {
    async fn check_in(
        &self,
        _tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), crate::errors::AuthorityFailed> {
        Ok(())
    }
}

// ---- C87 ----------------------------------------------------------------------------------------

/// C87: a wallet is opened once, takes money in once under a key, and says what it holds. Nobody declared the payer and a declared
/// payer with no wallet are two answers; a ledger that cannot answer is a fault and never an empty wallet.
pub(super) async fn c87(fx: &Fixture) {
    the_checked_values();
    nobody_declared_and_declared_without_a_wallet_are_two_answers(fx).await;
    a_top_up_credits_once_and_a_key_reused_for_something_else_is_refused(fx).await;
    a_ledger_that_cannot_answer_is_a_fault_and_never_an_empty_wallet(fx).await;
}

fn the_checked_values() {
    // A reference is an identifier: a top-up is never changed or deleted and the customer reads it.
    let long = "a".repeat(200);
    for good in ["opening", "ben-oct-2026", "a.b_c:d/e#f-g", long.as_str()] {
        assert_eq!(Reference::new(good).must().as_str(), good);
    }
    let too_long = "a".repeat(201);
    for bad in ["", "abc\n", " a", "a b", "<b>x</b>", "a;b", "caf\u{e9}", too_long.as_str()] {
        assert_eq!(Reference::new(bad), Err(BadValue::NotAReference), "{bad:?}");
    }
    let (line, unit) = (
        LineId::from_uuid(Uuid::new_v4()).must(),
        UnitId::from_uuid(Uuid::new_v4()).must(),
    );
    assert_eq!(Line::of(line, unit, Usd::ZERO), Err(BadValue::Zero));
    assert_eq!(LineId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
    assert_eq!(UnitId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
}

async fn nobody_declared_and_declared_without_a_wallet_are_two_answers(fx: &Fixture) {
    let ghost = crate::fakes::test_payer();
    let options = ActivityOptions {
        limit: nz(5),
        after: None,
    };
    let week = NonZeroU8::new(7).must();
    let unknown = ReadError::UnknownPayer(AnyPayer::Capped(ghost));
    assert_eq!(fx.ledger.wallet(ghost).await, Err(unknown.clone()));
    assert_eq!(fx.ledger.activity(ghost, options).await, Err(unknown.clone()));
    assert_eq!(fx.ledger.daily_totals(ghost, week).await, Err(unknown.clone()));
    assert_eq!(fx.ledger.audit_wallet(ghost).await, Err(unknown));
    assert_eq!(fx.ledger.open_wallet(ghost).await, Err(WalletError::UnknownPayer(ghost)));
    // A payer nobody declared has no wallet either, and the write says that.
    let top = fx.ledger.top_up(ghost, tu(100, TopUpKind::Credit, "x"), idem("x")).await;
    assert_eq!(top, Err(WalletError::NoWallet(ghost)));
    assert_eq!(fx.set_aside_of(ghost, &[fresh(10)]).await, Ok(SetAside::NoWallet));

    let p = fx.capped_payer(DayCap::Unmetered).await;
    let none = ReadError::NoWallet(p);
    assert_eq!(fx.ledger.wallet(p).await, Err(none.clone()));
    assert_eq!(fx.ledger.activity(p, options).await, Err(none.clone()));
    assert_eq!(fx.ledger.daily_totals(p, week).await, Err(none.clone()));
    assert_eq!(fx.ledger.audit_wallet(p).await, Err(none));
    let top = fx.ledger.top_up(p, tu(100, TopUpKind::Credit, "x"), idem("x")).await;
    assert_eq!(top, Err(WalletError::NoWallet(p)));
    assert_eq!(fx.set_aside_of(p, &[fresh(10)]).await, Ok(SetAside::NoWallet));

    assert_eq!(fx.ledger.open_wallet(p).await, Ok(Applied::Now));
    assert_eq!(fx.ledger.open_wallet(p).await, Ok(Applied::Already));
    // Nothing paid in is not money left above zero: a new wallet is closed, and says so with a short of nothing.
    assert_eq!(
        now_of(fx, p).await,
        WalletNow {
            balance: in_credit(0),
            held: Usd::ZERO,
            state: WalletState::Closed { short: Usd::ZERO },
        }
    );
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    let page = fx.ledger.activity(p, options).await.must();
    assert!(page.items.is_empty() && page.next.is_none());
    let days = fx.ledger.daily_totals(p, week).await.must();
    assert_eq!(days.len(), 7);
}

async fn a_top_up_credits_once_and_a_key_reused_for_something_else_is_refused(fx: &Fixture) {
    let p = wallet_of(fx, 0).await;
    let opening = tu(1_000, TopUpKind::Credit, "opening");
    assert_eq!(fx.ledger.top_up(p, opening.clone(), idem("opening")).await, Ok(ToppedUp::Now));
    assert_eq!(fx.ledger.top_up(p, opening.clone(), idem("opening")).await, Ok(ToppedUp::Already));
    assert_eq!(now_of(fx, p).await.balance, in_credit(1_000), "the same top-up credited once");

    // The key is the top-up's identity: reused for another amount, kind or reference it refuses, and credits nothing.
    for asked in [
        tu(2_000, TopUpKind::Credit, "opening"),
        tu(1_000, TopUpKind::Payment, "opening"),
        tu(1_000, TopUpKind::Credit, "another-name"),
    ] {
        assert_eq!(
            fx.ledger.top_up(p, asked.clone(), idem("opening")).await,
            Ok(ToppedUp::KeyConflict {
                recorded: opening.clone(),
                asked,
            })
        );
    }
    assert_eq!(now_of(fx, p).await.balance, in_credit(1_000), "a refused key credited nothing");
    assert_eq!(
        now_of(fx, p).await.state,
        WalletState::Open { spare: usd(1_000) }
    );

    // A key belongs to its wallet: another wallet's top-up under the same key is its own.
    let other = wallet_of(fx, 0).await;
    let same_words = tu(1_000, TopUpKind::Credit, "opening");
    assert_eq!(fx.ledger.top_up(other, same_words, idem("opening")).await, Ok(ToppedUp::Now));
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    assert!(fx.ledger.audit_wallet(other).await.must().is_empty());
}

async fn a_ledger_that_cannot_answer_is_a_fault_and_never_an_empty_wallet(fx: &Fixture) {
    let p = wallet_of(fx, 1_000).await;
    let page_options = ActivityOptions {
        limit: nz(5),
        after: None,
    };
    let week = NonZeroU8::new(7).must();
    let credit = || tu(5, TopUpKind::Credit, "faulted");
    let line = fresh(10);
    let parts = [(line.line_id, usd(1))];
    let options = || BillOptions {
        allowance: never_opened("c87-fault"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    match fx.kind() {
        Kind::Fake => {
            for op in [Op::Wallet, Op::Activity, Op::Lines, Op::DailyTotals, Op::AuditWallet] {
                fx.st.push(Script::FailNext {
                    op,
                    fault: LedgerFault::Unavailable,
                });
                let got = match op {
                    Op::Wallet => fx.ledger.wallet(p).await.err(),
                    Op::Activity => fx.ledger.activity(p, page_options).await.err(),
                    Op::Lines => fx.ledger.lines(p, &[line.line_id]).await.err(),
                    Op::DailyTotals => fx.ledger.daily_totals(p, week).await.err(),
                    _ => fx.ledger.audit_wallet(p).await.err(),
                };
                assert_eq!(
                    got,
                    Some(ReadError::Ledger(LedgerFault::Unavailable)),
                    "{op:?} must fault, never read an empty wallet"
                );
            }
            for op in [Op::OpenWallet, Op::TopUp, Op::Bill] {
                fx.st.push(Script::FailNext {
                    op,
                    fault: LedgerFault::Unavailable,
                });
                let got = match op {
                    Op::OpenWallet => fx.ledger.open_wallet(p).await.err(),
                    Op::TopUp => fx.ledger.top_up(p, credit(), idem("faulted")).await.err(),
                    _ => fx.ledger.bill(options()).await.err(),
                };
                assert_eq!(got, Some(WalletError::Ledger(LedgerFault::Unavailable)), "{op:?}");
            }
            // A lost ack: the money landed and the caller was told nothing. Asking again under the same key is a replay, so the
            // retry that every caller is told to make cannot credit twice.
            fx.st.push(Script::FailAfterCommit {
                op: Op::TopUp,
                fault: LedgerFault::Unavailable,
            });
            let lost = fx.ledger.top_up(p, credit(), idem("faulted")).await;
            assert_eq!(lost, Err(WalletError::Ledger(LedgerFault::Unavailable)));
            assert_eq!(fx.ledger.top_up(p, credit(), idem("faulted")).await, Ok(ToppedUp::Already));
            assert_eq!(now_of(fx, p).await.balance, in_credit(1_005));
        }
        Kind::Pg => {
            let dead = super::fixture::dead_pg_ledger(fx).await;
            let fault = |e: &ReadError| matches!(e, ReadError::Ledger(_));
            assert!(fault(&dead.wallet(p).await.must_err()));
            assert!(fault(&dead.activity(p, page_options).await.must_err()));
            assert!(fault(&dead.lines(p, &[line.line_id]).await.must_err()));
            assert!(fault(&dead.daily_totals(p, week).await.must_err()));
            assert!(fault(&dead.audit_wallet(p).await.must_err()));
            let wrote = |e: WalletError| matches!(e, WalletError::Ledger(_));
            assert!(wrote(dead.open_wallet(p).await.must_err()));
            assert!(wrote(dead.top_up(p, credit(), idem("faulted")).await.must_err()));
            assert!(wrote(dead.bill(options()).await.must_err()));
        }
    }
}

// ---- C88 ----------------------------------------------------------------------------------------

/// C88: a set-aside needs money left above zero, and sets the WHOLE of its lines aside even when that is more than money left. That one
/// rule, taken under one lock, is what bounds the debt of a wallet at its biggest set-aside however many asks arrive at once.
pub(super) async fn c88(fx: &Fixture) {
    a_set_aside_needs_money_left_above_zero_and_sets_its_whole_amount_aside(fx).await;
    a_set_aside_that_cannot_land_writes_nothing(fx).await;
    six_asks_at_once_for_the_last_fifty_cents_land_one_and_the_debt_stops_at_its_line(fx).await;
    a_wallet_in_debt_is_paid_down_first_by_the_next_top_up(fx).await;
}

async fn a_set_aside_needs_money_left_above_zero_and_sets_its_whole_amount_aside(fx: &Fixture) {
    // Fifty cents is above zero, so a line of a dollar fifty is set aside whole.
    let p = wallet_of(fx, 500_000).await;
    assert_eq!(fx.set_aside_of(p, &[fresh(1_500_000)]).await, Ok(SetAside::Now));
    let closed = WalletNow {
        balance: in_credit(500_000),
        held: usd(1_500_000),
        state: WalletState::Closed { short: usd(1_000_000) },
    };
    assert_eq!(now_of(fx, p).await, closed);
    // The refusal carries the very read a dashboard shows, and wrote nothing.
    assert_eq!(fx.set_aside_of(p, &[fresh(1_500_000)]).await, Ok(SetAside::OutOfMoney(closed)));
    assert_eq!(now_of(fx, p).await, closed);
    assert_eq!(everything(fx, p).await.len(), 2, "the opening top-up and the one line");

    // Paid in but still short: closed. Money left above zero opens it again, and the next line is set aside whole.
    fx.ledger.top_up(p, tu(600_000, TopUpKind::Payment, "second"), idem("second")).await.must();
    assert_eq!(now_of(fx, p).await.state, WalletState::Closed { short: usd(400_000) });
    assert_eq!(fx.set_aside_of(p, &[fresh(10)]).await.must(), SetAside::OutOfMoney(now_of(fx, p).await));
    fx.ledger.top_up(p, tu(500_000, TopUpKind::Payment, "third"), idem("third")).await.must();
    assert_eq!(now_of(fx, p).await.state, WalletState::Open { spare: usd(100_000) });
    assert_eq!(fx.set_aside_of(p, &[fresh(1_500_000)]).await, Ok(SetAside::Now));
    let now = now_of(fx, p).await;
    assert_eq!(now.held, usd(3_000_000));
    assert_eq!(now.balance, in_credit(1_600_000));
    assert_eq!(now.state, WalletState::Closed { short: usd(1_400_000) });
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());

    // Nothing to set aside is a vacuous yes for an open wallet and still a refusal for a closed one, and writes nothing either way.
    let rich = wallet_of(fx, 1_000).await;
    assert_eq!(fx.set_aside_of(rich, &[]).await, Ok(SetAside::Now));
    assert_eq!(everything(fx, rich).await.len(), 1, "only the top-up");
    assert_eq!(fx.set_aside_of(p, &[]).await.must(), SetAside::OutOfMoney(now_of(fx, p).await));
}

async fn a_set_aside_that_cannot_land_writes_nothing(fx: &Fixture) {
    let p = wallet_of(fx, 10_000_000).await;
    let (a, b) = (fresh(100), fresh(200));
    assert_eq!(fx.set_aside_of(p, &[a, b]).await, Ok(SetAside::Now));
    let held = now_of(fx, p).await.held;
    assert_eq!(held, usd(300));
    // A line id the ledger holds is the caller's bug, refused by the ledger's own key; so is one named twice. The batch is all or none:
    // the new line beside a repeated one is not written.
    let x = fresh(50);
    let again = fx.set_aside_of(p, &[a]).await.must_err();
    assert!(is_a_repeated_key(&again), "{again:?}");
    let beside = fx.set_aside_of(p, &[x, a]).await.must_err();
    assert!(is_a_repeated_key(&beside), "{beside:?}");
    let y = fresh(60);
    let twice = Line::of(y.line_id, UnitId::from_uuid(Uuid::new_v4()).must(), usd(70)).must();
    let both = fx.set_aside_of(p, &[y, twice]).await.must_err();
    assert!(is_a_repeated_key(&both), "{both:?}");
    assert_eq!(now_of(fx, p).await.held, held, "a refused batch set nothing aside");
    assert_eq!(everything(fx, p).await.len(), 3, "the top-up and two lines");
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
}

async fn six_asks_at_once_for_the_last_fifty_cents_land_one_and_the_debt_stops_at_its_line(
    fx: &Fixture,
) {
    let p = wallet_of(fx, 500_000).await;
    let asks: Vec<Line> = (0..6).map(|_| fresh(1_500_000)).collect();
    let answers = join_all(asks.iter().map(|l| fx.set_aside_of(p, std::slice::from_ref(l)))).await;
    let landed: Vec<&Line> = asks
        .iter()
        .zip(&answers)
        .filter(|(_, a)| matches!(a, Ok(SetAside::Now)))
        .map(|(l, _)| l)
        .collect();
    let refused = answers.iter().filter(|a| matches!(a, Ok(SetAside::OutOfMoney(_)))).count();
    assert_eq!((landed.len(), refused), (1, 5), "{answers:?}");
    assert_eq!(everything(fx, p).await.len(), 2, "the top-up and the one line that landed");

    // The one job set aside ends at two dollars: billed its line, never past it, and the dollar past it is absorbed by the operator, written down.
    let Some(line) = landed.first() else {
        panic!("one ask landed")
    };
    let parts = [(line.line_id, usd(2_000_000))];
    let options = BillOptions {
        allowance: never_opened("c88-race"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    let bill = Bill {
        billed: usd(1_500_000),
        absorbed: usd(500_000),
    };
    assert_eq!(fx.ledger.bill(options).await, Ok(Billing::Now(bill)));
    assert_eq!(
        now_of(fx, p).await,
        WalletNow {
            balance: Balance::Overdrawn(usd(1_000_000)),
            held: Usd::ZERO,
            state: WalletState::Closed { short: usd(1_000_000) },
        }
    );
    // A closed wallet still reads: everything above works on a wallet in debt.
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());

    // Several set-asides one after the other, each taken while money left was above zero: the debt is under the biggest of them.
    let q = wallet_of(fx, 1_000_000).await;
    let first = fresh(3_000_000);
    assert_eq!(fx.set_aside_of(q, &[first]).await, Ok(SetAside::Now));
    fx.ledger.top_up(q, tu(2_500_000, TopUpKind::Payment, "q2"), idem("q2")).await.must();
    let second = fresh(3_000_000);
    assert_eq!(fx.set_aside_of(q, &[second]).await, Ok(SetAside::Now), "money left was 500000 when it asked");
    let parts = [(first.line_id, usd(9_000_000)), (second.line_id, usd(9_000_000))];
    let options = BillOptions {
        allowance: never_opened("c88-debt"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    assert_eq!(
        fx.ledger.bill(options).await,
        Ok(Billing::Now(Bill {
            billed: usd(6_000_000),
            absorbed: usd(12_000_000),
        }))
    );
    // 3.5M paid in, 6M billed: 2.5M of debt, under the 3M of the biggest set-aside.
    assert_eq!(now_of(fx, q).await.balance, Balance::Overdrawn(usd(2_500_000)));
}

async fn a_wallet_in_debt_is_paid_down_first_by_the_next_top_up(fx: &Fixture) {
    // The balance is top-ups minus bills, so debt needs no rule of its own to come first.
    let p = wallet_of(fx, 100).await;
    let line = fresh(1_000);
    assert_eq!(fx.set_aside_of(p, &[line]).await, Ok(SetAside::Now));
    let parts = [(line.line_id, usd(1_000))];
    let options = BillOptions {
        allowance: never_opened("c88-debt-first"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    fx.ledger.bill(options).await.must();
    assert_eq!(now_of(fx, p).await.balance, Balance::Overdrawn(usd(900)));
    fx.ledger.top_up(p, tu(600, TopUpKind::Payment, "pay-1"), idem("pay-1")).await.must();
    assert_eq!(now_of(fx, p).await.balance, Balance::Overdrawn(usd(300)));
    assert_eq!(now_of(fx, p).await.state, WalletState::Closed { short: usd(300) });
    fx.ledger.top_up(p, tu(900, TopUpKind::Payment, "pay-2"), idem("pay-2")).await.must();
    assert_eq!(now_of(fx, p).await.balance, in_credit(600));
    assert_eq!(now_of(fx, p).await.state, WalletState::Open { spare: usd(600) });
}

// ---- C89 ----------------------------------------------------------------------------------------

/// C89: work is billed once, after its spending has stopped, what it cost and never past its line. A bill that ran answers first, so a
/// billed allowance is never asked to wait or to split again; one that names a line nobody set aside, or one twice, writes nothing.
pub(super) async fn c89(fx: &Fixture) {
    a_bill_waits_for_the_work_keys_and_for_the_floor_it_was_split_from(fx).await;
    a_bill_is_the_share_never_past_the_line_and_a_release_lets_the_rest_go(fx).await;
    a_bill_that_ran_answers_first_and_a_bad_line_writes_nothing(fx).await;
    a_unit_that_never_opened_is_billed_zero(fx).await;
    one_bill_charges_two_wallets_and_two_bills_that_share_them_do_not_deadlock(fx).await;
    an_actual_cost_line_bills_past_its_set_aside_amount(fx).await;
}

async fn a_bill_waits_for_the_work_keys_and_for_the_floor_it_was_split_from(fx: &Fixture) {
    let p = wallet_of(fx, 10_000).await;
    let u = fx.unit_for(p, usd(1_000_000), usd(1_000_000)).await;
    let (a, b) = (fresh(400), fresh(400));
    assert_eq!(fx.set_aside_of(p, &[a, b]).await, Ok(SetAside::Now));
    let ran = count();
    let spend = fx.unit_spend(&u);
    spend
        .pay(price(100), ok_with(CallCost::stated(usd(100)), &ran))
        .await
        .must();
    spend
        .pay(price(60), ok_with(CallCost::stated(usd(60)), &ran))
        .await
        .must();
    assert_eq!(floor_of(fx, &u).await, usd(160));
    let parts = [(a.line_id, usd(80)), (b.line_id, usd(80))];
    let options = |floor: i64, keys_dead: bool| BillOptions {
        allowance: u.akey,
        floor: usd(floor),
        parts: &parts,
        release: &[],
        keys_dead,
    };
    // The work key is open, so the work may still be spending: nothing is billed, and the caller asks again.
    let before = now_of(fx, p).await;
    assert_eq!(fx.ledger.bill(options(160, false)).await, Ok(Billing::NotYet));
    assert_eq!(now_of(fx, p).await, before);
    // The caller says the key is dead, but it split a floor the allowance does not have: refused, and nothing is billed. Budget derives
    // nothing from the figure; it only refuses a split of a stale one.
    assert_eq!(fx.ledger.bill(options(100, true)).await, Ok(Billing::FloorMoved));
    assert_eq!(now_of(fx, p).await, before);
    // Sealed, no word from the caller is needed.
    fx.engine.seal(u.root).await.must();
    assert_eq!(
        fx.ledger.bill(options(160, false)).await,
        Ok(Billing::Now(Bill {
            billed: usd(160),
            absorbed: Usd::ZERO,
        }))
    );
    let now = now_of(fx, p).await;
    assert_eq!(now.balance, in_credit(10_000 - 160));
    assert_eq!(now.held, Usd::ZERO);
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    for entry in everything(fx, p).await {
        if let Activity::Line { line_id, state, .. } = entry {
            let want = LineState::Billed {
                at: fx.clock.now(),
                allowance_id: u.aid,
                amount: usd(400),
                billed: usd(80),
                absorbed: Usd::ZERO,
            };
            assert!(line_id == a.line_id || line_id == b.line_id);
            assert_eq!(state, want, "the bill names the allowance it was taken from");
        }
    }

    // A caller that says the keys are dead gets its bill with a key still open: the word is the caller's, as its clock is. The unit's
    // key is open (nothing ever spent through it), so without the word the bill waits.
    let u2 = fx.unit_for(p, usd(1_000_000), usd(1_000_000)).await;
    let c = fresh(500);
    assert_eq!(fx.set_aside_of(p, &[c]).await, Ok(SetAside::Now));
    let parts = [(c.line_id, Usd::ZERO)];
    let waiting = BillOptions {
        allowance: u2.akey,
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: false,
    };
    assert_eq!(fx.ledger.bill(waiting).await, Ok(Billing::NotYet));
    let dead = BillOptions {
        keys_dead: true,
        ..waiting
    };
    assert_eq!(
        fx.ledger.bill(dead).await,
        Ok(Billing::Now(Bill {
            billed: Usd::ZERO,
            absorbed: Usd::ZERO
        }))
    );
}

async fn a_bill_is_the_share_never_past_the_line_and_a_release_lets_the_rest_go(fx: &Fixture) {
    let p = wallet_of(fx, 10_000).await;
    let (c, d, e) = (fresh(300), fresh(300), fresh(300));
    assert_eq!(fx.set_aside_of(p, &[c, d, e]).await, Ok(SetAside::Now));
    assert_eq!(now_of(fx, p).await.held, usd(900));
    let parts = [(c.line_id, usd(500))];
    let release = [d.line_id, e.line_id];
    let options = BillOptions {
        allowance: never_opened("c89-share"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &release,
        keys_dead: false,
    };
    // The share was 500 against a line of 300: 300 is billed and the 200 past the line is absorbed, never dropped.
    assert_eq!(
        fx.ledger.bill(options).await,
        Ok(Billing::Now(Bill {
            billed: usd(300),
            absorbed: usd(200),
        }))
    );
    let now = now_of(fx, p).await;
    assert_eq!((now.balance, now.held), (in_credit(10_000 - 300), Usd::ZERO));
    let at = fx.clock.now();
    let id = never_opened("c89-share").allowance();
    let states: Vec<(LineId, LineState)> = everything(fx, p)
        .await
        .into_iter()
        .filter_map(|e| match e {
            Activity::Line { line_id, state, .. } => Some((line_id, state)),
            Activity::TopUp { .. } | Activity::Transfer { .. } => None,
        })
        .collect();
    let want = |l: &Line| states.iter().find(|(id, _)| *id == l.line_id).map(|(_, s)| *s);
    assert_eq!(
        want(&c),
        Some(LineState::Billed {
            at,
            allowance_id: id,
            amount: usd(300),
            billed: usd(300),
            absorbed: usd(200),
        })
    );
    for l in [&d, &e] {
        assert_eq!(want(l), Some(LineState::Released { at, amount: usd(300) }));
    }
    // A release alone is a bill too, and bills nothing.
    let f = fresh(100);
    assert_eq!(fx.set_aside_of(p, &[f]).await, Ok(SetAside::Now));
    let only = [f.line_id];
    let release_only = BillOptions {
        allowance: never_opened("c89-share"),
        floor: Usd::ZERO,
        parts: &[],
        release: &only,
        keys_dead: false,
    };
    assert_eq!(
        fx.ledger.bill(release_only).await,
        Ok(Billing::Now(Bill { billed: Usd::ZERO, absorbed: Usd::ZERO }))
    );
    assert_eq!(now_of(fx, p).await.held, Usd::ZERO);
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
}

async fn a_bill_that_ran_answers_first_and_a_bad_line_writes_nothing(fx: &Fixture) {
    let p = wallet_of(fx, 10_000).await;
    let u = fx.unit_for(p, usd(1_000_000), usd(1_000_000)).await;
    let line = fresh(300);
    assert_eq!(fx.set_aside_of(p, &[line]).await, Ok(SetAside::Now));
    fx.engine.seal(u.root).await.must();
    let parts = [(line.line_id, usd(100))];
    let options = |floor: i64, keys_dead: bool| BillOptions {
        allowance: u.akey,
        floor: usd(floor),
        parts: &parts,
        release: &[],
        keys_dead,
    };
    assert!(matches!(fx.ledger.bill(options(0, false)).await, Ok(Billing::Now(_))));
    let billed = now_of(fx, p).await;
    // It ran: asked again it is Already, also when a key is open again and the floor is not the one it was split from. Otherwise a
    // billed allowance would answer "wait" or "split again" for ever, and the caller would retry it for ever.
    let (_key, _meter) = fx.another_attempt(&u).await;
    for (floor, keys_dead) in [(0, false), (999, false), (999, true)] {
        assert_eq!(fx.ledger.bill(options(floor, keys_dead)).await, Ok(Billing::Already));
    }
    assert_eq!(now_of(fx, p).await, billed);

    // A line nobody set aside is a bug in the caller, not a line to skip: skipping it would bill the rest and report the work done with
    // money unaccounted for. The real line beside it stays set aside.
    let (f1, f2) = (fresh(100), fresh(100));
    assert_eq!(fx.set_aside_of(p, &[f1, f2]).await, Ok(SetAside::Now));
    let held = now_of(fx, p).await;
    let nobody = LineId::from_uuid(Uuid::new_v4()).must();
    let parts = [(f1.line_id, usd(10)), (nobody, usd(10))];
    let bad = BillOptions {
        allowance: never_opened("c89-bad"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    assert_eq!(fx.ledger.bill(bad).await, Err(WalletError::UnknownLine(nobody)));
    let release = [nobody];
    let bad_release = BillOptions {
        parts: &[(f1.line_id, usd(10))],
        release: &release,
        ..bad
    };
    assert_eq!(fx.ledger.bill(bad_release).await, Err(WalletError::UnknownLine(nobody)));
    // A line named twice, or as a part and as a release, cannot be written once.
    let twice = [(f1.line_id, usd(10)), (f1.line_id, usd(20))];
    let named_twice = BillOptions { parts: &twice, ..bad };
    assert_eq!(fx.ledger.bill(named_twice).await, Err(WalletError::LineNamedTwice(f1.line_id)));
    let also = [f1.line_id];
    let part_and_release = BillOptions {
        parts: &[(f1.line_id, usd(10))],
        release: &also,
        ..bad
    };
    assert_eq!(fx.ledger.bill(part_and_release).await, Err(WalletError::LineNamedTwice(f1.line_id)));
    assert_eq!(now_of(fx, p).await, held, "a refused bill wrote nothing");
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
}

async fn a_unit_that_never_opened_is_billed_zero(fx: &Fixture) {
    let p = wallet_of(fx, 10_000).await;
    let (a, b) = (fresh(250), fresh(250));
    assert_eq!(fx.set_aside_of(p, &[a, b]).await, Ok(SetAside::Now));
    let parts = [(a.line_id, Usd::ZERO)];
    let release = [b.line_id];
    let options = BillOptions {
        allowance: never_opened("c89-never"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &release,
        keys_dead: false,
    };
    assert_eq!(
        fx.ledger.bill(options).await,
        Ok(Billing::Now(Bill { billed: Usd::ZERO, absorbed: Usd::ZERO }))
    );
    let now = now_of(fx, p).await;
    assert_eq!((now.balance, now.held), (in_credit(10_000), Usd::ZERO));
}

async fn one_bill_charges_two_wallets_and_two_bills_that_share_them_do_not_deadlock(fx: &Fixture) {
    let (a, b) = (wallet_of(fx, 10_000).await, wallet_of(fx, 10_000).await);
    let lines = [(a, fresh(400)), (b, fresh(400)), (a, fresh(400)), (b, fresh(400))];
    for (p, l) in &lines {
        assert_eq!(fx.set_aside_of(*p, std::slice::from_ref(l)).await, Ok(SetAside::Now));
    }
    // Two jobs that each owe both wallets, naming them in opposite orders: wallets are locked in payer order, so neither can hold one and
    // wait for the other.
    let one = [(lines[0].1.line_id, usd(100)), (lines[1].1.line_id, usd(150))];
    let two = [(lines[3].1.line_id, usd(20)), (lines[2].1.line_id, usd(30))];
    fn options<'a>(allowance: &'static str, parts: &'a [(LineId, Usd)]) -> BillOptions<'a> {
        BillOptions {
            allowance: never_opened(allowance),
            floor: Usd::ZERO,
            parts,
            release: &[],
            keys_dead: true,
        }
    }
    let (r1, r2) = (
        fx.ledger.bill(options("c89-two-a", &one)),
        fx.ledger.bill(options("c89-two-b", &two)),
    );
    let (r1, r2) = futures_util::future::join(r1, r2).await;
    assert_eq!(r1, Ok(Billing::Now(Bill { billed: usd(250), absorbed: Usd::ZERO })));
    assert_eq!(r2, Ok(Billing::Now(Bill { billed: usd(50), absorbed: Usd::ZERO })));
    // a: 100 + 30 billed; b: 150 + 20 billed
    assert_eq!(now_of(fx, a).await.balance, in_credit(10_000 - 130));
    assert_eq!(now_of(fx, b).await.balance, in_credit(10_000 - 170));
    for p in [a, b] {
        assert_eq!(now_of(fx, p).await.held, Usd::ZERO);
        assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    }
}

async fn an_actual_cost_line_bills_past_its_set_aside_amount(fx: &Fixture) {
    let p = wallet_of(fx, 1_000_000).await;

    let lid = LineId::from_uuid(Uuid::new_v4()).must();
    let uid = UnitId::from_uuid(Uuid::new_v4()).must();
    let line = Line::actual_cost(lid, uid, usd(100_000)).must();
    assert_eq!(fx.set_aside_of(p, &[line]).await, Ok(SetAside::Now));

    let akey = AllowanceKey::named("c89-actual");
    let allowance = fx.cap_ledger.allocation(p, &akey, usd(100_000)).await.must();
    let wkey = WorkKey::from(Uuid::new_v4());
    let work = allowance.work(&wkey, suite_authority(fx)).await.must();
    let spend = work.spend();

    fx.flush().await;
    assert_eq!(spend.should_wind_down().await, Ok(false));

    let calls = count();
    spend.pay(price(100_000), ok_with(CallCost::stated(usd(100_000)), &calls)).await.must();
    fx.flush().await;
    assert_eq!(spend.should_wind_down().await, Ok(true));

    let fkey = new_key();
    let once = spend.pay_once(fkey, price(20_000), eff_with(CallCost::stated(usd(20_000)), &calls)).await.must();
    assert!(matches!(once, crate::cost::Once::Sent(_)));
    let replay = spend.pay_once(fkey, price(20_000), eff_with(CallCost::stated(usd(20_000)), &calls)).await.must();
    assert!(matches!(replay, crate::cost::Once::Skipped(_)));
    assert_eq!(seen(&calls), 2, "replay skips provider");

    fx.flush().await;
    assert_eq!(spend.should_wind_down().await, Ok(true));

    let sum = work.close().await.must();
    let floor = match sum {
        Sum::Final { total, .. } => total,
        Sum::Open { floor, .. } => floor.at_least(),
    };
    let parts = [(lid, usd(120_000))];
    let bill_once = BillOptions { allowance: akey, floor, parts: &parts, release: &[], keys_dead: true };
    assert_eq!(
        fx.ledger.bill(bill_once).await,
        Ok(Billing::Now(Bill { billed: usd(120_000), absorbed: Usd::ZERO }))
    );

    let states = fx.ledger.lines(p, &[lid]).await.must();
    let [(.., state)] = states.as_slice() else { panic!("expected one billed line") };
    assert_eq!(
        *state,
        LineState::Billed {
            at: fx.clock.now(),
            allowance_id: akey.allowance(),
            amount: usd(100_000),
            billed: usd(120_000),
            absorbed: Usd::ZERO,
        }
    );

    let repeat = BillOptions { allowance: akey, floor, parts: &parts, release: &[], keys_dead: true };
    assert_eq!(fx.ledger.bill(repeat).await, Ok(Billing::Already));

    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
}

// ---- C90 ----------------------------------------------------------------------------------------

/// C90: the activity lists every top-up and every line, newest first in the order the wallet numbered them, and pages without a row
/// twice or missing, also when a bill lands between two pages.
pub(super) async fn c90(fx: &Fixture) {
    the_activity_lists_what_was_put_in_and_every_line(fx).await;
    a_bill_between_two_pages_shows_no_line_twice_and_none_missing(fx).await;
    the_activity_at_rest_adds_up_to_the_wallet(fx).await;
}

async fn the_activity_lists_what_was_put_in_and_every_line(fx: &Fixture) {
    let p = wallet_of(fx, 0).await;
    let t0 = fx.clock.now();
    let paid = tu(20_000_000, TopUpKind::Payment, "ben-oct-2026");
    fx.ledger.top_up(p, paid, idem("ben-oct-2026")).await.must();
    fx.clock.advance(Duration::from_secs(120));
    let t1 = fx.clock.now();
    let r1 = fresh(1_500_000);
    fx.set_aside_of(p, &[r1]).await.must();
    fx.clock.advance(Duration::from_secs(1_080));
    let t2 = fx.clock.now();
    let r4 = fresh(1_500_000);
    fx.set_aside_of(p, &[r4]).await.must();
    fx.clock.advance(Duration::from_secs(600));
    let t3 = fx.clock.now();
    // A search: a front line and three slots in one set-aside, one unit.
    let unit = UnitId::from_uuid(Uuid::new_v4()).must();
    let (front, s1, s2, s3) = (
        in_unit(unit, 2_000_000),
        in_unit(unit, 1_500_000),
        in_unit(unit, 1_500_000),
        in_unit(unit, 1_500_000),
    );
    fx.set_aside_of(p, &[front, s1, s2, s3]).await.must();
    fx.clock.advance(Duration::from_secs(660));
    let t4 = fx.clock.now();

    // The first request is billed 320000; the front is billed 310000 and two slots are let go.
    let parts = [(r1.line_id, usd(320_000))];
    let first = BillOptions {
        allowance: never_opened("c90-r1"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &[],
        keys_dead: true,
    };
    fx.ledger.bill(first).await.must();
    let parts = [(front.line_id, usd(310_000))];
    let release = [s2.line_id, s3.line_id];
    let search = BillOptions {
        allowance: never_opened("c90-front"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &release,
        keys_dead: true,
    };
    fx.ledger.bill(search).await.must();

    let line = |at, l: &Line, unit, state| Activity::Line {
        at,
        line_id: l.line_id,
        unit_id: unit,
        state,
    };
    let unit_of = |l: &Line| l.unit_id;
    let want = vec![
        // the batch's first line takes the highest number, so a search reads front, slot 1, slot 2, slot 3 top to bottom
        line(t3, &front, unit, LineState::Billed {
            at: t4,
            allowance_id: never_opened("c90-front").allowance(),
            amount: usd(2_000_000),
            billed: usd(310_000),
            absorbed: Usd::ZERO,
        }),
        line(t3, &s1, unit, LineState::SetAside { amount: usd(1_500_000) }),
        line(t3, &s2, unit, LineState::Released { at: t4, amount: usd(1_500_000) }),
        line(t3, &s3, unit, LineState::Released { at: t4, amount: usd(1_500_000) }),
        line(t2, &r4, unit_of(&r4), LineState::SetAside { amount: usd(1_500_000) }),
        line(t1, &r1, unit_of(&r1), LineState::Billed {
            at: t4,
            allowance_id: never_opened("c90-r1").allowance(),
            amount: usd(1_500_000),
            billed: usd(320_000),
            absorbed: Usd::ZERO,
        }),
        Activity::TopUp {
            at: t0,
            amount: usd(20_000_000),
            kind: TopUpKind::Payment,
            reference: Reference::new("ben-oct-2026").must(),
        },
    ];
    assert_eq!(everything(fx, p).await, want);
    // Paged one row at a time, or any other size, it is the same list, and `next` is absent exactly on the last page.
    for limit in [1, 2, 3, 7, 8] {
        let got = pages(fx, p, limit).await;
        let flat: Vec<Activity> = got.iter().flatten().cloned().collect();
        assert_eq!(flat, want, "limit {limit}");
        let expected_pages = want.len().div_ceil(limit as usize);
        assert_eq!(got.len(), expected_pages, "limit {limit}: the last page says so, and no page past it exists");
        assert!(got.iter().all(|page| page.len() <= limit as usize && !page.is_empty()));
    }
}

async fn a_bill_between_two_pages_shows_no_line_twice_and_none_missing(fx: &Fixture) {
    let p = wallet_of(fx, 10_000_000).await;
    let (x1, x2, x3) = (fresh(100), fresh(100), fresh(100));
    for x in [x1, x2, x3] {
        fx.set_aside_of(p, &[x]).await.must();
    }
    let options = |after| ActivityOptions {
        limit: nz(1),
        after,
    };
    let state_of = |e: &Activity| match e {
        Activity::Line { line_id, state, .. } => Some((*line_id, *state)),
        Activity::TopUp { .. } | Activity::Transfer { .. } => None,
    };
    let page1 = fx.ledger.activity(p, options(None)).await.must();
    let (id1, shown1) = page1.items.first().and_then(state_of).must();
    assert_eq!(id1, x3.line_id);
    assert!(matches!(shown1, LineState::SetAside { .. }));
    // The line page one showed is billed, and so is one that is older than the cursor, before the next page is asked for.
    bill_one(fx, &x3, 10, "c90-between").await;
    bill_one(fx, &x1, 10, "c90-between").await;
    let mut seen = vec![(id1, shown1)];
    let mut after = page1.next;
    let mut tail_topup = 0;
    while let Some(c) = after {
        let page = fx.ledger.activity(p, options(Some(c))).await.must();
        for e in &page.items {
            match state_of(e) {
                Some(s) => seen.push(s),
                None => tail_topup += 1,
            }
        }
        after = page.next;
    }
    let ids: Vec<LineId> = seen.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![x3.line_id, x2.line_id, x1.line_id], "every line exactly once, none shown again after it was billed");
    assert_eq!(tail_topup, 1, "the top-up is on the last page");
    let last = seen.last().map(|(_, s)| *s);
    assert!(
        matches!(last, Some(LineState::Billed { .. })),
        "a line older than the cursor shows what it is now: {last:?}"
    );
}

async fn the_activity_at_rest_adds_up_to_the_wallet(fx: &Fixture) {
    let p = wallet_of(fx, 5_000_000).await;
    fx.ledger.top_up(p, tu(700_000, TopUpKind::Correction, "fix-1"), idem("fix-1")).await.must();
    let lines = [fresh(1_000_000), fresh(1_000_000), fresh(1_000_000)];
    for l in &lines {
        fx.set_aside_of(p, std::slice::from_ref(l)).await.must();
    }
    let parts = [(lines[0].line_id, usd(400_000)), (lines[1].line_id, usd(1_100_000))];
    let release = [lines[2].line_id];
    let options = BillOptions {
        allowance: never_opened("c90-rest"),
        floor: Usd::ZERO,
        parts: &parts,
        release: &release,
        keys_dead: true,
    };
    fx.ledger.bill(options).await.must();
    let extra = fresh(250_000);
    fx.set_aside_of(p, &[extra]).await.must();
    let (mut paid, mut billed, mut held) = (0_i64, 0_i64, 0_i64);
    for e in pages(fx, p, 1).await.into_iter().flatten() {
        match e {
            Activity::TopUp { amount, .. } => paid += i64::try_from(amount.micro_usd()).must(),
            Activity::Line { state: LineState::Billed { billed: b, .. }, .. } => {
                billed += i64::try_from(b.micro_usd()).must();
            }
            Activity::Line { state: LineState::SetAside { amount: h }, .. } => {
                held += i64::try_from(h.micro_usd()).must();
            }
            Activity::Line { state: LineState::Released { .. }, .. } => {}
            Activity::Transfer { .. } => {}
        }
    }
    let now = now_of(fx, p).await;
    assert_eq!(now.balance, in_credit(paid - billed), "top-ups minus bills");
    assert_eq!(now.held, usd(held), "the lines still set aside");
    assert!(fx.ledger.audit_wallet(p).await.must().is_empty());
    assert_eq!(billed, 400_000 + 1_000_000, "a share past its line is billed the line");
}

// ---- C91 ----------------------------------------------------------------------------------------

/// C91: the day totals are exactly the days asked for, today first, each cut at UTC midnight; a bill lands on the day its bill ran;
/// work still running is in no day.
pub(super) async fn c91(fx: &Fixture) {
    let p = wallet_of(fx, 0).await;
    // The suite's clock starts at noon on 2026-01-01.
    let jan1 = Day::from_ymd(2026, 1, 1).must();
    let jan2 = Day::from_ymd(2026, 1, 2).must();
    let dec31 = Day::from_ymd(2025, 12, 31).must();
    fx.ledger.top_up(p, tu(5_000, TopUpKind::Payment, "jan-1"), idem("jan-1")).await.must();
    let day_one = [fresh(1_000), fresh(1_000)];
    for l in &day_one {
        fx.set_aside_of(p, std::slice::from_ref(l)).await.must();
    }
    bill_one(fx, &day_one[0], 700, "c91-a").await;
    // 23:30 UTC on the first: still the first.
    fx.clock.advance(Duration::from_secs(11 * 3_600 + 1_800));
    bill_one(fx, &day_one[1], 400, "c91-b").await;
    // 00:30 UTC on the second: a bill past its line, and a top-up, land on the second.
    fx.clock.advance(Duration::from_secs(3_600));
    let late = fresh(500);
    fx.set_aside_of(p, &[late]).await.must();
    bill_one(fx, &late, 900, "c91-c").await;
    fx.ledger.top_up(p, tu(300, TopUpKind::Credit, "jan-2"), idem("jan-2")).await.must();
    let held = fresh(250);
    fx.set_aside_of(p, &[held]).await.must();

    let days = |n: u8| async move {
        fx.ledger
            .daily_totals(p, NonZeroU8::new(n).must())
            .await
            .must()
    };
    let total = |day, topped_up, billed, absorbed| DailyTotal {
        day,
        topped_up: usd(topped_up),
        billed: usd(billed),
        absorbed: usd(absorbed),
    };
    assert_eq!(
        days(3).await,
        vec![
            total(jan2, 300, 500, 400),
            total(jan1, 5_000, 1_100, 0),
            total(dec31, 0, 0, 0),
        ],
        "today first; a day with nothing is zeros; the line still set aside is in no day"
    );
    assert_eq!(days(1).await, vec![total(jan2, 300, 500, 400)]);
    assert_eq!(days(255).await.len(), 255);
    // The day is the ledger's clock, never the machine's: a day later the same rows are a day older.
    fx.clock.advance(Duration::from_secs(86_400));
    let jan3 = Day::from_ymd(2026, 1, 3).must();
    assert_eq!(
        days(2).await,
        vec![total(jan3, 0, 0, 0), total(jan2, 300, 500, 400)]
    );
}
