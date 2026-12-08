//! C49, C52, C53, C56, C61, C62: what a keyed retry is told, the successor key, the attempt
//! guard, the listed cost, and the cost known in the poll the call returns.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::config::CancelCheck;
use crate::cost::{CallCost, MeteredReply, ErrCost, FailCost, Once, Prior, Undecided};
use crate::engine::{Delivery, Engine, Reserve, Returned, Route, Voided};
use crate::errors::{Limit, Misuse, PayError, Stopped};
use crate::ids::{DayCap, ReservationId};
use crate::reads::{Abandon, Charge, Counted, Scope};
use crate::spend::Spend;
use crate::usd::{Price, Usd};
use crate::Sum;

use super::fixture::{Fixture, Kind};
use super::kit::*;
use super::spans::SpanLog;

/// What a keyed retry under `key` is told (it must be `Skipped`: the closure never runs).
async fn prior(fx: &Fixture, spend: &Spend, key: ReservationId) -> Prior {
    // a `pay` returns before its settle lands: wait (briefly) for the close of what came before
    // A deliberately parked call is not waited for past this: its row is read as it stands.
    match fx.hub.flush(fx.settle_wait()).await {
        Ok(()) | Err(_) => {}
    }
    let n = count();
    match spend
        .pay_once(key, price(100), eff_with(CallCost::stated(usd(1)), &n))
        .await
        .must()
    {
        Once::Skipped(u) => {
            assert_eq!(seen(&n), 0, "a replay never invokes the closure");
            u.prior
        }
        Once::Sent(_) => panic!("expected the key to be used"),
    }
}

fn gated_eff(
    gate: &Arc<Notify>,
    runs: &Arc<std::sync::atomic::AtomicUsize>,
    result: Result<CallCost, FailCost>,
) -> impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Eff, F>> + Send>>
       + Send
       + 'static {
    let (gate, runs) = (gate.clone(), runs.clone());
    move || {
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            result.map(Eff).map_err(F)
        })
    }
}

async fn started(runs: &Arc<std::sync::atomic::AtomicUsize>) {
    within("the call never started", async {
        while seen(runs) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Runs a gated `pay_once` whose caller is dropped mid-call, then completes the call.
async fn dropped_caller(
    fx: &Fixture,
    spend: &Spend,
    key: ReservationId,
    result: Result<CallCost, FailCost>,
) {
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let caller = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay_once(key, price(100), gated_eff(&gate, &runs, result))
                .await
                .map(|_| ())
        }
    });
    started(&runs).await;
    caller.abort();
    match caller.await {
        Ok(_) | Err(_) => {}
    }
    gate.notify_one();
    fx.flush().await;
}

pub(super) async fn c49(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let n = count();

    // (a) Ok, paid, taken: Billed.
    let k = new_key();
    spend
        .pay_once(k, price(100), eff_with(CallCost::stated(usd(40)), &n))
        .await
        .must()
        .sent()
        .must();
    assert_eq!(prior(fx, &spend, k).await, Prior::Billed(usd(40)));
    // (b) the caller dropped before it took the reply: Unclaimed, never Billed.
    let k = new_key();
    dropped_caller(fx, &spend, k, Ok(CallCost::stated(usd(40)))).await;
    assert_eq!(
        prior(fx, &spend, k).await,
        Prior::Undecided(Undecided::Unclaimed(usd(40)))
    );
    // (c) free() Ok taken: Billed(0); dropped: Unclaimed(0); both counted as free, in no stated bucket.
    let k = new_key();
    spend
        .pay_once(k, price(100), eff_with(CallCost::free(), &n))
        .await
        .must()
        .sent()
        .must();
    assert_eq!(prior(fx, &spend, k).await, Prior::Billed(Usd::ZERO));
    let kd = new_key();
    dropped_caller(fx, &spend, kd, Ok(CallCost::free())).await;
    assert_eq!(
        prior(fx, &spend, kd).await,
        Prior::Undecided(Undecided::Unclaimed(Usd::ZERO))
    );
    let parts = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must()
        .parts();
    assert_eq!(parts.free_calls, 2);
    // (d) an Unknown Ok result with the caller dropped stays Undecided(Unknown).
    let k = new_key();
    dropped_caller(fx, &spend, k, Ok(CallCost::unknown())).await;
    assert_eq!(
        prior(fx, &spend, k).await,
        Prior::Undecided(Undecided::Unknown { bound: hold(100) })
    );
    // (f) THE FAILED SIDE EFFECT: an unbilled 4xx is Voided, NEVER Billed(0) ...
    let k = new_key();
    let e = spend
        .pay_once(k, price(100), err_with(free_err(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Call { .. }));
    assert_eq!(charge(fx, k).await, Charge::Stated(Usd::ZERO));
    assert_eq!(
        prior(fx, &spend, k).await,
        Prior::Voided {
            retry_under: k.successor()
        }
    );
    let kd = new_key();
    dropped_caller(fx, &spend, kd, Err(free_err())).await;
    assert_eq!(charge(fx, kd).await, Charge::Unclaimed(Usd::ZERO));
    assert_eq!(
        prior(fx, &spend, kd).await,
        Prior::Voided {
            retry_under: kd.successor()
        }
    );
    // ... a billed error is Undecided(Failed(Billed)), taken or dropped alike ...
    let k = new_key();
    spend
        .pay_once(k, price(100), err_with(FailCost::stated(usd(9)), &n))
        .await
        .must_err();
    assert_eq!(
        prior(fx, &spend, k).await,
        Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(9))))
    );
    let kd = new_key();
    dropped_caller(fx, &spend, kd, Err(FailCost::stated(usd(9)))).await;
    assert_eq!(
        prior(fx, &spend, kd).await,
        Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(9))))
    );
    // ... a timeout error (unknown) is Failed(Unknown) ...
    let k = new_key();
    spend
        .pay_once(k, price(100), err_with(FailCost::unknown(), &n))
        .await
        .must_err();
    assert_eq!(
        prior(fx, &spend, k).await,
        Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound: hold(100) }))
    );
    // ... and a sweep-closed row (ended = lost) is Undecided(Unknown); a late Stated settle with
    // returned = err turns the retry into Failed(Billed).
    let swept = admit_with(fx, &Route::Ambient(p), new_key(), hold(100)).await;
    fx.clock.advance(Duration::from_secs(7_200));
    let floor = Duration::from_secs(3_600);
    fx.ledger
        .close_abandoned(Abandon::Ambient, floor, nz(1_000))
        .await
        .must();
    assert_eq!(
        prior(fx, &spend, swept.id).await,
        Prior::Undecided(Undecided::Unknown { bound: hold(100) })
    );
    settle(
        fx,
        &swept,
        stated_as(60, Delivery::Received, Returned::Err, false),
    )
    .await
    .must();
    assert_eq!(
        prior(fx, &spend, swept.id).await,
        Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(60))))
    );
    // (h) a listed Ok reply taken by the caller is Billed(price)
    let k = new_key();
    spend
        .pay_once(k, price(100), eff_with(CallCost::at_price(price(100)), &n))
        .await
        .must()
        .sent()
        .must();
    assert_eq!(prior(fx, &spend, k).await, Prior::Billed(usd(100)));

    // (g) every (charge, ended) row of the mapping, through the real settle path. Nothing maps to
    // Billed unless the row is Stated with ended = ok.
    let table: Vec<(&str, Option<crate::engine::Actual>, Prior)> = vec![
        ("held", None, Prior::Undecided(Undecided::InFlight)),
        ("stated ok", Some(stated(30)), Prior::Billed(usd(30))),
        (
            "stated 0 err",
            Some(stated_as(0, Delivery::Received, Returned::Err, false)),
            Prior::Voided {
                retry_under: new_key(),
            },
        ),
        (
            "stated m err",
            Some(stated_as(30, Delivery::Received, Returned::Err, false)),
            Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(30)))),
        ),
        (
            "unclaimed ok",
            Some(stated_as(30, Delivery::Unreceived, Returned::Ok, false)),
            Prior::Undecided(Undecided::Unclaimed(usd(30))),
        ),
        (
            "unclaimed 0 err",
            Some(stated_as(0, Delivery::Unreceived, Returned::Err, false)),
            Prior::Voided {
                retry_under: new_key(),
            },
        ),
        (
            "unclaimed m err",
            Some(stated_as(30, Delivery::Unreceived, Returned::Err, false)),
            Prior::Undecided(Undecided::Failed(ErrCost::Billed(usd(30)))),
        ),
        (
            "unknown err",
            Some(unknown(Some(Returned::Err))),
            Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound: hold(100) })),
        ),
        (
            "unknown ok",
            Some(unknown(Some(Returned::Ok))),
            Prior::Undecided(Undecided::Unknown { bound: hold(100) }),
        ),
        (
            "unknown lost",
            Some(unknown(None)),
            Prior::Undecided(Undecided::Unknown { bound: hold(100) }),
        ),
    ];
    for (what, actual, want) in table {
        let key = new_key();
        let r = admit_with(fx, &Route::Ambient(p), key, hold(100)).await;
        if let Some(a) = actual {
            settle(fx, &r, a).await.must();
        }
        let got = prior(fx, &spend, key).await;
        let want = match want {
            Prior::Voided { .. } => Prior::Voided {
                retry_under: key.successor(),
            },
            w => w,
        };
        assert_eq!(got, want, "{what}");
        if matches!(got, Prior::Billed(_)) {
            assert_eq!(
                what, "stated ok",
                "Billed only for a Stated row that returned Ok"
            );
        }
    }
    // a voided row reads Voided
    let key = new_key();
    let r = admit_with(fx, &Route::Ambient(p), key, hold(100)).await;
    fx.engine
        .void(key, r.hold, &Route::Ambient(p), r.proof())
        .await
        .must();
    assert_eq!(
        prior(fx, &spend, key).await,
        Prior::Voided {
            retry_under: key.successor()
        }
    );
}

pub(super) async fn c52(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let n = count();
    // a pay_once row is Voided by a free Err
    let key = new_key();
    spend
        .pay_once(key, price(100), err_with(free_err(), &n))
        .await
        .must_err();
    // two workers (a restart and a zombie) both meet Voided with the SAME retry_under
    let (a, b) = futures_util::future::join(prior(fx, &spend, key), prior(fx, &spend, key)).await;
    assert_eq!(
        a,
        Prior::Voided {
            retry_under: key.successor()
        }
    );
    assert_eq!(a, b);
    let Prior::Voided { retry_under } = a else {
        unreachable!()
    };
    // both then call pay_once(retry_under): exactly one is admitted, one dispatch
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let first = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay_once(
                    retry_under,
                    price(100),
                    gated_eff(&gate, &runs, Ok(CallCost::stated(usd(5)))),
                )
                .await
        }
    });
    started(&runs).await;
    assert_eq!(
        prior(fx, &spend, retry_under).await,
        Prior::Undecided(Undecided::InFlight)
    );
    gate.notify_one();
    assert!(matches!(first.await.must().must(), Once::Sent(_)));
    fx.flush().await;
    assert_eq!(seen(&runs), 1, "one dispatch");
    assert_eq!(prior(fx, &spend, retry_under).await, Prior::Billed(usd(5)));
    // with the first of those Voided again, both get K.successor().successor()
    let key2 = new_key();
    spend
        .pay_once(key2, price(100), err_with(free_err(), &n))
        .await
        .must_err();
    let r1 = key2.successor();
    spend
        .pay_once(r1, price(100), err_with(free_err(), &n))
        .await
        .must_err();
    assert_eq!(
        prior(fx, &spend, r1).await,
        Prior::Voided {
            retry_under: r1.successor()
        }
    );
    assert_ne!(r1.successor(), key2.successor());
    // Rule I's owner is (payer, allowance): a LATER ATTEMPT of the same allowance (the restart, or
    // a zombie of the dead one) meets the same Voided row with the same successor, while another
    // allowance, even of the same payer, is refused the key.
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let capped_key = new_key();
    fx.unit_spend(&unit)
        .pay_once(capped_key, price(100), err_with(free_err(), &n))
        .await
        .must_err();
    let (_work, later) = fx.another_attempt(&unit).await;
    assert_eq!(
        prior(fx, &fx.cap_spend(later), capped_key).await,
        Prior::Voided {
            retry_under: capped_key.successor()
        },
        "a later attempt of the same allowance reads the row"
    );
    let stranger = fx
        .unit_for(unit.payer, usd(1_000_000), usd(1_000_000))
        .await;
    let refused = fx
        .unit_spend(&stranger)
        .pay_once(capped_key, price(100), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(
            refused,
            PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))
        ),
        "{refused:?}"
    );
    // the red input: workers that each mint a random key send twice
    let sends = count();
    for _ in 0..2 {
        let once = spend
            .pay_once(new_key(), price(100), eff_with(CallCost::free(), &sends))
            .await
            .must();
        assert!(matches!(once, Once::Sent(_)), "a fresh random key is sent");
    }
    assert_eq!(seen(&sends), 2);
}

pub(super) async fn c53(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Limited(usd(10_000))).await;
    let route = Route::Ambient(p);
    // void by attempt X on an OPEN row written by attempt Y: NotYours, nothing moves
    let y = admit(fx, &route, 500).await;
    let x = crate::engine::Attempt::new();
    let before = counted_day(fx, p).await;
    assert_eq!(
        fx.engine
            .void(y.id, y.hold, &route, crate::engine::NotSent::by_attempt(&x))
            .await
            .must(),
        Voided::NotYours
    );
    assert_eq!(counted_day(fx, p).await, before);
    assert!(matches!(charge(fx, y.id).await, Charge::Held(_)));
    // on X's own open row: Released; no row: Tombstoned carrying X, so Y's late reserve replays Voided
    let own = admit(fx, &route, 100).await;
    assert!(matches!(
        fx.engine
            .void(own.id, own.hold, &route, own.proof())
            .await
            .must(),
        Voided::Released { .. }
    ));
    let id = new_key();
    assert_eq!(
        fx.engine
            .void(id, hold(77), &route, crate::engine::NotSent::by_attempt(&x))
            .await
            .must(),
        Voided::Tombstoned
    );
    let (_a, got) = reserve_raw(fx, &route, id, hold(77)).await;
    assert!(matches!(got, Ok(Reserve::Replayed(r)) if r.charge == Charge::Voided));
    assert_eq!(counted_day(fx, p).await, before);
    // the outbox re-submission of a void that lost the race, after the row settled: AlreadyClosed
    settle(fx, &y, stated(300)).await.must();
    assert_eq!(
        fx.engine
            .void(y.id, y.hold, &route, crate::engine::NotSent::by_attempt(&x))
            .await
            .must(),
        Voided::AlreadyClosed
    );
    assert_eq!(
        fx.engine.void(y.id, y.hold, &route, y.proof()).await.must(),
        Voided::AlreadyClosed
    );
    assert_eq!(charge(fx, y.id).await, Charge::Stated(usd(300)));
    if fx.kind() == Kind::Pg {
        // an UPDATE of `attempt` on any row is rejected by the immutability trigger
        let e =
            sqlx::query("UPDATE budget.reservation SET attempt = gen_random_uuid() WHERE id = $1")
                .bind(y.id)
                .execute(&fx.pg().pool)
                .await
                .must_err();
        assert_eq!(
            e.as_database_error()
                .and_then(|d| d.code().map(|c| c.to_string()))
                .as_deref(),
            Some("23514")
        );
    }
}

const LIST: Price = Price::lit("0.005");

pub(super) async fn c56(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let n = count();
    let listed_micro = crate::fakes::usd_of(LIST).col();
    // (a) at_price settles Stated(P) with listed = true, counted in listed_calls, in the sum
    let a = spend
        .pay(LIST, ok_with(CallCost::at_price(LIST), &n))
        .await
        .must();
    let b = spend
        .pay(LIST, || async {
            Ok::<_, F>(MeteredReply::new((), CallCost::at_price(LIST)))
        })
        .await
        .must();
    assert_eq!(
        charge(fx, a.paid_ref.id()).await,
        Charge::Stated(usd(listed_micro))
    );
    assert_eq!(
        charge(fx, b.paid_ref.id()).await,
        Charge::Stated(usd(listed_micro))
    );
    let day = |fx: &Fixture| Scope::PayerDay {
        payer: p.into(),
        day: today(fx),
    };
    let bk = fx.ledger.spend(day(fx)).await.must();
    assert_eq!(bk.parts().listed_calls, 2);
    assert_eq!(
        bk.parts().stated_calls,
        2,
        "listed is an overlay, not a bucket"
    );
    assert_eq!(
        bk.sum(),
        Sum::Final {
            total: usd(2 * listed_micro),
            listed: usd(2 * listed_micro)
        }
    );
    // (b) stated(usd_of(P)) is listed = false and not counted as listed
    spend
        .pay(
            LIST,
            ok_with(CallCost::stated(crate::fakes::usd_of(LIST)), &n),
        )
        .await
        .must();
    assert_eq!(fx.ledger.spend(day(fx)).await.must().parts().listed_calls, 2);
    // (c) the two are different as CallCost
    assert_ne!(
        CallCost::at_price(LIST),
        CallCost::stated(crate::fakes::usd_of(LIST))
    );
    // (d) a dropped listed Ok settles Unclaimed(P); a keyed retry reads Undecided(Unclaimed(P))
    let kd = new_key();
    dropped_effect(fx, &spend, kd, CallCost::at_price(LIST)).await;
    assert_eq!(
        prior(fx, &spend, kd).await,
        Prior::Undecided(Undecided::Unclaimed(usd(listed_micro)))
    );
    assert_eq!(fx.ledger.spend(day(fx)).await.must().parts().listed_calls, 3);
    // (e) a listed price above its hold records overrun as a stated one does; at or below never
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let s = fx.unit_spend(&unit);
    s.pay(LIST, ok_with(CallCost::at_price(LIST), &n))
        .await
        .must();
    assert!(fx.ledger.overrun_at(unit.meter()).await.must().is_none());
    s.pay(price(10_000), ok_with(CallCost::at_price(LIST), &n))
        .await
        .must();
    fx.flush().await;
    assert!(
        fx.ledger.overrun_at(unit.meter()).await.must().is_none(),
        "at or below the hold never overruns"
    );
    s.pay(
        price(1_000),
        ok_with(CallCost::at_price(Price::new(usd(2_000)).must()), &n),
    )
    .await
    .must();
    fx.flush().await;
    assert_eq!(
        fx.ledger.overrun_at(unit.meter()).await.must().must().excess,
        usd(1_000)
    );
    // (f) a late listed settle on a sweep-closed Unknown row is Corrected and writes listed = true;
    // a second settle with listed = false and the same cost is AlreadyClosed, the first stands.
    let r = admit(fx, &Route::Ambient(p), 5_000).await;
    fx.clock.advance(Duration::from_secs(7_200));
    fx.ledger
        .close_abandoned(
            Abandon::Ambient,
            Duration::from_secs(3_600),
            nz(1_000),
        )
        .await
        .must();
    let before = fx.ledger.spend(day(fx)).await.must().parts().listed_calls;
    let late = settle(
        fx,
        &r,
        stated_as(listed_micro, Delivery::Received, Returned::Ok, true),
    )
    .await
    .must();
    assert!(matches!(late, crate::engine::Settlement::Corrected { .. }));
    assert_eq!(
        fx.ledger.spend(day(fx)).await.must().parts().listed_calls,
        before + 1
    );
    let again = settle(
        fx,
        &r,
        stated_as(listed_micro, Delivery::Received, Returned::Ok, false),
    )
    .await
    .must();
    assert!(matches!(
        again,
        crate::engine::Settlement::AlreadyClosed { .. }
    ));
    assert_eq!(
        fx.ledger.spend(day(fx)).await.must().parts().listed_calls,
        before + 1,
        "the first listed stands"
    );
    // (g)/(h) free rows are listed = false; a metered vendor's calls give listed() == 0, confirmed
    let q = fx.ambient_payer(DayCap::Unmetered).await;
    let qs = fx.ambient_spend(q, CancelCheck::never());
    qs.pay(LIST, ok_with(CallCost::free(), &n)).await.must();
    qs.pay(LIST, ok_with(CallCost::stated(usd(7)), &n))
        .await
        .must();
    fx.flush().await;
    let sum = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: q.into(),
            day: today(fx),
        })
        .await
        .must()
        .sum();
    assert_eq!(sum.listed(), Usd::ZERO);
    assert!(sum.is_confirmed());
}

/// A gated `pay_once` of a listed effect whose caller is dropped mid-call.
async fn dropped_effect(fx: &Fixture, spend: &Spend, key: ReservationId, cost: CallCost) {
    dropped_caller(fx, spend, key, Ok(cost)).await;
}

pub(super) async fn c61(fx: &Fixture) {
    const N: i64 = 4;
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let s = fx.unit_spend(&unit);
    let n = count();
    let micro = crate::fakes::usd_of(LIST).col();
    for _ in 0..N {
        s.pay(LIST, ok_with(CallCost::at_price(LIST), &n))
            .await
            .must();
    }
    fx.flush().await;
    assert!(
        fx.ledger.overrun_at(unit.meter()).await.must().is_none(),
        "one Price as hold and charge never overruns"
    );
    let b = fx
        .ledger
        .spend_at(Counted::Meter(unit.meter()))
        .await
        .must();
    assert_eq!(b.sum().listed(), usd(N * micro));
    assert!(!b.sum().is_confirmed());
    assert_eq!(
        b.sum(),
        Sum::Final {
            total: usd(N * micro),
            listed: usd(N * micro)
        }
    );
    assert_eq!(b.parts().listed, b.sum().listed());
    // N stated calls: listed() == 0, confirmed
    let stated_unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    for _ in 0..N {
        fx.unit_spend(&stated_unit)
            .pay(LIST, ok_with(CallCost::stated(usd(micro)), &n))
            .await
            .must();
    }
    fx.flush().await;
    let sb = fx
        .ledger
        .spend_at(Counted::Meter(stated_unit.meter()))
        .await
        .must();
    assert_eq!(sb.sum().listed(), Usd::ZERO);
    assert!(sb.sum().is_confirmed());
    // a mix reports each part; listed never changes the reservations identity or bounds
    let mixed = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    fx.unit_spend(&mixed)
        .pay(LIST, ok_with(CallCost::at_price(LIST), &n))
        .await
        .must();
    fx.unit_spend(&mixed)
        .pay(LIST, ok_with(CallCost::stated(usd(3)), &n))
        .await
        .must();
    fx.flush().await;
    let mb = fx
        .ledger
        .spend_at(Counted::Meter(mixed.meter()))
        .await
        .must();
    assert_eq!(mb.sum().listed(), usd(micro));
    assert_eq!(mb.sum().bounds_usd(), (usd(micro + 3), usd(micro + 3)));
    assert_eq!(mb.parts().reservations, 2);
    let _ = Limit::Meter;
}

pub(super) async fn c62(fx: &Fixture) {
    // The cost is known in the poll the call returns: a task aborted at the first await after the
    // call completed settles the stated cost Unclaimed, never Unknown.
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let cases: Vec<(&str, Result<CallCost, FailCost>, i64)> = vec![
        (
            "stated equal to the hold",
            Ok(CallCost::stated(usd(1_000))),
            1_000,
        ),
        (
            "stated ABOVE the hold",
            Ok(CallCost::stated(usd(5_000))),
            5_000,
        ),
        ("listed", Ok(CallCost::at_price(price(1_000))), 1_000),
        ("free", Ok(CallCost::free()), 0),
        (
            "an Err with a stated cost",
            Err(FailCost::stated(usd(700))),
            700,
        ),
    ];
    let mut overrun_expected = false;
    for (what, result, cost) in cases {
        let id = abort_after_complete(fx, &unit, result).await;
        assert_eq!(charge(fx, id).await, Charge::Unclaimed(usd(cost)), "{what}");
        if cost > 1_000 {
            overrun_expected = true;
        }
        if overrun_expected {
            let r = fx.ledger.overrun_at(unit.meter()).await.must();
            assert!(r.is_some(), "{what}: the overrun is booked");
        }
        if fx.ledger.overrun_at(unit.meter()).await.must().is_some() {
            // the meter stops: a fresh meter is used for the cases that follow
            break;
        }
    }
    let rec = fx
        .ledger
        .overrun_at(unit.meter())
        .await
        .must()
        .must_with("the above-hold case tripped the meter");
    assert_eq!(rec.excess, usd(4_000));
    let (_a, got) = reserve_raw(fx, &unit.route(), new_key(), hold(1)).await;
    assert!(matches!(got, Ok(Reserve::Exhausted(e)) if e.limit == Limit::Overrun));
    // the remaining cases on a fresh meter
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    for (what, result, cost) in [
        ("listed", Ok(CallCost::at_price(price(1_000))), 1_000),
        ("free", Ok(CallCost::free()), 0),
        (
            "an Err with a stated cost",
            Err(FailCost::stated(usd(700))),
            700,
        ),
    ] {
        let id = abort_after_complete(fx, &unit, result).await;
        assert_eq!(charge(fx, id).await, Charge::Unclaimed(usd(cost)), "{what}");
    }
    // a park BEFORE the call future completes still ends Unknown (Lost)
    let id = abort_before_complete(fx, &unit).await;
    assert_eq!(charge(fx, id).await, Charge::Unknown { bound: hold(1_000) });
    // cost() panicking still ends Unknown: covered by C45
    let _ = SpanLog::default();
}

/// Runs one gated call on a runtime of its own, releases it, and drops that runtime the moment
/// the task parks right after the call completed (the park hook): runtime shutdown aborts the task
/// at exactly that await, and the guard's `Drop` hands the stored close to the outbox. Returns the
/// reservation id (the engine's call log names it).
async fn abort_after_complete(
    fx: &Fixture,
    unit: &super::fixture::Unit,
    result: Result<CallCost, FailCost>,
) -> ReservationId {
    let parked = fx.hub.arm_park();
    abort_on_own_runtime(fx, unit, Some(result), Some(parked)).await
}

/// The same, with the runtime dropped while the call is still running: still Unknown (Lost).
async fn abort_before_complete(fx: &Fixture, unit: &super::fixture::Unit) -> ReservationId {
    abort_on_own_runtime(fx, unit, Some(Ok(CallCost::free())), None).await
}

async fn abort_on_own_runtime(
    fx: &Fixture,
    unit: &super::fixture::Unit,
    result: Option<Result<CallCost, FailCost>>,
    parked: Option<Arc<Notify>>,
) -> ReservationId {
    fx.warm_sockets().await;
    let spend = fx.unit_spend(unit);
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let before = fx.st.calls().len();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let result = result.must_with("a result");
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        rt.block_on(async move {
            let (task_gate, task_runs) = (gate.clone(), runs.clone());
            tokio::spawn(async move {
                // The runtime ends under this call: no outcome is ever read.
                crate::util::lose_reply(
                    spend
                        .pay_once(
                            new_key(),
                            price(1_000),
                            gated_eff(&task_gate, &task_runs, result),
                        )
                        .await,
                );
            });
            // wait for the call to start (the closure ran), then maybe release it and wait for the park
            started(&runs).await;
            if let Some(parked) = parked {
                gate.notify_one();
                parked.notified().await;
            }
        });
        // runtime shutdown: the aborted task's guard hands its close to the outbox
        drop(rt);
        crate::util::sent_or_gone(done_tx.send(()));
    });
    match done_rx.await {
        Ok(()) | Err(_) => {}
    }
    fx.flush().await;
    fx.st
        .calls()
        .iter()
        .skip(before)
        .find(|c| c.op == crate::fakes::Op::Reserve)
        .and_then(|c| c.id)
        .must_with("a reserve was made")
}
