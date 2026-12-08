//! C42: the contract's own call sites (section 9, J1 to J8) as running code. An example that stops
//! compiling or stops passing is a contract that lies, so each one is written here as it reads
//! there.

use std::sync::atomic::Ordering;
use std::time::Duration;

use uuid::Uuid;

use crate::cap::Spent;
use crate::config::CancelCheck;
use crate::cost::{
    Billed, CallCost, MeteredFailure, MeteredReply, Effect, ErrCost, FailCost, Metered, MeteredErr, Once,
    Prior, Repeatable, Undecided,
};
use crate::errors::{
    AllowanceError, CapError, LedgerFault, Limit, Misuse, NestError, PayError, Stopped};
use crate::fakes::{test_key, usd_of, FakeLedger, Op, Refusal, Script, Seeded};
use crate::ids::{AllowanceKey, DayCap, ReservationId, SealReason, WorkKey};
use crate::reads::{Admin, Applied, Charge, Counted, Reads, Scope};
use crate::spend::Spend;
use crate::usd::{HoldError, Price, Usd};

use super::fixture::{Fixture, Kind};
use super::kit::*;

/// The `Prior` a retry under the key must read for a seeded row.
type Want = fn(ReservationId) -> Prior;

const PRICE: Price = Price::lit("0.005");
const SMS_PRICE: Price = Price::lit("0.0079");

#[derive(Debug)]
struct Sent {
    billed: Option<Usd>,
}
impl Metered for Sent {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        match self.billed {
            Some(c) => CallCost::stated(c),
            None => CallCost::at_price(SMS_PRICE),
        }
    }
}

#[derive(Debug, PartialEq)]
enum SmsError {
    Timeout,
    Rejected,
}
impl MeteredErr for SmsError {
    fn cost(&self) -> FailCost {
        match self {
            Self::Rejected => free_err(),
            Self::Timeout => FailCost::unknown(),
        }
    }
}

#[derive(Debug)]
struct ChatReply {
    usage_cost: Option<Usd>,
}
impl Metered for ChatReply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        match self.usage_cost {
            Some(c) => CallCost::stated(c),
            None => CallCost::unknown(),
        }
    }
}

#[derive(Debug)]
enum WireError {
    Billed { cost: Usd },
    Unbilled,
    Other { retryable: bool },
}
impl MeteredErr for WireError {
    fn cost(&self) -> FailCost {
        match self {
            Self::Billed { cost, .. } => FailCost::stated(*cost),
            Self::Unbilled => free_err(),
            Self::Other { .. } => FailCost::unknown(),
        }
    }
}

/// A foreign geocoder's reply and error: neither implements the cost traits, so the organ wraps
/// them once (J2, J3).
#[derive(Debug, PartialEq)]
struct Place(&'static str);
#[derive(Debug, PartialEq)]
struct GeoError(&'static str);

async fn geocode(
    spend: &Spend,
    found: Result<Place, GeoError>,
) -> Result<Billed<MeteredReply<Place>>, PayError<MeteredFailure<GeoError>>> {
    spend
        .pay(PRICE, move || async move {
            found
                .map(|r| MeteredReply::new(r, CallCost::at_price(PRICE)))
                .map_err(|e| MeteredFailure::new(e, FailCost::unknown()))
        })
        .await
}

/// A price quoted at runtime: `?` turns a zero into `Stopped(Misuse(BadHold))`, never a panic.
async fn quoted(spend: &Spend, quote: Usd) -> Result<Billed<ChatReply>, PayError<WireError>> {
    spend
        .pay(Price::new(quote)?, move || async move {
            Ok(ChatReply {
                usage_cost: Some(quote),
            })
        })
        .await
}

pub(super) async fn c42(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    j1(fx, &spend).await;
    j2_j3(fx, &spend).await;
    j4(fx, &spend).await;
    j5(&spend).await;
    paid_ref_only_for_call(fx, &spend).await;
    match fx.kind() {
        Kind::Fake => {
            j8_consumer_tests().await;
            j8_refusals_and_seeds().await;
            j8_lifecycle().await;
        }
        Kind::Pg => j6_boot(fx).await,
    }
    j6_attempts(fx).await;
}

/// J1: the paid call is ONE pay line over a const Price, no `?`.
async fn j1(fx: &Fixture, spend: &Spend) {
    let b = spend
        .pay(PRICE, move || async move {
            Ok::<_, WireError>(ChatReply {
                usage_cost: Some(usd(3_000)),
            })
        })
        .await
        .must();
    assert_eq!(
        charge(fx, b.paid_ref.id()).await,
        Charge::Stated(usd(3_000))
    );
    // the billed and unbilled error mappings
    let e = spend
        .pay(PRICE, || async {
            Err::<ChatReply, _>(WireError::Billed { cost: usd(8) })
        })
        .await
        .must_err();
    assert_eq!(
        charge(fx, e.paid_ref().must().id()).await,
        Charge::Stated(usd(8))
    );
    let e = spend
        .pay(PRICE, || async { Err::<ChatReply, _>(WireError::Unbilled) })
        .await
        .must_err();
    assert_eq!(
        charge(fx, e.paid_ref().must().id()).await,
        Charge::Stated(Usd::ZERO)
    );
    // `Price::new(quote)?`: a runtime price pays like a const one; zero is a value, not a panic
    let b = quoted(spend, usd(40)).await.must();
    assert_eq!(charge(fx, b.paid_ref.id()).await, Charge::Stated(usd(40)));
    let e = quoted(spend, Usd::ZERO).await.must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Misuse(Misuse::BadHold(HoldError::Zero)))
        ),
        "{e:?}"
    );
}

/// J2, J3: a foreign reply and error shown whole, with the four-arm match of the contract.
async fn j2_j3(fx: &Fixture, spend: &Spend) {
    /// The contract's match, one arm each; the strings stand for the organ's own `finish`,
    /// `end_unit` and `failed`.
    fn arm(r: Result<Billed<MeteredReply<Place>>, PayError<MeteredFailure<GeoError>>>) -> String {
        match r {
            Ok(b) => format!("ok {:?}", b.value.into_inner()),
            Err(PayError::OutOfMoney(e)) => format!("out_of_money {}", e.limit.name()),
            Err(PayError::Stopped(s)) => format!("stopped bug={}", s.is_bug()),
            Err(PayError::Call { error, .. }) => format!("failed {:?}", error.into_inner()),
        }
    }
    let b = geocode(spend, Ok(Place("Panajachel"))).await.must();
    let id = b.paid_ref.id();
    assert_eq!(arm(Ok(b)), r#"ok Place("Panajachel")"#);
    assert_eq!(charge(fx, id).await, Charge::Stated(usd_of(PRICE)));
    let e = geocode(spend, Err(GeoError("timeout"))).await.must_err();
    let id = e.paid_ref().must().id();
    assert_eq!(arm(Err(e)), r#"failed GeoError("timeout")"#);
    assert!(matches!(charge(fx, id).await, Charge::Unknown { .. }));
    let broke = fx.ambient_payer(DayCap::Limited(Usd::ZERO)).await;
    let broke = fx.ambient_spend(broke, CancelCheck::never());
    assert_eq!(
        arm(geocode(&broke, Ok(Place("never"))).await),
        "out_of_money payer_day"
    );
    let cancelled = fx.ambient_spend(fx.default_payer, CancelCheck::from_fn(|| true));
    assert_eq!(
        arm(geocode(&cancelled, Ok(Place("never"))).await),
        "stopped bug=false"
    );
}

/// J4: the `pay_once` match (nested prior, no wildcard) and the `.sent()` one-liner.
async fn j4(fx: &Fixture, spend: &Spend) {
    let key = new_key();
    let first = spend
        .pay_once(key, SMS_PRICE, || async {
            Ok::<_, SmsError>(Sent { billed: None })
        })
        .await;
    match first {
        Ok(Once::Sent(b)) => assert_eq!(
            charge(fx, b.paid_ref.id()).await,
            Charge::Stated(usd_of(SMS_PRICE))
        ),
        Ok(Once::Skipped(_)) | Err(_) => panic!("first send"),
    }
    match spend
        .pay_once(key, SMS_PRICE, || async {
            Ok::<_, SmsError>(Sent { billed: None })
        })
        .await
    {
        Ok(Once::Sent(_)) => panic!("sent twice"),
        Ok(Once::Skipped(used)) => match used.prior {
            Prior::Billed(_) => {}
            Prior::Voided { retry_under } => panic!("{retry_under:?}"),
            Prior::Undecided(why) => panic!("{why:?}"),
        },
        Err(PayError::Stopped(_) | PayError::OutOfMoney(_) | PayError::Call { .. }) => {
            panic!("refused")
        }
    }
    // when only the sent case matters: a replay hands back the `Skipped` arm to handle
    let again = spend
        .pay_once(key, SMS_PRICE, || async {
            Ok::<_, SmsError>(Sent { billed: None })
        })
        .await
        .must()
        .sent();
    assert!(
        matches!(again, Err(ref used) if matches!(used.prior, Prior::Billed(_))),
        "{again:?}"
    );
    assert_eq!(SmsError::Timeout.cost(), FailCost::unknown());
    assert_eq!(SmsError::Rejected.cost(), free_err());
    assert_eq!(Sent { billed: None }.cost(), CallCost::at_price(SMS_PRICE));
}

/// J5: the retry loop returns the LAST attempt's real result with its paid_ref: 3 tries for a
/// retryable error, 1 for a non-retryable one.
async fn j5(spend: &Spend) {
    for (retryable, want) in [(true, 3usize), (false, 1)] {
        let calls = count();
        let mut tries = 0;
        let last = loop {
            tries += 1;
            let calls = calls.clone();
            match spend
                .pay(PRICE, move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err::<ChatReply, _>(WireError::Other { retryable })
                })
                .await
            {
                Err(PayError::Call {
                    error: WireError::Other { retryable: true },
                    ..
                }) if tries < 3 => continue,
                result => break result,
            }
        };
        assert_eq!(seen(&calls), want);
        let e = last.must_err();
        assert!(e.paid_ref().is_some(), "the last attempt's paid_ref");
    }
}

/// `paid_ref()` is `Some` only for `Call`: the other two arms never reached a provider.
async fn paid_ref_only_for_call(fx: &Fixture, spend: &Spend) {
    let n = count();
    let broke = fx.ambient_payer(DayCap::Limited(Usd::ZERO)).await;
    let out = fx
        .ambient_spend(broke, CancelCheck::never())
        .pay(PRICE, ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(out, PayError::OutOfMoney(_)) && out.paid_ref().is_none());
    let stopped = fx
        .ambient_spend(fx.default_payer, CancelCheck::from_fn(|| true))
        .pay(PRICE, ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(stopped, PayError::Stopped(_)) && stopped.paid_ref().is_none());
    let call = spend
        .pay(PRICE, || async { Err::<ChatReply, _>(WireError::Unbilled) })
        .await
        .must_err();
    assert!(matches!(call, PayError::Call { .. }) && call.paid_ref().is_some());
    assert_eq!(seen(&n), 0);
}

/// J8 items 1 to 5: a consumer's tests on the fake, through its public surface.
async fn j8_consumer_tests() {
    // 2. one line, and the same on a ledger the test keeps to read rows back
    let spend = Spend::fake_cap(Usd::dollars(5));
    let one_line = spend
        .pay_once(test_key(), SMS_PRICE, || async {
            Ok::<_, SmsError>(Sent { billed: None })
        })
        .await
        .must()
        .sent();
    assert!(one_line.is_ok(), "the one-line fake admits a first send");
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(5));
    let sent = spend
        .pay_once(test_key(), SMS_PRICE, || async {
            Ok::<_, SmsError>(Sent { billed: None })
        })
        .await
        .must()
        .sent()
        .must();
    assert_eq!(
        fake.charge_of(sent.paid_ref).await,
        Charge::Stated(usd_of(SMS_PRICE))
    );
    assert_eq!(
        fake.reservations().len(),
        1,
        "one call, one row: {:?}",
        fake.reservations()
    );
    // 3. a REAL refusal, from cap 0, for BOTH verbs
    let n = count();
    let r = Spend::fake_cap(Usd::ZERO)
        .pay_once(test_key(), SMS_PRICE, eff_with(CallCost::free(), &n))
        .await;
    assert!(
        matches!(&r, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Allowance),
        "{r:?}"
    );
    let r = Spend::fake_cap(Usd::ZERO)
        .pay(SMS_PRICE, ok_with(CallCost::free(), &n))
        .await;
    assert!(
        matches!(&r, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Allowance),
        "{r:?}"
    );
    // 4. a ledger fault: LedgerDown, the closure never invoked
    fake.script(Script::FailNext {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let r = fake
        .paying()
        .pay_once(test_key(), SMS_PRICE, eff_with(CallCost::free(), &n))
        .await;
    assert!(matches!(
        r,
        Err(PayError::Stopped(Stopped::LedgerDown { .. }))
    ));
    assert_eq!(seen(&n), 0);
    // 5. Unknown end to end
    let e = fake
        .paying()
        .pay_once(test_key(), SMS_PRICE, || async {
            Err::<Sent, _>(SmsError::Timeout)
        })
        .await
        .must_err();
    assert!(matches!(
        fake.charge_of(e.paid_ref().must()).await,
        Charge::Unknown { .. }
    ));
    // FakeLedger::capped refuses with Limit::PayerDay
    let capped = FakeLedger::capped(Usd::cents(1));
    let r = capped
        .paying()
        .pay(
            Price::new(Usd::dollars(1)).must(),
            ok_with(CallCost::free(), &n),
        )
        .await;
    assert!(matches!(r, Err(PayError::OutOfMoney(e)) if e.limit == Limit::PayerDay));
}

/// J8 item 3 and 6: `refusing(r)` for EVERY `Refusal` through BOTH verbs, and every `Seeded`
/// variant through the real settle path.
async fn j8_refusals_and_seeds() {
    let fake = FakeLedger::open();
    let n = count();
    for refusal in [
        Refusal::PayerDay,
        Refusal::Allowance,
        Refusal::Meter,
        Refusal::Overrun,
        Refusal::Sealed,
        Refusal::Cancelled,
    ] {
        let by_pay_once = fake
            .refusing(refusal)
            .pay_once(test_key(), SMS_PRICE, eff_with(CallCost::free(), &n))
            .await
            .must_err();
        let by_pay = fake
            .refusing(refusal)
            .pay(SMS_PRICE, ok_with(CallCost::free(), &n))
            .await
            .must_err();
        for e in [by_pay_once, by_pay] {
            let matches = match (refusal, &e) {
                (Refusal::PayerDay, PayError::OutOfMoney(x)) => x.limit == Limit::PayerDay,
                (Refusal::Allowance, PayError::OutOfMoney(x)) => x.limit == Limit::Allowance,
                (Refusal::Meter, PayError::OutOfMoney(x)) => x.limit == Limit::Meter,
                (Refusal::Overrun, PayError::OutOfMoney(x)) => x.limit == Limit::Overrun,
                (Refusal::Sealed, PayError::Stopped(Stopped::Sealed { .. })) => true,
                (Refusal::Cancelled, PayError::Stopped(Stopped::Cancelled)) => true,
                _ => false,
            };
            assert!(matches, "{refusal:?}: {e:?}");
        }
    }
    assert_eq!(seen(&n), 0, "a refused call never runs its closure");

    let table: Vec<(Seeded, Want)> = vec![
        (Seeded::OkReceived(usd(5)), |_| Prior::Billed(usd(5))),
        (Seeded::OkReceived(Usd::ZERO), |_| Prior::Billed(Usd::ZERO)),
        (Seeded::OkDropped(usd(5)), |_| {
            Prior::Undecided(Undecided::Unclaimed(usd(5)))
        }),
        (Seeded::OkUnknown, |_| {
            Prior::Undecided(Undecided::Unknown { bound: hold(10_000) })
        }),
        (Seeded::ErrFree, |k| Prior::Voided {
            retry_under: k.successor(),
        }),
        (Seeded::Voided, |k| Prior::Voided {
            retry_under: k.successor(),
        }),
        (Seeded::ErrStated(usd(5)), |_| {
            Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(5))))
        }),
        (Seeded::ErrUnknown, |_| {
            Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound: hold(10_000) }))
        }),
        (Seeded::Open, |_| Prior::Undecided(Undecided::InFlight)),
    ];
    for (seeded, want) in table {
        let key = test_key();
        fake.seed(key, seeded).await;
        let got = fake
            .paying()
            .pay_once(key, SMS_PRICE, || async {
                Ok::<_, SmsError>(Sent { billed: None })
            })
            .await
            .must();
        match got {
            Once::Skipped(u) => assert_eq!(u.prior, want(key), "{seeded:?}"),
            Once::Sent(_) => panic!("{seeded:?} must not dispatch"),
        }
    }
}

/// J8 item 7: lifecycle on the fake, with the same engine and the same refusals as Postgres.
async fn j8_lifecycle() {
    use crate::cap::CapLedger;
    let fake = FakeLedger::open();
    let payer = crate::fakes::test_payer();
    fake.create_payer(payer, DayCap::Limited(Usd::dollars(5)))
        .await
        .must();
    let akey = crate::fakes::test_allowance_key();
    let a = fake.allowance(payer, &akey, Usd::dollars(5)).await.must();
    let attempt = WorkKey::from(Uuid::new_v4());
    let n = count();
    let report = a
        .with_work(&attempt, async |s| {
            // a second with_work on the same key while it is open
            let busy = a.with_work(&attempt, async |_other| {}).await.must_err();
            let sub = s
                .with_cap(Usd::cents(50), async |sub| {
                    sub.pay(
                        Price::new(Usd::cents(10)).must(),
                        ok_with(CallCost::free(), &count()),
                    )
                    .await
                    .map(|b| b.paid_ref)
                })
                .await;
            let too_big = s
                .with_cap(Usd::dollars(6), async |_sub| {})
                .await
                .must_err();
            let spent = s
                .pay(
                    Price::new(Usd::dollars(3)).must(),
                    ok_with(CallCost::stated(Usd::dollars(3)), &n),
                )
                .await
                .map(|b| b.paid_ref);
            (busy, sub, too_big, spent)
        })
        .await
        .must();
    let (busy, sub, too_big, spent) = report.value;
    assert_eq!(busy, CapError::KeyInUse);
    assert!(sub.must().value.is_ok(), "a 0.10 call fits a 0.50 sub-cap");
    assert_eq!(
        too_big,
        NestError::ExceedsParent {
            parent: Usd::dollars(5),
            asked: Usd::dollars(6)
        }
    );
    assert!(spent.is_ok());
    assert!(
        matches!(report.cap_spent, Spent::Sealed(_)),
        "{:?}",
        report.cap_spent
    );
    // after a return: the key is spent for ever
    let after = a.with_work(&attempt, async |_s| {}).await.must_err();
    assert_eq!(
        after,
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    // a second key on the same allowance spends the SAME $5: $3 are gone, so $3 more is refused
    let second = a
        .with_work(&WorkKey::from(Uuid::new_v4()), async |s| {
            s.pay(
                Price::new(Usd::dollars(3)).must(),
                ok_with(CallCost::free(), &count()),
            )
            .await
            .map(|b| b.paid_ref)
        })
        .await
        .must();
    assert!(
        matches!(&second.value, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Allowance),
        "{:?}",
        second.value
    );
}

/// J6, the part that needs a real boot: `PgLedger::open` over the fixture's pool.
async fn j6_boot(fx: &Fixture) {
    use crate::config::Setup;
    use crate::errors::OpenError;
    use crate::ids::{AmbientPayer, AnyPayer};
    let (main, signin) = (crate::fakes::test_payer(), AmbientPayer::named("signin"));
    let open = |pool: sqlx::PgPool, main_cap: u32| {
        let payers = [
            (
                AnyPayer::Capped(main),
                DayCap::Limited(Usd::dollars(main_cap)),
            ),
            (AnyPayer::Ambient(signin), DayCap::Limited(Usd::dollars(2))),
        ];
        let (policy, clock) = (super::fixture::suite_policy(), fx.clock.clock());
        async move {
            crate::pg::PgLedger::open(
                pool,
                Setup {
                    policy,
                    clock,
                    payers: &payers,
                },
            )
            .await
        }
    };
    let pool = fx.pg().pool.clone();
    let l1 = open(pool.clone(), 5).await.must();
    let l2 = open(pool.clone(), 5).await.must();
    let e = open(pool.clone(), 9).await.must_err();
    assert!(matches!(e, OpenError::CapConflict(_)), "{e:?}");
    // the pool needs max_connections above settle_concurrency
    let tiny = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy(&fx.pg().scratch.url())
        .must();
    let e = open(tiny, 5).await.must_err();
    assert!(
        matches!(
            e,
            OpenError::SettleNotBelowPool {
                settle: 4,
                pool: 4
            }
        ),
        "{e:?}"
    );
    // the one relation between two knobs, checked at open: a retry that starts above its own cap
    let mut backwards = super::fixture::suite_policy();
    backwards.retry_initial_ms = super::kit::nz(9);
    backwards.retry_max_ms = super::kit::nz(5);
    let e = crate::pg::PgLedger::open(
        fx.pg().pool.clone(),
        Setup { policy: backwards, clock: fx.clock.clock(), payers: &[] },
    )
    .await
    .must_err();
    assert_eq!(e, OpenError::RetryBackwards { initial: 9, max: 5 });
    // the payer `open` declared is a payer: an allowance for it opens on either handle
    let akey = crate::fakes::test_allowance_key();
    let (a1, a2) = (
        crate::cap::CapLedger::allowance(&*l1, main, &akey, Usd::dollars(5))
            .await
            .must(),
        crate::cap::CapLedger::allowance(&*l2, main, &akey, Usd::dollars(5))
            .await
            .must(),
    );
    for (a, w) in [(a1, 1_000), (a2, 2_000)] {
        let report = a
            .with_work(&WorkKey::from(Uuid::new_v4()), async |s| {
                s.pay(PRICE, ok_with(CallCost::stated(usd(w)), &count()))
                    .await
                    .map(|b| b.paid_ref)
            })
            .await
            .must();
        assert!(report.value.is_ok());
    }
    l1.flush(Duration::from_secs(5)).await.must();
    l2.flush(Duration::from_secs(5)).await.must();
    let spent = l1.spend(Scope::Allowance(akey)).await.must();
    assert_eq!(
        spent.sum().bounds_usd(),
        (usd(3_000), usd(3_000)),
        "two handles opened one allowance"
    );
}

/// J6: one payer on purpose, ONE allowance per search, ONE call per attempt, on the fixture's own
/// ledger (both ledgers).
async fn j6_attempts(fx: &Fixture) {
    let payer = crate::fakes::test_payer();
    let day = DayCap::Limited(Usd::dollars(5));
    assert_eq!(
        fx.ledger.create_payer(payer, day).await.must(),
        Applied::Now
    );
    assert_eq!(
        fx.ledger.create_payer(payer, day).await.must(),
        Applied::Already,
        "a rerun asks again and is told so"
    );
    let search_id = Uuid::new_v4();
    let akey = AllowanceKey::from_test_uuid(search_id);
    let allowance = fx
        .cap_ledger
        .allowance(payer, &akey, Usd::dollars(5))
        .await
        .must();
    // a restart calls it again and gets the same allowance
    let again = fx
        .cap_ledger
        .allowance(payer, &akey, Usd::dollars(5))
        .await
        .must();
    // another opening cap is refused and the first stands
    let e = fx
        .cap_ledger
        .allowance(payer, &akey, Usd::dollars(6))
        .await
        .must_err();
    assert!(matches!(e, AllowanceError::NumbersChanged { .. }), "{e:?}");

    let key = WorkKey::from(Uuid::new_v4());
    let report = allowance
        .with_work(&key, async |spend| {
            let answer = spend
                .pay(PRICE, move || async move {
                    Ok::<_, WireError>(ChatReply {
                        usage_cost: Some(usd(3_000)),
                    })
                })
                .await
                .map(|b| b.paid_ref);
            let graded = spend
                .with_cap(Usd::cents(50), async |grading| {
                    grading
                        .pay(PRICE, move || async move {
                            Ok::<_, WireError>(ChatReply {
                                usage_cost: Some(usd(2_000)),
                            })
                        })
                        .await
                        .map(|b| b.paid_ref)
                })
                .await;
            (answer, graded)
        })
        .await
        .must();
    let (answer, graded) = report.value;
    assert!(answer.is_ok());
    let graded = graded.must();
    assert!(graded.value.is_ok());
    let Spent::Sealed(sub) = graded.cap_spent else {
        panic!("the sub-cap's seal read: {:?}", graded.cap_spent)
    };
    assert_eq!(
        sub.bounds_usd(),
        (usd(2_000), usd(2_000)),
        "the sub-cap's family"
    );
    let Spent::Sealed(sum) = report.cap_spent else {
        panic!("the seal read: {:?}", report.cap_spent)
    };
    let (floor, ceiling) = sum.bounds_usd();
    assert_eq!(
        (floor, ceiling),
        (usd(5_000), usd(5_000)),
        "the attempt's family includes its nested cap"
    );
    assert_eq!(
        fx.ledger.spend(Scope::Cap(key)).await.must().sum(),
        sum,
        "Reads::spend(Cap) gives the figure the report carried"
    );

    // a second attempt, a NEW key, spends the SAME allowance (through the handle of the rerun)
    let second = again
        .with_work(&WorkKey::from(Uuid::new_v4()), async |spend| {
            spend
                .pay(PRICE, move || async move {
                    Ok::<_, WireError>(ChatReply {
                        usage_cost: Some(usd(1_000)),
                    })
                })
                .await
                .map(|b| b.paid_ref)
        })
        .await
        .must();
    assert!(second.value.is_ok());
    fx.flush().await;
    let total = fx
        .ledger
        .spend_at(Counted::Allowance(akey.allowance()))
        .await
        .must()
        .sum();
    assert_eq!(
        total.bounds_usd(),
        (usd(6_000), usd(6_000)),
        "both attempts drew from one allowance"
    );
    // the first key ended with its closure
    assert_eq!(
        allowance.with_work(&key, async |_s| {}).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
}
