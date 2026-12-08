//! C55, C57, C58, C59, C60, C28: the closure and the seal, payer kinds, derived ids, nested caps,
//! the seal's one read under the locks, and the laws after a mixed workload.

use std::fmt::Debug;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::cap::{Allowance, Capped, Spent};
use crate::config::CancelCheck;
use crate::cost::{CallCost, Once, Prior};
use crate::engine::{Engine, Route, Voided};
use crate::errors::{
    CapError, Exhausted, LedgerFault, Limit, Misuse, NestError, PayError, ReadError, SetupError,
    Stopped};
use crate::fakes::{Op, Script};
use crate::ids::{
    AllowanceId, AllowanceKey, AmbientPayer, AnyPayer, DayCap, MeterState,
    Payer, SealReason, WorkKey};
use crate::reads::{Abandon, Applied, Counted, Page, Scope, Sum};
use crate::spend::Spend;
use crate::usd::Usd;
use crate::util::lock;

use super::fixture::{Fixture, Kind};
use super::kit::*;

mod nested;
pub(super) use nested::{c59, c60};

// ---- shared pieces -----------------------------------------------------------------------------

fn key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

fn fin(total: i64) -> Sum {
    Sum::Final {
        total: usd(total),
        listed: Usd::ZERO,
    }
}

/// One unit of money for `with_work` checks: a fresh capped payer and an allowance handle over the
/// scripted engine, so a scripted fault or stall reaches the attempt's open and seal.
struct Rig {
    payer: Payer,
    aid: AllowanceId,
    allowance: Allowance,
}

async fn rig(fx: &Fixture, cap: Usd) -> Rig {
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    rig_for(fx, payer, cap).await
}

async fn rig_for(fx: &Fixture, payer: Payer, cap: Usd) -> Rig {
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, cap).await.must();
    Rig {
        payer,
        aid: akey.allowance(),
        allowance,
    }
}

/// A Spend a closure hands out of its closure, to be used after the cap ended or was dropped.
type Slot = Arc<Mutex<Option<Spend>>>;

fn leak(slot: &Slot, s: &Spend) {
    *lock(slot) = Some(s.clone());
}

fn taken(slot: &Slot) -> Spend {
    lock(slot)
        .clone()
        .must_with("the closure ran and left its Spend")
}

fn seals(fx: &Fixture) -> usize {
    fx.st.calls().iter().filter(|c| c.op == Op::Seal).count()
}

async fn wait_for_seal_call(fx: &Fixture, before: usize) {
    within("the seal never reached the ledger", async {
        while seals(fx) <= before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

fn stopped<T: Debug, E: Debug>(r: Result<T, PayError<E>>) -> Stopped {
    match r {
        Err(PayError::Stopped(s)) => s,
        other => panic!("expected a Stopped refusal, got {other:?}"),
    }
}

fn exhausted<T: Debug, E: Debug>(r: Result<T, PayError<E>>) -> Exhausted {
    match r {
        Err(PayError::OutOfMoney(e)) => e,
        other => panic!("expected OutOfMoney, got {other:?}"),
    }
}

/// A call through `spend` that holds `hold` and settles `cost`.
async fn pay_stated(
    spend: &Spend,
    hold: i64,
    cost: i64,
    n: &Arc<AtomicUsize>,
) -> Result<crate::cost::Billed<R>, PayError<F>> {
    spend
        .pay(price(hold), ok_with(CallCost::stated(usd(cost)), n))
        .await
}

async fn final_of(fx: &Fixture, key: &WorkKey) -> Sum {
    fx.flush().await;
    fx.ledger.spend(Scope::Cap(*key)).await.must().sum()
}

type Gated = Pin<Box<dyn Future<Output = Result<R, F>> + Send>>;

/// A call that parks at `gate` until released, counting its starts.
fn gated(
    gate: &Arc<Notify>,
    runs: &Arc<AtomicUsize>,
    cost: CallCost,
) -> impl FnOnce() -> Gated + Send + 'static {
    let (gate, runs) = (gate.clone(), runs.clone());
    move || {
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            Ok(R(cost))
        })
    }
}

async fn started(runs: &Arc<AtomicUsize>) {
    within("the call never started", async {
        while seen(runs) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// A gated paid call on its own task. A struct, not a bare `JoinHandle`, so a closure that returns
/// it does not "yield an awaitable".
struct Parked(JoinHandle<Result<(), PayError<F>>>);

impl Parked {
    async fn done(self) {
        self.0.await.must().must();
    }
}

/// A gated paid call on its own task, so the caller can go on.
fn spawn_gated(
    spend: &Spend,
    hold: i64,
    cost: i64,
    gate: &Arc<Notify>,
    runs: &Arc<AtomicUsize>,
) -> Parked {
    let (spend, gate, runs) = (spend.clone(), gate.clone(), runs.clone());
    Parked(tokio::spawn(async move {
        spend
            .pay(
                price(hold),
                gated(&gate, &runs, CallCost::stated(usd(cost))),
            )
            .await
            .map(|_billed| ())
    }))
}

/// Opens the gate `ms` from now, from its own task: the caller keeps going meanwhile.
fn release_after(gate: &Arc<Notify>, ms: u64) {
    let gate = gate.clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        gate.notify_one();
    }));
}

async fn meter_rows(fx: &Fixture, a: AllowanceId) -> Option<i64> {
    if fx.kind() == Kind::Fake {
        return None;
    }
    let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM budget.meter WHERE allowance = $1")
        .bind(a)
        .fetch_one(&fx.pg().pool)
        .await
        .must();
    Some(n)
}

// ---- C55 ---------------------------------------------------------------------------------------

pub(super) async fn c55(fx: &Fixture) {
    let n = count();

    // The value and the figure come back together, and the key is spent for good.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, slot) = (key(), Slot::default());
    let Capped { value, cap_spent: spent } = r
        .allowance
        .with_work(&k, async |spend| {
            leak(&slot, &spend);
            pay_stated(&spend, 10, 4, &n).await.must();
            pay_stated(&spend, 10, 4, &n).await.must();
            42u32
        })
        .await
        .must();
    assert_eq!((value, spent), (42, Spent::Sealed(fin(8))));
    let ran = count();
    let again = r.allowance.with_work(&k, async |_s| {
        ran.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(
        again.await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    assert_eq!(seen(&ran), 0, "f does not run on a refused key");
    let kept = taken(&slot);
    let e = stopped(pay_stated(&kept, 10, 4, &n).await);
    assert_eq!(
        e,
        Stopped::Sealed {
            reason: SealReason::Finished
        },
        "a Spend kept past its cap is refused, never silently spent"
    );

    // Dropping the future is the cancel: no seal, no ledger call from the guard, the Spend is
    // Cancelled from then on, and the key stays open for the sweep.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, slot, before) = (key(), Slot::default(), seals(fx));
    let cut = tokio::time::timeout(
        Duration::from_millis(10),
        r.allowance.with_work(&k, async |spend| {
            leak(&slot, &spend);
            std::future::pending::<()>().await;
        }),
    )
    .await;
    assert!(
        cut.is_err(),
        "the closure never returns: the timeout drops the future"
    );
    drop(cut);
    let runs = count();
    let e = stopped(
        taken(&slot)
            .pay(price(10), ok_with(CallCost::free(), &runs))
            .await,
    );
    assert_eq!((e, seen(&runs), seals(fx)), (Stopped::Cancelled, 0, before));
    assert_eq!(
        r.allowance.with_work(&k, async |_s| ()).await.must_err(),
        CapError::KeyInUse
    );

    // A panic in f is the same, and it resumes.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, slot, before) = (key(), Slot::default(), seals(fx));
    let caught = AssertUnwindSafe(r.allowance.with_work(&k, async |spend| -> () {
        leak(&slot, &spend);
        panic!("f panicked");
    }))
    .catch_unwind()
    .await;
    let payload = match caught {
        Err(p) => p,
        Ok(_) => panic!("the panic must resume out of with_work"),
    };
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"f panicked"));
    let e = stopped(pay_stated(&taken(&slot), 10, 4, &n).await);
    assert_eq!((e, seals(fx)), (Stopped::Cancelled, before));
    assert_eq!(
        r.allowance.with_work(&k, async |_s| ()).await.must_err(),
        CapError::KeyInUse
    );

    // The seal waits for the cap's own in-flight call: released within the wait, the call SETTLED.
    let r = rig(fx, usd(1_000_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped { value: call, cap_spent: spent } = r
        .allowance
        .with_work(&key(), async |spend| {
            let call = spawn_gated(&spend, 100, 60, &gate, &runs);
            started(&runs).await;
            release_after(&gate, 4);
            call
        })
        .await
        .must();
    call.done().await;
    assert_eq!(spent, Spent::Sealed(fin(60)));

    // Held shut past the wait, the cap still ends: Open, never Final, and a late settle lands.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, gate, runs) = (key(), Arc::new(Notify::new()), count());
    let Capped { value: call, cap_spent: spent } = r
        .allowance
        .with_work(&k, async |spend| {
            let call = spawn_gated(&spend, 100, 60, &gate, &runs);
            started(&runs).await;
            call
        })
        .await
        .must();
    assert_eq!(
        spent,
        Spent::Sealed(Sum::Open {
            floor: crate::reads::Floor::new(Usd::ZERO),
            ceiling: crate::reads::Ceiling::new(usd(100)),
            listed: Usd::ZERO,
            open_calls: 1,
            unknown_calls: 0
        })
    );
    gate.notify_one();
    call.done().await;
    assert_eq!(final_of(fx, &k).await, fin(60));

    // A dropped hedge loser is still a call of this cap: the seal waits for it.
    let r = rig(fx, usd(1_000_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped {
        value: first,
        cap_spent: spent,
    } = r
        .allowance
        .with_work(&key(), async |spend| {
            let winner = spend.pay(price(10), ok_with(CallCost::stated(usd(10)), &n));
            let loser = spend.pay(price(20), gated(&gate, &runs, CallCost::stated(usd(20))));
            release_after(&gate, 4);
            futures_util::future::select(Box::pin(winner), Box::pin(loser))
                .await
                .factor_first()
                .0
        })
        .await
        .must();
    first.must();
    assert_eq!(spent, Spent::Sealed(fin(30)));

    // `value` comes back untouched, an OutOfMoney inside it included.
    let r = rig(fx, usd(5)).await;
    let Capped { value, cap_spent: spent } = r
        .allowance
        .with_work(&key(), async |spend| pay_stated(&spend, 10, 4, &n).await)
        .await
        .must();
    assert_eq!(exhausted(value).limit, Limit::Allowance);
    assert_eq!(spent, Spent::Sealed(fin(0)));

    // A sweep during f: the seal is the sweep's, f's value is kept, the first reason stays.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, ledger) = (key(), fx.ledger.clone());
    let Capped { value, cap_spent: spent } = r
        .allowance
        .with_work(&k, async |spend| {
            pay_stated(&spend, 10, 4, &n).await.must();
            assert_eq!(ledger.seal_swept(&k).await, Ok(Applied::Now));
            (stopped(pay_stated(&spend, 10, 4, &n).await), 7u32)
        })
        .await
        .must();
    assert_eq!(
        value,
        (
            Stopped::Sealed {
                reason: SealReason::Swept
            },
            7
        )
    );
    assert_eq!(spent, Spent::Sealed(fin(4)));
    assert_eq!(final_of(fx, &k).await, fin(4));
    assert_eq!(
        r.allowance.with_work(&k, async |_s| ()).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );

    // A seal fault: Unread, the cap stays open until the outbox's seal lands, and `flush` waits.
    let r = rig(fx, usd(1_000_000)).await;
    let (k, before) = (key(), seals(fx));
    fx.st.push(Script::FailNext {
        op: Op::Seal,
        fault: LedgerFault::Unavailable,
    });
    fx.st.push(Script::StallBefore(Op::Seal));
    let Capped { cap_spent: spent, .. } = r
        .allowance
        .with_work(&k, async |spend| {
            pay_stated(&spend, 10, 4, &n).await.must();
        })
        .await
        .must();
    assert_eq!(
        spent,
        Spent::Unread {
            fault: LedgerFault::Unavailable
        }
    );
    wait_for_seal_call(fx, before + 1).await;
    let pending = fx.hub.flush(Duration::from_millis(10)).await.must_err();
    assert_eq!(pending.seals, 1, "flush waits for a seal in the outbox");
    assert_eq!(
        r.allowance.with_work(&k, async |_s| ()).await.must_err(),
        CapError::KeyInUse,
        "the cap is still open while the seal is pending"
    );
    fx.st.release_for_suite(Op::Seal);
    fx.flush().await;
    assert_eq!(fx.ledger.seal_swept(&k).await, Ok(Applied::Already));
    assert_eq!(final_of(fx, &k).await, fin(4));
    assert_eq!(
        r.allowance.with_work(&k, async |_s| ()).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
}

// ---- C57 ---------------------------------------------------------------------------------------

pub(super) async fn c57(fx: &Fixture) {
    let n = count();
    // (a) a payer is born ambient or capped; each is spent only its own way.
    let amb = fx.ambient_payer(DayCap::Unmetered).await;
    fx.ambient_spend(amb, CancelCheck::never())
        .pay(price(10), ok_with(CallCost::stated(usd(4)), &n))
        .await
        .must();
    let u = Uuid::new_v4();
    let capped = Payer::from_test_uuid(u);
    assert_eq!(
        fx.ledger.create_payer(capped, DayCap::Unmetered).await,
        Ok(Applied::Now)
    );
    assert_eq!(
        fx.ledger.create_payer(capped, DayCap::Unmetered).await,
        Ok(Applied::Already)
    );
    let a = fx
        .allowance(capped, &AllowanceKey::from_test_uuid(u), usd(100))
        .await
        .must();
    let Capped { value, .. } = a
        .with_work(&key(), async |s| pay_stated(&s, 10, 4, &n).await)
        .await
        .must();
    value.must();

    // (d) no id is minted or stored for the other kind: the same words as an ambient name are
    // another id, and nothing declared it.
    let twin = AmbientPayer::from_test_name(&capped.uuid().to_string());
    assert_ne!(AnyPayer::from(twin).uuid(), capped.uuid());
    let e = stopped(
        fx.ambient_spend(twin, CancelCheck::never())
            .pay(price(10), ok_with(CallCost::stated(usd(4)), &n))
            .await,
    );
    assert_eq!(
        e,
        Stopped::Misuse(Misuse::UnknownPayer { payer: twin.uuid() })
    );

    // (e) an ambient pay on a never-declared payer: UnknownPayer, the closure never runs, no row.
    let ghost = AmbientPayer::from_test_name(&format!("ghost-{}", Uuid::new_v4()));
    let runs = count();
    let e = stopped(
        fx.ambient_spend(ghost, CancelCheck::never())
            .pay(price(10), ok_with(CallCost::stated(usd(4)), &runs))
            .await,
    );
    assert_eq!(
        e,
        Stopped::Misuse(Misuse::UnknownPayer {
            payer: ghost.uuid()
        })
    );
    assert_eq!(seen(&runs), 0);
    assert_eq!(
        fx.ledger.today(ghost.into()).await.must_err(),
        ReadError::UnknownPayer(ghost.into())
    );
    match fx.kind() {
        Kind::Fake => assert!(
            fx.fake()
                .reservations()
                .iter()
                .all(|r| r.payer != ghost.uuid()),
            "no row for a payer nobody declared"
        ),
        Kind::Pg => {
            let (rows,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM budget.reservation WHERE payer = $1")
                    .bind(ghost)
                    .fetch_one(&fx.pg().pool)
                    .await
                    .must();
            assert_eq!(rows, 0);
        }
    }

    // (c) set_day_cap changes the number and never the kind; it never creates a payer.
    let cap5 = DayCap::Limited(usd(5));
    fx.ledger.set_day_cap(amb.into(), cap5).await.must();
    assert_eq!(fx.ledger.today(amb.into()).await.must().cap, cap5);
    fx.ambient_spend(amb, CancelCheck::never())
        .pay(price(1), ok_with(CallCost::stated(usd(1)), &n))
        .await
        .must_with("still ambient after set_day_cap");
    fx.ledger.set_day_cap(capped.into(), cap5).await.must();
    assert_eq!(fx.ledger.today(capped.into()).await.must().cap, cap5);
    fx.allowance(capped, &crate::fakes::test_allowance_key(), usd(100))
        .await
        .must_with("still capped after set_day_cap");
    assert_eq!(
        fx.ledger.set_day_cap(ghost.into(), cap5).await,
        Err(SetupError::UnknownPayer(ghost.into()))
    );

    // (b) and (c) again at the tables: only Postgres has triggers.
    if fx.kind() == Kind::Fake {
        println!("C57 (b) and the use_kind half of (c) skipped on the fake: triggers are a Postgres fact");
        return;
    }
    let pool = &fx.pg().pool;
    let refused = |e: sqlx::Error| {
        let code = e
            .as_database_error()
            .and_then(|d| d.code().map(|c| c.to_string()));
        assert_eq!(code.as_deref(), Some("23514"), "{e}");
        crate::pg::fault_for_suite(e)
    };
    let faults = [
        refused(
            sqlx::query("INSERT INTO budget.allowance (allowance, payer, opened_at) VALUES (gen_random_uuid(), $1, now())")
                .bind(amb)
                .execute(pool)
                .await
                .must_err(),
        ),
        refused(
            sqlx::query(
                "INSERT INTO budget.reservation (id, payer, day, held_micro_usd, hold_kind, attempt, created_at)
                 VALUES (gen_random_uuid(), $1, current_date, 5, 'flat', gen_random_uuid(), now())",
            )
            .bind(capped)
            .execute(pool)
            .await
            .must_err(),
        ),
        refused(
            sqlx::query("UPDATE budget.payer SET use_kind = 'metered' WHERE payer = $1")
                .bind(amb)
                .execute(pool)
                .await
                .must_err(),
        ),
    ];
    for f in faults {
        assert!(
            matches!(&f, LedgerFault::Bug { sqlstate: crate::errors::Sqlstate::Code(c), .. } if c.starts_with(b"23"))
                && f.is_bug(),
            "{f:?}"
        );
    }
    for (p, kind) in [(amb.uuid(), "ambient"), (capped.uuid(), "metered")] {
        let (got,): (String,) =
            sqlx::query_as("SELECT use_kind FROM budget.payer WHERE payer = $1")
                .bind(p)
                .fetch_one(pool)
                .await
                .must();
        assert_eq!(got, kind);
    }
}

// ---- C58 ---------------------------------------------------------------------------------------

pub(super) async fn c58(fx: &Fixture) {
    let n = count();
    let u = Uuid::new_v4();
    assert_ne!(WorkKey::from_test_name(" a"), WorkKey::from_test_name("a"));
    assert_ne!(AllowanceKey::named("a "), AllowanceKey::named("a"));
    assert_eq!(WorkKey::from(u), WorkKey::from(u));
    assert_ne!(AllowanceKey::from_test_uuid(u).uuid(), WorkKey::from(u).uuid());
    assert_ne!(
        AllowanceKey::from_test_uuid(u).allowance().uuid(),
        WorkKey::from(u).meter().uuid()
    );

    // One uuid as an AllowanceKey and as a WorkKey: two ids that do not collide in the tables.
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = AllowanceKey::from_test_uuid(u);
    assert_eq!(
        fx.ledger.admission(Scope::Allowance(akey)).await.must_err(),
        ReadError::AllowanceNotOpen(akey)
    );
    let a = fx.allowance(payer, &akey, usd(1_000_000)).await.must();
    assert_eq!(
        fx.ledger
            .admission(Scope::Allowance(akey))
            .await
            .must()
            .counted.at_most(),
        Usd::ZERO,
        "key.allowance() is the row open_allowance inserted"
    );

    // Two work keys that differ only in whitespace are two attempts on ONE allowance, each
    // sealed on its own: the second runs while the first is open and ends first.
    let tag = Uuid::new_v4();
    let (k1, k2) = (
        WorkKey::from_test_name(&format!("attempt-{tag}")),
        WorkKey::from_test_name(&format!("attempt-{tag} ")),
    );
    assert_ne!(k1.meter(), k2.meter());
    assert_eq!(
        fx.ledger.spend(Scope::Cap(k1)).await.must_err(),
        ReadError::CapNotOpen(k1)
    );
    let work_uuid_as_key = WorkKey::from(u);
    let Capped {
        value: inner,
        cap_spent: spent,
    } = a
        .with_work(&k1, async |s1| {
            pay_stated(&s1, 10, 4, &n).await.must();
            let inner = a
                .with_work(&k2, async |s2| {
                    pay_stated(&s2, 10, 6, &n).await.must().paid_ref
                })
                .await
                .must();
            assert_eq!(
                a.with_work(&k1, async |_s| ()).await.must_err(),
                CapError::KeyInUse
            );
            assert_eq!(
                a.with_work(&k2, async |_s| ()).await.must_err(),
                CapError::Sealed {
                    reason: SealReason::Finished
                }
            );
            inner.cap_spent
        })
        .await
        .must();
    assert_eq!(
        (inner, spent),
        (Spent::Sealed(fin(6)), Spent::Sealed(fin(4)))
    );
    assert_eq!(final_of(fx, &k1).await, fin(4));
    assert_eq!(final_of(fx, &k2).await, fin(6));
    assert_eq!(
        fx.ledger
            .admission_at(Counted::Allowance(akey.allowance()))
            .await
            .must()
            .counted.at_most(),
        usd(10),
        "both attempts drew the one allowance"
    );
    assert_eq!(
        a.with_work(&k1, async |_s| ()).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    // The uuid that named the allowance also names a work key, and they do not meet.
    drop(
        a.with_work(&work_uuid_as_key, async |_s| ())
            .await
            .must_with("one uuid as a WorkKey is not the AllowanceKey"),
    );

    // A nested cap's id is minted inside budget: it never meets a key, so siblings and
    // grandchildren all open, and the root's own meter reads only the root's calls.
    let k = key();
    let Capped { cap_spent: spent, .. } = a
        .with_work(&k, async |s| {
            pay_stated(&s, 10, 1, &n).await.must();
            for _ in 0..2 {
                let sib = s
                    .with_cap(usd(500), async |sub| {
                        pay_stated(&sub, 10, 2, &n).await.must();
                        drop(sub.with_cap(usd(100), async |_deep| ()).await.must());
                    })
                    .await
                    .must();
                assert_eq!(sib.cap_spent, Spent::Sealed(fin(2)));
            }
        })
        .await
        .must();
    assert_eq!(spent, Spent::Sealed(fin(5)));
    let root = fx
        .ledger
        .spend_at(Counted::Meter(k.meter()))
        .await
        .must()
        .parts();
    let cap = fx.ledger.spend(Scope::Cap(k)).await.must().parts();
    assert_eq!(root, cap, "a root meter read is its family, nested rows included");
    assert_eq!(root.reservations, 3);
}

// ---- C28 ---------------------------------------------------------------------------------------

/// A refusal is part of a mixed workload, not a failure of the check.
fn either<T, E>(r: Result<T, E>) {
    match r {
        Ok(_) | Err(_) => {}
    }
}

pub(super) async fn c28(fx: &Fixture) {
    let n = count();
    let unit = fx.unit(usd(1_000_000), usd(500_000)).await;
    let amb = fx.ambient_payer(DayCap::Limited(usd(1_000_000))).await;
    let (root, leaf, ambient) = (
        fx.cap_spend(unit.root),
        fx.unit_spend(&unit),
        fx.ambient_spend(amb, CancelCheck::never()),
    );
    let costs = [
        CallCost::stated(usd(10)),
        CallCost::free(),
        CallCost::unknown(),
        CallCost::at_price(price(7)),
        CallCost::stated(usd(5_000_000)),
    ];
    for (i, c) in costs.iter().enumerate() {
        let spend = if i % 2 == 0 { &root } else { &leaf };
        either(spend.pay(price(100), ok_with(*c, &n)).await);
        either(ambient.pay(price(100), ok_with(*c, &n)).await);
    }

    // Real attempts too: a nested cap with an overrun, one sealed, one swept.
    let r = rig(fx, usd(1_000_000)).await;
    let (finished, swept) = (key(), key());
    let Capped { .. } = r
        .allowance
        .with_work(&finished, async |s| {
            either(pay_stated(&s, 100, 70, &n).await);
            either(
                s.with_cap(usd(1_000), async |sub| {
                    either(pay_stated(&sub, 100, 5_000, &n).await);
                    either(pay_stated(&sub, 100, 5, &n).await);
                })
                .await,
            );
        })
        .await
        .must();
    let ledger = fx.ledger.clone();
    let Capped { .. } = r
        .allowance
        .with_work(&swept, async |s| {
            either(pay_stated(&s, 100, 30, &n).await);
            either(ledger.seal_swept(&swept).await);
        })
        .await
        .must();
    fx.flush().await;

    let day = |p: AnyPayer| Counted::PayerDay(p, today(fx));
    let scopes: [Counted; 8] = [
        Counted::Meter(unit.root),
        Counted::Meter(unit.leaf),
        Counted::Allowance(unit.aid),
        Counted::Meter(finished.meter()),
        Counted::Meter(swept.meter()),
        Counted::Allowance(r.aid),
        day(amb.into()),
        day(unit.payer.into()),
    ];
    for of in scopes {
        assert_eq!(fx.ledger.audit_at(of).await.must(), vec![], "{of:?}");
    }
    assert_eq!(
        fx.ledger.audit_at(day(r.payer.into())).await.must(),
        vec![]
    );
    fx.laws().await;
}
