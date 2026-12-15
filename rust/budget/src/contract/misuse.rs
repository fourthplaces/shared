//! C69-C73: the wrong-but-compiling uses the `compile_fail` suite (`tests/ui`) cannot close alone,
//! because the wrong state is only known at run time. Each is a typed refusal or a typed shape,
//! driven through the real engine on both ledgers (docs/lint/misuse.md, "The fix shape", 1 and 3).

use uuid::Uuid;

use crate::config::CancelCheck;
use crate::cost::{CallCost, FailCost, NotActedOn, Once, Prior, Undecided};
use crate::errors::{Limit, PayError, ReadError};
use crate::ids::{AllowanceKey, DayCap, Day, IdemKey, Noun, Payer, ReservationId, WorkKey};
use crate::usd::Usd;
use crate::{Floor, Sum};
use crate::reads::{Applied, Reads, Scope};

use super::fixture::Fixture;
use super::kit::*;

/// The app's own noun, as an app writes it: the one place "this id is stable" is said.
struct Noun7(Uuid);

impl Noun for Noun7 {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

/// C69: free is a vendor's documented proof, never a number. The only zero an error can claim is
/// `FailCost::not_acted_on(NotActedOn)`: there is no constructor from a status code, a timeout or a
/// message, so a 4xx that nobody proved harmless (and a 408, 499, 5xx) is `unknown()`.
pub(super) async fn c69(fx: &Fixture) {
    // the proof stays on the value: two vendors' proofs are two values, and neither is unknown()
    let other = NotActedOn::documented("another stub vendor", "contract/misuse.rs");
    assert_eq!(free_err(), FailCost::not_acted_on(REFUSED_UNACTED));
    assert_ne!(free_err(), FailCost::not_acted_on(other));
    assert_ne!(free_err(), FailCost::unknown());
    assert_ne!(FailCost::not_acted_on(other), FailCost::unknown());
    assert_eq!((REFUSED_UNACTED.vendor(), other.documented_in()), ("contract-suite stub vendor", "contract/misuse.rs"));

    // a stated zero is unknown(), as before; and a bill is taken at its word however large: the
    // counters are exact, so two maximal bills add up (the two-maximal-bills break tests pin what a read then says)
    assert_eq!(FailCost::stated(Usd::ZERO), FailCost::unknown());
    assert_eq!(CallCost::stated(Usd::ZERO), CallCost::unknown());
    assert_ne!(CallCost::stated(Usd::dollars(1_000_000_001)), CallCost::unknown());
    assert_ne!(FailCost::stated(Usd::dollars(1_000_000_001)), FailCost::unknown());

    // end to end on a keyed effect: only the proven refusal is Voided (the retry may send again);
    // every error an adapter could not prove harmless, whatever its status, is a decision for the
    // organ and never a re-send
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, crate::config::CancelCheck::never());
    let n = count();
    for (name, cost, voided) in [
        ("proven refusal", free_err(), true),
        ("422 with no proof", FailCost::unknown(), false),
        ("408", FailCost::unknown(), false),
        ("499", FailCost::unknown(), false),
        ("504", FailCost::unknown(), false),
        ("500", FailCost::unknown(), false),
    ] {
        let key = new_key();
        let first = spend.pay_once(key, price(10), err_with(cost, &n)).await;
        assert!(matches!(first, Err(PayError::Call { .. })), "{name}");
        match fx.hub.flush(fx.settle_wait()).await {
            Ok(()) | Err(_) => {}
        }
        let again = spend
            .pay_once(key, price(10), eff_with(CallCost::stated(usd(1)), &n))
            .await
            .must();
        let Once::Skipped(s) = again else {
            panic!("{name}: the key is held")
        };
        match (voided, s.prior) {
            (true, Prior::Voided { retry_under }) => assert_eq!(retry_under, key.successor()),
            (false, Prior::Undecided(Undecided::Failed(_))) => {}
            (v, other) => panic!("{name}: voided={v}, the retry was told {other:?}"),
        }
    }
}

/// C70: money is named by a noun the app stores, never by a fresh uuid per attempt. Two attempts
/// at one unit of money (the same noun) share ONE allowance, so together they cannot spend more
/// than it; a grant retried under the same noun adds once.
pub(super) async fn c70(fx: &Fixture) {
    let workspace = Noun7(Uuid::new_v4());
    let search = Noun7(Uuid::new_v4());
    let payer = Payer::of(&workspace);
    fx.declare_capped(payer, DayCap::Unmetered).await;
    assert_eq!(payer, Payer::of(&workspace), "the same noun, the same payer after a restart");

    let first = AllowanceKey::of(&search);
    let rerun = AllowanceKey::of(&search);
    assert_eq!(first, rerun);
    assert_eq!(first.allowance(), rerun.allowance());
    assert_ne!(first, AllowanceKey::of(&Noun7(Uuid::new_v4())));

    let a1 = fx.allowance(payer, &first, usd(100)).await.must();
    let a2 = fx.allowance(payer, &rerun, usd(100)).await.must();
    let n = count();
    // attempt 1 spends 60 and ends; attempt 2 (a new WorkKey, as a crash loop makes) has 40 left
    let one = a1
        .with_work(&WorkKey::from(Uuid::new_v4()), async |s| {
            s.pay(price(60), ok_with(CallCost::stated(usd(60)), &n)).await.must();
        })
        .await
        .must();
    assert_eq!(one.cap_spent.clone(), crate::Spent::Sealed(Sum::Final { total: usd(60), listed: Usd::ZERO }));
    let two = a2
        .with_work(&WorkKey::from(Uuid::new_v4()), async |s| {
            s.pay(price(60), ok_with(CallCost::stated(usd(60)), &n)).await
        })
        .await
        .must();
    match two.value {
        Err(PayError::OutOfMoney(e)) => assert_eq!(e.limit, Limit::Allowance),
        other => panic!("the second attempt drew from the same allowance, got {other:?}"),
    }
    assert_eq!(seen(&n), 1, "the refused call was never dispatched");

    // the grant: the same payment retried is a replay, another payment is more money
    let payment = Noun7(Uuid::new_v4());
    let cap = |n: i64| crate::ids::Cap::new(usd(n)).must();
    let g1 = fx.ledger.grant(&first, cap(50), IdemKey::of(&payment)).await.must();
    let g2 = fx.ledger.grant(&first, cap(50), IdemKey::of(&payment)).await.must();
    assert_eq!((g1.cap_now, g2.cap_now), (usd(150), usd(150)), "a retry adds nothing");
    let g3 = fx
        .ledger
        .grant(&first, cap(50), IdemKey::of(&Noun7(Uuid::new_v4())))
        .await
        .must();
    assert_eq!(g3.cap_now, usd(200), "another payment is more money");
    assert_ne!(IdemKey::of(&payment), IdemKey::of(&workspace));
}

/// C71: a `Skipped` is never a success. For every row a key can sit on, `sent()` is the `Err`
/// arm, and only `Voided` hands out the key that may send again.
pub(super) async fn c71(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, crate::config::CancelCheck::never());
    let n = count();

    let done: ReservationId = new_key();
    spend
        .pay_once(done, price(10), eff_with(CallCost::stated(usd(10)), &n))
        .await
        .must()
        .sent()
        .must();
    let refused = new_key();
    spend
        .pay_once(refused, price(10), err_with(free_err(), &n))
        .await
        .must_err();
    let timed_out = new_key();
    spend
        .pay_once(timed_out, price(10), err_with(FailCost::unknown(), &n))
        .await
        .must_err();
    match fx.hub.flush(fx.settle_wait()).await {
        Ok(()) | Err(_) => {}
    }
    let sent_before = seen(&n);
    for (key, want) in [(done, "billed"), (refused, "voided"), (timed_out, "undecided")] {
        let skipped = spend
            .pay_once(key, price(10), eff_with(CallCost::stated(usd(10)), &n))
            .await
            .must()
            .sent()
            .must_err();
        let got = match skipped.prior {
            Prior::Billed(_) => "billed",
            Prior::Voided { .. } => "voided",
            Prior::Undecided(_) => "undecided",
        };
        assert_eq!(got, want);
    }
    assert_eq!(seen(&n), sent_before, "no skipped call ran its closure");
    // only the voided one has a key that sends again
    let again = spend
        .pay_once(refused.successor(), price(10), eff_with(CallCost::stated(usd(10)), &n))
        .await
        .must()
        .sent()
        .must();
    assert_eq!(again.paid_ref.id(), refused.successor());
}

/// C72: the day is the ledger's. `Today.day` is the day of the INJECTED clock, and a read of a
/// day nothing was reserved on is an honest zero, so the only way to a wrong-clock day is a calendar
/// date the app wrote on purpose. Also verified through the clock-free standalone `pg::Reader`.
pub(super) async fn c72(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let t = fx.ledger.today(p.into()).await.must();
    assert_eq!(t.day, Day::of(fx.clock.now()));
    let yesterday = t.day.pred().must();
    assert!(yesterday < t.day);
    assert_eq!(Day::from_ymd(2026, 1, 2).must().pred(), Day::from_ymd(2026, 1, 1));
    let read = fx
        .ledger
        .spend(Scope::PayerDay { payer: p.into(), day: yesterday })
        .await
        .must();
    assert_eq!(read.sum().exact(), Some(Usd::ZERO));
    assert_eq!(read.parts().reservations, 0);

    if let Some(pg) = &fx.pg {
        // Book a purchase under the fixture's injected clock (a fixed replay date, not Postgres `now()`),
        // then verify the clock-free standalone `budget::pg::Reader` reads that exact day's spend.
        let n = count();
        let spend = pg.ledger.ambient(p, CancelCheck::never());
        let paid = spend.pay(price(10), ok_with(CallCost::stated(usd(10)), &n)).await.must();
        assert!(!paid.paid_ref.uuid().is_nil());
        fx.flush().await;
        let reader = crate::pg::Reader::new(pg.pool.clone());
        let ro_spend = reader
            .spend(Scope::PayerDay { payer: p.into(), day: Day::of(fx.clock.now()) })
            .await
            .must();
        assert_eq!(ro_spend.parts().reservations, 1);
        assert_eq!(ro_spend.sum().exact(), Some(usd(10)));
    }
}

/// C73: a read that is not a total is not a number. An open sum has a floor and a ceiling and no
/// total; admission's counted number is a ceiling; only `Final` has an exact figure.
pub(super) async fn c73(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let route = crate::engine::Route::Ambient(p);
    let held = admit(fx, &route, 500).await;
    let day = Day::of(fx.clock.now());
    let of = Scope::PayerDay { payer: p.into(), day };
    let open = fx.ledger.spend(of).await.must().sum();
    assert_eq!(open.exact(), None, "an open sum has no total");
    let (floor, ceiling): (Floor, _) = open.bounds();
    assert_eq!((floor.at_least(), ceiling.at_most()), (Usd::ZERO, usd(500)));
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(500));

    settle(fx, &held, stated(300)).await.must();
    let closed = fx.ledger.spend(of).await.must().sum();
    assert_eq!(closed.exact(), Some(usd(300)));
    let (floor, ceiling) = closed.bounds();
    assert_eq!((floor.at_least(), ceiling.at_most()), (usd(300), usd(300)));
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(300));
}

/// C74: Rule I holds under concurrency (review finding 1). Two racers on ONE key at an allowance
/// that holds exactly one hold: one is admitted and the other is told `replayed`, never refused
/// for the money the first one's row holds. Repeated, because the bad interleaving is a wait.
pub(super) async fn c74(fx: &Fixture) {
    use crate::engine::Reserve;
    for round in 0..25 {
        let u = fx.unit(usd(500), usd(500)).await;
        let id = new_key();
        let route = u.route();
        let ((_, a), (_, b)) = futures_util::future::join(
            reserve_raw(fx, &route, id, hold(500)),
            reserve_raw(fx, &route, id, hold(500)),
        )
        .await;
        let (a, b) = (a.must(), b.must());
        let admitted = [&a, &b].iter().filter(|r| matches!(r, Reserve::Admitted(_))).count();
        let replayed = [&a, &b].iter().filter(|r| matches!(r, Reserve::Replayed(_))).count();
        assert_eq!(
            (admitted, replayed),
            (1, 1),
            "round {round}: {a:?} / {b:?}: a same-key racer at a full cap is a replay"
        );
    }
}

/// C75: two first creations of one payer with different caps: exactly one is `Now`, the other is
/// `CapConflict` (review finding 2: the loser used to read "created" and the conflict was lost).
pub(super) async fn c75(fx: &Fixture) {
    use crate::errors::SetupError;
    for _ in 0..25 {
        let p = crate::fakes::test_payer();
        let (a, b) = futures_util::future::join(
            fx.ledger.create_payer(p, DayCap::Limited(usd(5_000))),
            fx.ledger.create_payer(p, DayCap::Limited(usd(9_000))),
        )
        .await;
        let now = [&a, &b].iter().filter(|r| matches!(r, Ok(Applied::Now))).count();
        let conflict = [&a, &b]
            .iter()
            .filter(|r| matches!(r, Err(SetupError::CapConflict(_))))
            .count();
        assert_eq!((now, conflict), (1, 1), "{a:?} / {b:?}");
    }
}

/// C76 (Pg only): an allowance with no grant row is a corrupt row, never "no cap" (review finding
/// 3). Written by hand, as an outside writer would.
pub(super) async fn c76(fx: &Fixture) {
    use crate::engine::{Engine, ReserveError};
    use crate::errors::LedgerFault;
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    // The allowance is named by a key so the room read can ask for it; the row is still hand-written.
    let key = AllowanceKey::named("c76-no-grant");
    let (allowance, meter) = (key.allowance().uuid(), Uuid::new_v4());
    let pool = &fx.pg().pool;
    let q = |sql: &'static str| {
        let (a, m, p) = (allowance, meter, payer.uuid());
        async move {
            sqlx::query(sql).bind(a).bind(m).bind(p).execute(pool).await.must();
        }
    };
    q("INSERT INTO budget.allowance (allowance, payer, opened_at) VALUES ($1, $3, now())").await;
    q("INSERT INTO budget.meter (meter, allowance, state, opened_at, depth, work_key) VALUES ($2, $1, 'open', now(), 0, $2)").await;
    let route = crate::engine::Route::Cap(crate::ids::MeterId::from_column(meter).must());
    let got = fx
        .engine
        .reserve(
            new_key(),
            hold(90),
            &route,
            &crate::engine::Attempt::new(),
            crate::engine::Weighed::AtTheLimit,
            None,
        )
        .await;
    match got {
        Err(ReserveError::Ledger(f @ LedgerFault::Bug { .. })) => assert!(f.is_bug()),
        other => panic!("a missing cap must be a fault, got {other:?}"),
    }
    // The read of its room is the same fault: it never answers with a zero cap or no cap.
    match fx.ledger.room(&key).await {
        Err(ReadError::Ledger(f @ LedgerFault::Bug { .. })) => assert!(f.is_bug()),
        other => panic!("a missing cap must be a fault on the room read too, got {other:?}"),
    }
}

/// C78 (Pg only): a counter that would pass its column is SQLSTATE 22003, which is
/// `AmountOutOfRange` (the money is not the ledger's to refuse, and the row is not corrupt), and the
/// statement is atomic: the hold stays open, no counter half-moved, and the same settle lands
/// once the counter has room again.
pub(super) async fn c78(fx: &Fixture) {
    use crate::engine::SettleError;
    use crate::errors::LedgerFault;
    use crate::reads::Charge;
    let p = fx.ambient_payer(DayCap::Limited(usd(10_000))).await;
    let route = crate::engine::Route::Ambient(p);
    let held = admit(fx, &route, 500).await;
    let pool = &fx.pg().pool;
    // an outside writer fills the day counter to the brim of numeric(38,0)
    sqlx::query("UPDATE budget.payer_day SET spent_micro_usd = (10::numeric ^ 38) - 1 WHERE payer = $1")
        .bind(p.uuid())
        .execute(pool)
        .await
        .must();
    let e = settle(fx, &held, stated(900)).await.must_err();
    assert!(
        matches!(&e, SettleError::Ledger(LedgerFault::OutOfRange { table: "reservation" })),
        "{e:?}"
    );
    assert!(matches!(charge(fx, held.id).await, Charge::Held(_)), "a refused settle leaves the hold open");
    let (counter,): (String,) = sqlx::query_as("SELECT spent_micro_usd::text FROM budget.payer_day WHERE payer = $1")
        .bind(p.uuid())
        .fetch_one(pool)
        .await
        .must();
    assert_eq!(counter, "9".repeat(38), "no counter moved by the refused statement");
    sqlx::query("UPDATE budget.payer_day SET spent_micro_usd = 500 WHERE payer = $1")
        .bind(p.uuid())
        .execute(pool)
        .await
        .must();
    assert!(matches!(
        settle(fx, &held, stated(900)).await.must(),
        crate::engine::Settlement::Closed { .. }
    ));
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(900));
}

/// C79 (Pg only): an Unknown close states no charge. The hold is what it is COUNTED at (the view),
/// never what it COST: `charged_micro_usd` is NULL on the row, and the schema refuses a writer that
/// puts the hold there.
pub(super) async fn c79(fx: &Fixture) {
    use crate::errors::LedgerFault;
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let route = crate::engine::Route::Ambient(p);
    let r = admit(fx, &route, 500).await;
    settle(fx, &r, unknown(Some(crate::engine::Returned::Ok))).await.must();
    let pool = &fx.pg().pool;
    let (charged,): (Option<i64>,) = sqlx::query_as("SELECT charged_micro_usd FROM budget.reservation WHERE id = $1")
        .bind(r.id.uuid())
        .fetch_one(pool)
        .await
        .must();
    assert_eq!(charged, None);
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(500), "counted at its hold");
    let e = sqlx::query("UPDATE budget.reservation SET charged_micro_usd = held_micro_usd WHERE id = $1")
        .bind(r.id.uuid())
        .execute(pool)
        .await
        .must_err();
    let fault = crate::pg::fault_for_suite(e);
    assert!(
        matches!(&fault, LedgerFault::Bug { sqlstate: crate::errors::Sqlstate::Code(c), .. } if c.starts_with(b"23")),
        "{fault:?}"
    );
}
