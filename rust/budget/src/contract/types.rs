//! C26, C33, C34, C35: the money type, ids, and the id rule. (The `compile_fail` halves of these
//! rows live in `tests/ui`.)

use crate::cost::CallCost;
use crate::errors::{Limit, PayError};
use uuid::Uuid;

use crate::ids::{
    AllowanceId, AllowanceKey, AmbientPayer, BadValue, Cap, DayCap, IdemKey, MeterId, Payer,
    ReservationId, WorkKey};
use crate::usd::{Hold, HoldError, MissFactor, Price, Split, Usd, UsdError};

use super::fixture::Fixture;
use super::kit::*;

const P: Price = Price::lit("0.005");

pub(super) async fn c26(fx: &Fixture) {
    let split = |e: i64, f: i64, miss: u32| {
        Hold::split(Split {
            estimated: usd(e),
            enforced: usd(f),
            miss: MissFactor::from_per_mille(miss),
        })
    };
    // split ceils; Overflow is checked before Zero; enforced may be ZERO; MissFactor(0) builds
    assert_eq!(split(0, 0, 0), Err(HoldError::Zero));
    assert!(split(1, 0, 0).is_ok());
    assert!(split(1, 0, 1).is_ok());
    let max = Usd::from_micro_usd(u64::try_from(i64::MAX).must()).must();
    assert_eq!(
        Hold::split(Split {
            estimated: max,
            enforced: max,
            miss: MissFactor::from_per_mille(0)
        }),
        Err(HoldError::Overflow)
    );
    assert_eq!(
        Hold::split(Split {
            estimated: max,
            enforced: Usd::ZERO,
            miss: MissFactor::from_per_mille(u32::MAX)
        }),
        Err(HoldError::Overflow),
        "the margin is computed in u128 and overflow is reported, never wrapped"
    );
    // the amounts, read through Fill.asked on a refusal (a hold has no accessor)
    let paused = fx.ambient_payer(DayCap::Limited(Usd::ZERO)).await;
    let spend = fx.ambient_spend(paused, crate::config::CancelCheck::never());
    let n = count();
    let asked = |hold: Hold| {
        let spend = spend.clone();
        let n = n.clone();
        async move {
            match spend
                .pay(hold, ok_with(CallCost::free(), &n))
                .await
                .must_err()
            {
                PayError::OutOfMoney(e) => {
                    assert_eq!(e.limit, Limit::PayerDay);
                    e.asked.micro_usd()
                }
                other => panic!("{other:?}"),
            }
        }
    };
    assert_eq!(
        asked(P.into()).await,
        5_000,
        "const P: Price = Price::lit(\"0.005\") holds 5_000 micro-dollars"
    );
    assert_eq!(asked(Hold::from(Price::new(usd(1)).must())).await, 1);
    // ceil(1_000_003 x 1.150) + 7 = 1_150_004 + 7
    assert_eq!(asked(split(1_000_003, 7, 150).must()).await, 1_150_004 + 7);
    assert_eq!(asked(split(1, 0, 1).must()).await, 2, "split ceils");
    assert_eq!(seen(&n), 0, "a refused call never runs its closure");
    // Price: zero is a value, not a panic; Hold is Copy
    assert_eq!(Price::new(Usd::ZERO), Err(HoldError::Zero));
    let h: Hold = P.into();
    let (h1, h2) = (h, h);
    assert_eq!(h1, h2);
    // `?` on a HoldError inside a fn returning Result<_, PayError<E>> compiles for any E
    fn runtime_price(q: Usd) -> Result<Hold, PayError<std::convert::Infallible>> {
        Ok(Hold::from(Price::new(q)?))
    }
    assert!(matches!(
        runtime_price(Usd::ZERO),
        Err(PayError::Stopped(crate::errors::Stopped::Misuse(
            crate::errors::Misuse::BadHold(HoldError::Zero)
        )))
    ));
    assert_eq!(crate::fakes::usd_of(P), Usd::parse("0.005").must());
}

pub(super) async fn c33(_fx: &Fixture) {
    assert_eq!(Usd::dollars(1), Usd::cents(100));
    assert_eq!(Usd::dollars(1), Usd::parse("1").must());
    assert_eq!(Usd::dollars(1), Usd::parse("1.00").must());
    assert_eq!(Usd::dollars(1), Usd::from_micro_usd(1_000_000).must());
    assert_eq!(Usd::parse("$100").must().micro_usd(), 100_000_000);
    assert_eq!(Usd::parse("100").must().micro_usd(), 100_000_000);
    assert_eq!(Usd::parse("0.0000001"), Err(UsdError::TooPrecise));
    for bad in [
        " 1", "1,000", "1_000", "1e3", "-1", "-0", ".5", "1.", "+1", "$", "", "1.5x", "$$1", "1 ",
    ] {
        assert_eq!(Usd::parse(bad), Err(UsdError::Malformed), "{bad:?}");
    }
    assert_eq!(Usd::parse("9223372036854775808"), Err(UsdError::TooLarge));
    assert_eq!(Usd::parse("9223372036854.775808"), Err(UsdError::TooLarge));
    assert!(Usd::parse("9223372036854.775807").is_ok());
    assert_eq!(Usd::from_micro_usd(u64::MAX), Err(UsdError::TooLarge));
    for (micro, shown) in [
        (0u64, "$0.00"),
        (1, "$0.000001"),
        (5_000, "$0.005"),
        (20, "$0.00002"),
        (1_000_000, "$1.00"),
        (1_234_567_800, "$1234.5678"),
    ] {
        assert_eq!(Usd::from_micro_usd(micro).must().to_string(), shown);
    }
    assert!(Usd::cents(1) < Usd::dollars(1));
    let max = Usd::from_micro_usd(u64::try_from(i64::MAX).must()).must();
    assert_eq!(max.checked_add(Usd::cents(1)), None);
    assert_eq!(
        Usd::cents(1).checked_sub(Usd::cents(2)),
        None,
        "never negative"
    );
    assert_eq!(
        Usd::parse("0.005").must(),
        crate::fakes::usd_of(Price::lit("0.005"))
    );
}

/// The app's own noun, as an app would write it: a newtype over the id it stores.
struct TNoun(Uuid);

impl crate::ids::Noun for TNoun {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

pub(super) async fn c34(_fx: &Fixture) {
    let k = new_key();
    assert_eq!(ReservationId::from_uuid(k.uuid()), Ok(k));
    assert_eq!(ReservationId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
    // a key is one budget minted: a constant, a search id, a v4 the caller made, a payer's id
    // and a flipped bit of a real key are all refused, so two effects can never share a
    // hand-written key
    for not_minted in [
        Uuid::from_u128(1),
        Uuid::from_u128(u128::MAX),
        Uuid::new_v4(),
        Payer::of(&TNoun(Uuid::from_u128(7))).uuid(),
        Uuid::from_u128(k.uuid().as_u128() ^ 1),
        Uuid::from_u128(k.uuid().as_u128() ^ (1 << 127)),
    ] {
        assert_eq!(
            ReservationId::from_uuid(not_minted),
            Err(BadValue::NotMinted),
            "{not_minted}"
        );
    }
    // the successor of a minted key is itself a key a caller may read back from its row
    assert_eq!(
        ReservationId::from_uuid(k.successor().uuid()),
        Ok(k.successor())
    );
    assert_eq!(MeterId::from_column(Uuid::nil()), Err(BadValue::Nil));
    assert_eq!(AllowanceId::from_column(Uuid::nil()), Err(BadValue::Nil));
    // derived ids: infallible, stable across processes (pinned literals: a failing pin means a
    // derivation changed, which renames every payer and every key already stored)
    let u = Uuid::from_u128(7);
    let pins = [
        (
            "Payer::of",
            Payer::of(&TNoun(u)).uuid(),
            "9e4b40f4-d5cb-5256-99f4-ee27ff4cd5d5",
        ),
        (
            "WorkKey::from",
            WorkKey::from(u).uuid(),
            "26d9af28-04cb-5ce2-bb85-aad3c04fa545",
        ),
        (
            "AllowanceKey::of",
            AllowanceKey::of(&TNoun(u)).uuid(),
            "d9fc2272-dcde-5d0e-b80f-5022dc9d7056",
        ),
        (
            "WorkKey::named",
            WorkKey::from_test_name("run-1").uuid(),
            "aab0a2d1-8e5a-5a34-9bf7-d600621bed8d",
        ),
        (
            "AllowanceKey::named",
            AllowanceKey::named("search-1").uuid(),
            "2073783b-8e16-5fe6-86ba-fa920d2e6325",
        ),
        (
            "AmbientPayer::named",
            AmbientPayer::named("signin").uuid(),
            "b780e86e-6d8e-5f3a-810f-ac5188d3e8fc",
        ),
        (
            "key.allowance()",
            AllowanceKey::named("search-1").allowance().uuid(),
            "2d68b3af-345a-5a25-99e2-7ecbe6ec9884",
        ),
        (
            "key.meter()",
            WorkKey::from_test_name("run-1").meter().uuid(),
            "33dd9caa-aa81-511e-b63a-6b4637a99013",
        ),
        (
            "a nil input is still an id",
            Payer::of(&TNoun(Uuid::nil())).uuid(),
            "4a6fe2e1-c043-53dc-96ee-45450004a7a5",
        ),
        (
            "no trim",
            WorkKey::from_test_name(" a").uuid(),
            "6e1d0079-b63e-56f1-ae63-b7874a993971",
        ),
    ];
    for (what, got, pinned) in pins {
        assert_eq!(got.to_string(), pinned, "{what}");
    }
    assert!(!Payer::of(&TNoun(Uuid::nil())).uuid().is_nil());
    assert!(!WorkKey::from(Uuid::nil()).uuid().is_nil());
    assert!(!AllowanceKey::of(&TNoun(Uuid::nil())).uuid().is_nil());
    assert!(!WorkKey::from_test_name(&Uuid::nil().to_string()).uuid().is_nil());
    // equal for equal input, and `named` is what `from` would give for no other family
    assert_eq!(WorkKey::from(u), WorkKey::from(u));
    assert_eq!(WorkKey::from_test_name("a"), WorkKey::from_test_name("a"));
    assert_ne!(WorkKey::from_test_name(" a"), WorkKey::from_test_name("a"), "no trim");
    assert_ne!(WorkKey::from_test_name("a"), WorkKey::from_test_name("A"), "no case fold");
    assert_ne!(WorkKey::from_test_name("a ").uuid(), WorkKey::from_test_name("a").uuid());
    // one input, one id per family: never both a payer and a key
    let ids = [
        Payer::of(&TNoun(u)).uuid(),
        WorkKey::from(u).uuid(),
        AllowanceKey::of(&TNoun(u)).uuid(),
        AmbientPayer::named("x").uuid(),
        Payer::of(&TNoun(Uuid::nil())).uuid(),
    ];
    for (i, x) in ids.iter().enumerate() {
        for y in ids.iter().skip(i + 1) {
            assert_ne!(x, y, "families are separate");
        }
    }
    assert_ne!(WorkKey::from_test_name("x").uuid(), AllowanceKey::named("x").uuid());
    assert_ne!(
        AmbientPayer::named("x").uuid(),
        AllowanceKey::named("x").uuid()
    );
    assert_ne!(
        WorkKey::from_test_name("x").meter().uuid(),
        AllowanceKey::named("x").allowance().uuid()
    );
    assert_ne!(
        WorkKey::from_test_name("x").meter().uuid(),
        WorkKey::from_test_name("x").uuid()
    );
    // checked values
    assert_eq!(Cap::new(Usd::ZERO), Err(BadValue::Zero));
    // a grant key is derived from the noun the grant is for: the same payment is the same key
    // (a retry replays), another payment another key, and the family is its own
    let g = IdemKey::of(&TNoun(u));
    assert_eq!(g, IdemKey::of(&TNoun(u)));
    assert_ne!(g, IdemKey::of(&TNoun(Uuid::from_u128(8))));
    assert!(!g.as_str().is_empty() && g.as_str().len() <= 200);
    assert_ne!(g.as_str(), Payer::of(&TNoun(u)).uuid().to_string());
}

pub(super) async fn c35(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, crate::config::CancelCheck::never());
    let n = count();
    // pay_once returns paid_ref.id() == key
    let key = new_key();
    let once = spend
        .pay_once(key, price(10), eff_with(CallCost::free(), &n))
        .await
        .must()
        .sent()
        .must();
    assert_eq!(once.paid_ref.id(), key);
    // pay returns a fresh id, never shared
    let a = spend
        .pay(price(10), ok_with(CallCost::free(), &n))
        .await
        .must();
    let b = spend
        .pay(price(10), ok_with(CallCost::free(), &n))
        .await
        .must();
    assert_ne!(a.paid_ref.id(), b.paid_ref.id());
    assert_ne!(a.paid_ref.id(), key);
    // successor: pure, never the key, one literal -> one pinned literal
    let lit = ReservationId::from_column(
        Uuid::parse_str("00000000-0000-4000-8000-000000000001").must(),
    )
    .must();
    assert_eq!(lit.successor(), lit.successor());
    assert_ne!(lit.successor(), lit);
    assert_ne!(lit.successor().successor(), lit.successor());
    assert_eq!(
        lit.successor().uuid().to_string(),
        "fcde07ab-9633-59f7-9475-9a589f58b06a"
    );
    // on LedgerDown the id is the one pay minted, and it names a Voided row
    fx.st.push(crate::fakes::Script::FailNext {
        op: crate::fakes::Op::Reserve,
        fault: crate::errors::LedgerFault::Unavailable,
    });
    let e = spend
        .pay(price(10), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    let crate::errors::Stopped::LedgerDown { id, .. } = (match e {
        PayError::Stopped(s) => s,
        other => panic!("{other:?}"),
    }) else {
        panic!("expected LedgerDown")
    };
    fx.flush().await;
    assert_eq!(
        charge(fx, ReservationId::from_uuid(id).must()).await,
        crate::reads::Charge::Voided
    );
}
