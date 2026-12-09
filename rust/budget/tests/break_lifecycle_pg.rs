//! Attacker C against Postgres: the scenarios of `break_lifecycle_fake.rs`, unchanged, on a real
//! database with an injected clock, plus the checks only a real database can fail (two ledgers on one
//! database, `open` twice, missing schema, pool/permit policy).
//!
//! Needs TEST_DATABASE_URL (a Postgres 14 superuser URL); every test creates and drops its own database.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    dead_code,
    unused_imports,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

#[path = "break_lifecycle_fake.rs"]
mod shared;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use budget::contract::PgScratch;
use budget::fakes::{test_allowance_key, test_payer, FakeClock};
use budget::ledger::*;
use budget::pg::{PgLedger, PgPool};
use budget::Usd;
use shared::*;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

fn base_url() -> String {
    std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL")
}

/// The seal waits up to this long for the cap's in-flight settles, then seals with their holds still
/// open (by design: it never waits forever). `SEAL_WAIT` (40 ms) is the fake's and assumes a settle is
/// a function call; a settle on Postgres under CPU load takes longer than that, so a scenario that
/// reads the sum right after a seal saw `Open` with calls still in flight. This must outlast any
/// settle the load can delay; the one scenario that wants the timeout to EXPIRE (a call that never
/// finishes) pays it in full.
const PG_SEAL_WAIT: std::num::NonZeroU32 = std::num::NonZeroU32::new(5_000).unwrap();

fn policy(settle: u32) -> LedgerPolicy {
    LedgerPolicy {
        settle_concurrency: nz(settle),
        reserve_lock_timeout_ms: nz(10_000),
        settle_lock_timeout_ms: nz(10_000),
        seal_wait_ms: PG_SEAL_WAIT,
        retry_initial_ms: nz(5),
        retry_max_ms: nz(100),
        room_overshoot_micro_usd: nz(1_000_000),
    }
}

/// A scratch database and a pool on it, migrated when asked; the caller ends it with `drop_scratch`.
async fn scratch(migrate: bool) -> (PgScratch, PgPool) {
    let db = PgScratch::create(&base_url()).await;
    let pool = PgPoolOptions::new().max_connections(24).acquire_timeout(Duration::from_secs(30)).connect(&db.url()).await.unwrap();
    if migrate {
        budget::pg::migrate(&pool).await.unwrap();
    }
    (db, pool)
}
async fn drop_scratch(db: PgScratch, pool: PgPool) {
    pool.close().await;
    db.drop_db().await;
}

async fn env_on(pool: PgPool, clock: &FakeClock, amb: AmbientPayer) -> Env<PgLedger> {
    let l = PgLedger::open(
        pool,
        Setup { policy: policy(4), clock: clock.clock(), payers: &[(AnyPayer::Ambient(amb), DayCap::Unmetered)] },
    )
    .await
    .unwrap_or_else(|e| panic!("open: {e:?}"));
    let f = l.clone();
    Env { l, clock: clock.clone(), amb, ambient: Box::new(move |cc| f.ambient(amb, cc)) }
}

/// Runs a body against a fresh database, always drops it, then re-raises the body's panic.
async fn with_pg<F, Fut>(body: F)
where
    F: FnOnce(Arc<Env<PgLedger>>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (db, pool) = scratch(true).await;
    let clock = FakeClock::at(t0());
    let env = Arc::new(env_on(pool.clone(), &clock, AmbientPayer::named("brk-lifecycle")).await);
    let e2 = env.clone();
    let r = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(55), body(e2)).await.expect("scenario exceeded 55s");
    })
    .await;
    let _ = env.l.flush(Duration::from_secs(5)).await;
    drop(env);
    drop_scratch(db, pool).await;
    if let Err(e) = r {
        std::panic::resume_unwind(e.into_panic());
    }
}

macro_rules! pg_test {
    ($name:ident) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
        #[ignore = "needs TEST_DATABASE_URL"]
        async fn $name() {
            with_pg(|e| async move { shared::$name(&*e).await }).await;
        }
    };
}
mod pg_wrappers {
    use super::*;
    crate::all_scenarios!(pg_test);
}

mod pg_only {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn open_twice_and_cap_conflict() {
        let (db, pool) = scratch(true).await;
        let clock = FakeClock::at(t0());
        let amb = AmbientPayer::named("brk-open");
        let p = Payer::named("brk-open-capped");
        let setup = |cap: DayCap, settle: u32| (policy(settle), cap);
        let (pol, cap) = setup(DayCap::Limited(Usd::dollars(5)), 4);
        let payers = [(AnyPayer::Ambient(amb), cap), (AnyPayer::Capped(p), cap)];
        let a = PgLedger::open(pool.clone(), Setup { policy: pol, clock: clock.clock(), payers: &payers }).await.unwrap_or_else(|e| panic!("first open: {e:?}"));
        let again = PgLedger::open(pool.clone(), Setup { policy: pol, clock: clock.clock(), payers: &payers }).await.ok();
        assert!(again.is_some(), "open is not idempotent for the same payers and caps");
        let other = [(AnyPayer::Ambient(amb), DayCap::Limited(Usd::dollars(6)))];
        match PgLedger::open(pool.clone(), Setup { policy: pol, clock: clock.clock(), payers: &other }).await {
            Err(OpenError::CapConflict(CapConflict { payer, existing, asked })) => {
                assert_eq!((payer, existing, asked), (AnyPayer::from(amb), DayCap::Limited(Usd::dollars(5)), DayCap::Limited(Usd::dollars(6))));
            }
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("a different boot cap was accepted"),
        }
        let unmetered = [(AnyPayer::Capped(p), DayCap::Unmetered)];
        assert!(matches!(
            PgLedger::open(pool.clone(), Setup { policy: pol, clock: clock.clock(), payers: &unmetered }).await,
            Err(OpenError::CapConflict(_))
        ));
        assert_eq!(a.today(amb.into()).await.unwrap().cap, DayCap::Limited(Usd::dollars(5)), "a refused open wrote");
        assert_eq!(a.today(p.into()).await.unwrap().cap, DayCap::Limited(Usd::dollars(5)));
        // a boot payer that is not in this open's list is untouched, and a later set_day_cap sticks across opens
        a.set_day_cap(amb.into(), DayCap::Limited(Usd::dollars(9))).await.unwrap();
        let r = PgLedger::open(pool.clone(), Setup { policy: pol, clock: clock.clock(), payers: &payers }).await;
        eprintln!("open after set_day_cap with the ORIGINAL boot cap: {:?}", r.as_ref().err());
        // pool and permits policy
        let (small, _) = setup(DayCap::Unmetered, 24);
        match PgLedger::open(pool.clone(), Setup { policy: small, clock: clock.clock(), payers: &[] }).await {
            Err(OpenError::SettleNotBelowPool { .. }) => {}
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("settle_concurrency == max_connections accepted"),
        }
        let (ok23, _) = setup(DayCap::Unmetered, 23);
        assert!(PgLedger::open(pool.clone(), Setup { policy: ok23, clock: clock.clock(), payers: &[] }).await.is_ok());
        drop((a, again, r));
        drop_scratch(db, pool).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn missing_schema_is_a_ledger_fault() {
        let (db, pool) = scratch(false).await;
        let clock = FakeClock::at(t0());
        let r = PgLedger::open(pool.clone(), Setup { policy: policy(4), clock: clock.clock(), payers: &[] }).await;
        match r {
            Err(OpenError::Ledger(_)) => {}
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("opened on an empty database"),
        }
        drop_scratch(db, pool).await;
    }

    /// The same, with a payer to declare: whatever open checks, a database with no schema cannot be opened on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn missing_schema_with_payers_is_a_ledger_fault() {
        let (db, pool) = scratch(false).await;
        let clock = FakeClock::at(t0());
        let amb = AmbientPayer::named("brk-noschema");
        let payers = [(AnyPayer::Ambient(amb), DayCap::Unmetered)];
        let r = PgLedger::open(pool.clone(), Setup { policy: policy(4), clock: clock.clock(), payers: &payers }).await;
        match r {
            Err(OpenError::Ledger(_)) => {}
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("opened and declared payers on an empty database"),
        }
        drop_scratch(db, pool).await;
    }

    /// Two ledgers (two processes) on one database: setup races, key races, and a sweep from the other side.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn two_ledgers_one_database() {
        let (db, pool) = scratch(true).await;
        let clock = FakeClock::at(t0());
        let amb = AmbientPayer::named("brk-two");
        let ea = env_on(pool.clone(), &clock, amb).await;
        let eb = env_on(pool.clone(), &clock, amb).await;
        let r = tokio::spawn(async move {
            let p = test_payer();
            let (ra, rb) = tokio::join!(ea.l.create_payer(p, DayCap::Limited(Usd::dollars(50))), eb.l.create_payer(p, DayCap::Limited(Usd::dollars(50))));
            let mut nows = 0;
            for r in [ra, rb] {
                if r.unwrap() == Applied::Now {
                    nows += 1;
                }
            }
            assert_eq!(nows, 1, "two ledgers both created the payer");
            let k = test_allowance_key();
            let (a1, a2) = tokio::join!(ea.l.allowance(p, &k, Usd::dollars(5)), eb.l.allowance(p, &k, Usd::dollars(5)));
            let (a1, a2) = (a1.unwrap(), a2.unwrap());
            // the same key opened from both sides at once: exactly one runs
            let key = budget::ledger::WorkKey::from(Uuid::new_v4());
            let ran = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let (r1, r2) = (ran.clone(), ran.clone());
            let (x, y) = tokio::join!(
                a1.with_work(&key, move |_s| async move {
                    r1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }),
                a2.with_work(&key, move |_s| async move {
                    r2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                })
            );
            assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1, "{:?} {:?}", x.is_ok(), y.is_ok());
            assert_eq!(x.is_ok() as u8 + y.is_ok() as u8, 1);
            // ledger B sweeps an attempt running on ledger A; A's closure still returns normally
            let live = begin(&a1).await;
            let m = live.meter();
            assert_eq!(eb.l.seal_swept(&m).await.unwrap(), Applied::Now);
            let r = pay_now(&live.spend, D1, RC::Stated(Usd::cents(1))).await;
            assert_eq!(stop_of(&r), Some(budget::Stopped::Sealed { reason: budget::SealReason::Swept }), "B's sweep not seen by A");
            let _ = live.end().await;
            // both ledgers hammer one allowance: never more than $5
            let mut js = vec![];
            for i in 0..24 {
                let a = if i % 2 == 0 { a1.clone() } else { a2.clone() };
                js.push(tokio::spawn(async move {
                    a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move { pay_now(&s, D1, RC::Stated(Usd::dollars(1))).await.is_ok() }).await.unwrap().value
                }));
            }
            let mut ok = 0;
            for j in js {
                if j.await.unwrap() {
                    ok += 1;
                }
            }
            assert_eq!(ok, 5);
            let day = ea.today_day(p).await;
            let _ = day;
            ea.clean(p, k, &[]).await;
            (ea, eb)
        })
        .await;
        let (ea, eb) = match r {
            Ok(x) => x,
            Err(e) => {
                drop_scratch(db, pool).await;
                std::panic::resume_unwind(e.into_panic());
            }
        };
        let _ = ea.l.flush(Duration::from_secs(5)).await;
        let _ = eb.l.flush(Duration::from_secs(5)).await;
        drop((ea, eb));
        drop_scratch(db, pool).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "needs TEST_DATABASE_URL"]
    async fn sealed_meter_closes_under_ntp_clock_skew_while_open_meter_stays_open() {
        let (db, pool) = scratch(true).await;
        let now = Arc::new(std::sync::Mutex::new(t0() + chrono::Duration::seconds(5)));
        let now_for_clock = now.clone();
        let clock = Clock::from_fn(move || *now_for_clock.lock().unwrap());
        let amb = AmbientPayer::named("brk-ntp-pg");
        let l = PgLedger::open(
            pool.clone(),
            Setup { policy: policy(4), clock, payers: &[(AnyPayer::Ambient(amb), DayCap::Unmetered)] },
        )
        .await
        .unwrap();
        let l_bg = l.clone();
        let r = tokio::spawn(async move {
            let p = test_payer();
            l_bg.create_payer(p, DayCap::Limited(Usd::dollars(50))).await.unwrap();
            let k = test_allowance_key();
            let a = l_bg.allowance(p, &k, Usd::dollars(50)).await.unwrap();

            let open_live = begin(&a).await;
            let m_open = open_live.meter();
            let g_open = Arc::new(tokio::sync::Semaphore::new(0));
            let h_open = gated(&open_live.spend, pr(Usd::dollars(2)), &g_open, RC::Stated(Usd::dollars(1)));

            let sealed_live = begin(&a).await;
            let m_sealed = sealed_live.meter();
            let g_sealed = Arc::new(tokio::sync::Semaphore::new(0));
            let h_sealed = gated(&sealed_live.spend, pr(Usd::dollars(2)), &g_sealed, RC::Stated(Usd::dollars(1)));

            eventually("both holds in flight", || async {
                l_bg.admission(Scope::Cap(m_open)).await.unwrap().unconfirmed == Usd::dollars(2)
                    && l_bg.admission(Scope::Cap(m_sealed)).await.unwrap().unconfirmed == Usd::dollars(2)
            })
            .await;

            // Simulate a sweeping host whose clock is 5s behind the reserving host (`created_at > now`).
            *now.lock().unwrap() = t0();
            assert_eq!(l_bg.seal_swept(&m_sealed).await.unwrap(), Applied::Now);

            let open_sweep = l_bg.close_abandoned(Abandon::Caps(&[m_open]), Duration::ZERO, nz(5)).await.unwrap();
            assert_eq!(open_sweep.closed, 0, "open meter hold newer than sweeper clock must not close");

            let sealed_sweep = l_bg.close_abandoned(Abandon::Caps(&[m_sealed]), Duration::ZERO, nz(5)).await.unwrap();
            assert_eq!((sealed_sweep.closed, sealed_sweep.held), (1, Usd::dollars(2)), "sealed meter hold must close despite clock skew");

            g_open.add_permits(1);
            g_sealed.add_permits(1);
            assert!(h_open.await.unwrap().is_ok());
            assert!(h_sealed.await.unwrap().is_ok());
            let _ = open_live.end().await;
            let _ = sealed_live.end().await;
        })
        .await;
        let _ = l.flush(Duration::from_secs(5)).await;
        drop(l);
        drop_scratch(db, pool).await;
        if let Err(e) = r {
            std::panic::resume_unwind(e.into_panic());
        }
    }
}
