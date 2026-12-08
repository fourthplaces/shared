//! Attacker B: effects, cost and crashes, black-box against `PgLedger` on a scratch Postgres.
//! `TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55871/postgres cargo test -p budget --test break_effects_pg -- --ignored`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use budget::contract::PgScratch;
use budget::fakes::{test_allowance_key, test_key, test_payer};
use budget::ledger::{
    Allowance, AllowanceKey, AmbientPayer, AnyPayer, CancelCheck, CapLedger, Charge, Clock, DayCap,
    DayReads, LedgerPolicy, Payer, ReadError, Reads, Scope, Setup, WorkKey,
};
use budget::pg::{PgLedger, PgPool};
use budget::{
    Billed, CallCost, Effect, ErrCost, FailCost, Hold, LedgerFault, Limit, Metered, MeteredErr, Misuse, NotActedOn, Once,
    PayError, Price, Prior, Repeatable, ReservationId, Spend, Spent, Stopped, Sum, Undecided, Usd,
};
use futures_util::FutureExt;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

const PRICE: Price = Price::lit("0.005");
/// A vendor's documented refusal: the only way to a free error.
const REFUSED: NotActedOn = NotActedOn::documented("test vendor", "break_effects: a refusal that did nothing");
const HOLD_MICRO: u64 = 5_000;

/// The hold `PRICE` is declared as: what `Charge::Unknown { bound }` must read back.
fn flat() -> Hold {
    Hold::from(PRICE)
}

fn u(s: &str) -> Usd {
    Usd::parse(s).unwrap()
}

// ---- the attacker's organ ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum C {
    Cost(CallCost),
    Panic,
}
#[derive(Debug, Clone, Copy)]
enum F {
    Cost(FailCost),
    Panic,
}
#[derive(Debug)]
struct Eff(C);
impl Metered for Eff {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        match self.0 {
            C::Cost(c) => c,
            C::Panic => panic!("attacker: Eff::cost() panics"),
        }
    }
}
#[derive(Debug)]
struct Rd(C);
impl Metered for Rd {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        match self.0 {
            C::Cost(c) => c,
            C::Panic => panic!("attacker: Rd::cost() panics"),
        }
    }
}
/// A reply whose `cost()` raises a flag: the moment the cost is "known" in the poll that sees the result.
#[derive(Debug)]
struct Flagged(Arc<AtomicBool>, CallCost);
impl Metered for Flagged {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        self.0.store(true, Ordering::SeqCst);
        self.1
    }
}
#[derive(Debug)]
struct Bad(F);
impl MeteredErr for Bad {
    fn cost(&self) -> FailCost {
        match self.0 {
            F::Cost(c) => c,
            F::Panic => panic!("attacker: Bad::cost() panics"),
        }
    }
}
type ER = Result<Eff, Bad>;
type RR = Result<Rd, Bad>;
fn eff_ok(c: CallCost) -> ER {
    Ok(Eff(C::Cost(c)))
}
fn rd_ok(c: CallCost) -> RR {
    Ok(Rd(C::Cost(c)))
}
fn err(c: FailCost) -> Bad {
    Bad(F::Cost(c))
}

// ---- scratch database ----------------------------------------------------------------------------

fn base_url() -> String {
    std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL names a Postgres server this suite may create databases on")
}

/// Drops its database from whichever thread the test ends on: the `pg_runtime_shutdown_*` tests kill the runtime they ran on, and a
/// panicking test must not leak its database, so this cannot wait for an async `drop_db` on the test's own runtime.
struct Scratch(PgScratch);
impl Drop for Scratch {
    fn drop(&mut self) {
        let db = self.0.clone();
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(db.drop_db());
        })
        .join();
    }
}

struct Pg {
    ledger: Arc<PgLedger>,
    pool: PgPool,
    amb_payer: AmbientPayer,
    payer: Payer,
    _scratch: Scratch,
}

struct Opts {
    pool_max: u32,
    acquire_ms: u64,
    settle_conc: u32,
    seal_wait_ms: u32,
}
impl Default for Opts {
    fn default() -> Self {
        Opts { pool_max: 24, acquire_ms: 10_000, settle_conc: 4, seal_wait_ms: 5_000 }
    }
}

impl Pg {
    async fn new() -> Self {
        Self::with(Opts::default()).await
    }
    async fn with(o: Opts) -> Self {
        let scratch = Scratch(PgScratch::create(&base_url()).await);
        let pool: PgPool = PgPoolOptions::new()
            .max_connections(o.pool_max)
            .acquire_timeout(Duration::from_millis(o.acquire_ms))
            .connect(&scratch.0.url())
            .await
            .unwrap();
        budget::pg::migrate(&pool).await.unwrap();
        let amb_payer = AmbientPayer::named("attacker-b-pg");
        let payer = test_payer();
        let payers = [(AnyPayer::Ambient(amb_payer), DayCap::Unmetered), (AnyPayer::Capped(payer), DayCap::Unmetered)];
        let setup_policy = LedgerPolicy {
            settle_concurrency: nz(o.settle_conc),
            reserve_lock_timeout_ms: nz(5_000),
            settle_lock_timeout_ms: nz(5_000),
            seal_wait_ms: nz(o.seal_wait_ms),
            retry_initial_ms: nz(10),
            retry_max_ms: nz(200),
            room_overshoot_micro_usd: nz(1_000_000),
        };
        let payers_vec = payers.to_vec();
        let pool_handle = pool.clone();
        let open = async move {
            PgLedger::open(
                pool,
                Setup { policy: setup_policy, clock: Clock::from_fn(chrono::Utc::now), payers: &payers_vec },
            )
            .await
            .unwrap()
        };
        let ledger = open.await;
        Pg { ledger, pool: pool_handle, amb_payer, payer, _scratch: scratch }
    }
    /// The runtimes this file kills must never open a pool socket (see `budget::contract::warm_pool`).
    async fn warm_sockets_on_this_runtime(&self) {
        budget::contract::warm_pool(&self.pool).await;
    }
    fn ambient(&self) -> Spend {
        self.ledger.ambient(self.amb_payer, CancelCheck::never())
    }
    fn ambient_with(&self, c: CancelCheck) -> Spend {
        self.ledger.ambient(self.amb_payer, c)
    }
    async fn allowance(&self, cap: Usd) -> (AllowanceKey, Allowance) {
        let k = test_allowance_key();
        let a = self.ledger.allowance(self.payer, &k, cap).await.unwrap();
        (k, a)
    }
    async fn flush(&self) {
        self.ledger.flush(Duration::from_secs(30)).await.unwrap();
    }
    async fn amb_sum(&self) -> Sum {
        self.flush().await;
        self.ledger.today(AnyPayer::from(self.amb_payer)).await.unwrap().buckets.sum()
    }
    async fn amb_counted(&self) -> u64 {
        self.flush().await;
        let t = self.ledger.today(AnyPayer::from(self.amb_payer)).await.unwrap();
        self.ledger
            .admission(Scope::PayerDay { payer: AnyPayer::from(self.amb_payer), day: t.day })
            .await
            .unwrap()
            .counted
            .at_most().micro_usd()
    }
    async fn allowance_sum(&self, k: &AllowanceKey) -> Sum {
        self.flush().await;
        self.ledger.spend(Scope::Allowance(*k)).await.unwrap().sum()
    }
}

fn assert_open_unknown(s: Sum, n_unknown: u64, min_ceiling: u64) {
    match s {
        Sum::Open { floor, ceiling, unknown_calls, .. } => {
            assert_eq!(unknown_calls, n_unknown, "{s:?}");
            assert!(ceiling.at_most().micro_usd() >= min_ceiling, "ceiling below the hold: {s:?}");
            assert!(floor.at_least().micro_usd() <= ceiling.at_most().micro_usd(), "{s:?}");
        }
        Sum::Final { .. } => panic!("an unknown call read as Final (counted as zero?): {s:?}"),
    }
    assert!(s.exact().is_none());
    assert!(!s.is_confirmed());
}

fn assert_final(s: Sum, total: u64, listed: u64) {
    match s {
        Sum::Final { total: t, listed: l } => {
            assert_eq!(t.micro_usd(), total, "{s:?}");
            assert_eq!(l.micro_usd(), listed, "{s:?}");
        }
        Sum::Open { .. } => panic!("expected Final, got {s:?}"),
    }
}

async fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..4000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn skipped(o: Once<Eff>) -> budget::Skipped {
    match o.sent() {
        Err(s) => s,
        Ok(b) => panic!("expected Skipped, the call ran: {:?}", b.paid_ref),
    }
}

async fn once_counted(
    spend: &Spend,
    key: ReservationId,
    price: Price,
    n: &Arc<AtomicU32>,
    result: impl FnOnce() -> ER + Send + 'static,
) -> Result<Once<Eff>, PayError<Bad>> {
    let n = n.clone();
    spend
        .pay_once(key, price, move || async move {
            n.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            result()
        })
        .await
}

async fn pay_rd(spend: &Spend, r: Result<Rd, Bad>) -> Result<Billed<Rd>, PayError<Bad>> {
    spend.pay(PRICE, move || async move { r }).await
}

async fn charge_of(pg: &Pg, r: &Result<Billed<Rd>, PayError<Bad>>) -> Charge {
    let p = match r {
        Ok(b) => b.paid_ref,
        Err(e) => e.paid_ref().expect("a Call error carries its paid_ref"),
    };
    pg.flush().await;
    pg.ledger.cost_of(&[p.id()]).await.unwrap().remove(0).expect("paid_ref not on ledger")
}

// =================================================================================================
// (1) PAID TWICE
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_once_race_ambient_dispatches_exactly_once() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..64 {
        let (s, n) = (spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await
        }));
    }
    let (mut sent, mut skip) = (0, 0);
    for h in hs {
        match h.await.unwrap() {
            Ok(Once::Sent(_)) => sent += 1,
            Ok(Once::Skipped(s)) => {
                skip += 1;
                assert!(
                    matches!(s.prior, Prior::Undecided(Undecided::InFlight) | Prior::Billed(_) | Prior::Undecided(Undecided::Unclaimed(_))),
                    "{:?}",
                    s.prior
                );
            }
            Err(PayError::Stopped(s)) => panic!("racer stopped: {s:?}"),
            Err(_) => panic!("racer refused"),
        }
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "closure ran more than once under one key");
    assert_eq!((sent, skip), (1, 63));
    assert_final(pg.amb_sum().await, 4_000, 0);
    let again = skipped(spend.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap());
    assert_eq!(again.prior, Prior::Billed(u("0.004")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_once_race_across_attempts_of_one_allowance() {
    let pg = Pg::new().await;
    let (k, allowance) = pg.allowance(Usd::dollars(10)).await;
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..8 {
        let (a, n) = (allowance.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let capped = a
                .with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
                    let mut inner = vec![];
                    for _ in 0..4 {
                        let (s, n) = (spend.clone(), n.clone());
                        inner.push(tokio::spawn(async move {
                            once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.map(|_| ())
                        }));
                    }
                    for h in inner {
                        assert!(h.await.unwrap().is_ok());
                    }
                })
                .await
                .unwrap();
            let _ = capped;
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "one key, one dispatch across attempts");
    assert_final(pg.allowance_sum(&k).await, 4_000, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_voided_retry_under_races_to_one_dispatch() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let key = test_key();
    let first = spend.pay_once(key, PRICE, || async { Err::<Eff, _>(err(FailCost::not_acted_on(REFUSED))) }).await;
    assert!(matches!(first, Err(PayError::Call { .. })));
    pg.flush().await;
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..48 {
        let (s, n) = (spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let sk = match s.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap() {
                Once::Skipped(sk) => sk,
                Once::Sent(_) => panic!("a Voided key re-dispatched under the SAME key"),
            };
            let Prior::Voided { retry_under } = sk.prior else { panic!("{:?}", sk.prior) };
            let r = once_counted(&s, retry_under, PRICE, &n, || eff_ok(CallCost::stated(u("0.003")))).await.unwrap();
            (retry_under, r.sent().is_ok())
        }));
    }
    let mut keys = std::collections::HashSet::new();
    let mut sent = 0;
    for h in hs {
        let (k, s) = h.await.unwrap();
        keys.insert(k);
        sent += usize::from(s);
    }
    assert_eq!(keys.len(), 1);
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_eq!(sent, 1);
    assert_final(pg.amb_sum().await, 3_000, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_key_owned_elsewhere_and_two_owner_race() {
    let pg = Pg::new().await;
    let (_k1, a1) = pg.allowance(Usd::dollars(5)).await;
    let (_k2, a2) = pg.allowance(Usd::dollars(5)).await;
    let ambient = pg.ambient();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let n1 = n.clone();
    let _ = a1.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
        assert!(once_counted(&s, key, PRICE, &n1, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap().sent().is_ok());
    })
    .await
    .unwrap();
    let n2 = n.clone();
    let _ = a2.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
        let r = once_counted(&s, key, PRICE, &n2, || eff_ok(CallCost::free())).await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. })))));
    })
    .await
    .unwrap();
    let r = once_counted(&ambient, key, PRICE, &n, || eff_ok(CallCost::free())).await;
    assert!(matches!(r, Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. })))));
    assert_eq!(n.load(Ordering::SeqCst), 1);

    // fresh key raced between two owners
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for i in 0..16 {
        let (a, n) = (if i % 2 == 0 { a1.clone() } else { a2.clone() }, n.clone());
        hs.push(tokio::spawn(async move {
            a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
                once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.map(|_| ())
            })
            .await
            .unwrap()
            .value
        }));
    }
    for h in hs {
        match h.await.unwrap() {
            Ok(()) | Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))) => {}
            Err(_) => panic!("unexpected refusal"),
        }
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "two owners both dispatched under one key");
}

/// A starved pool (acquire timeouts) turns reserves into LedgerDown. Racers on one key retry under the
/// documented rules; across all of it: dispatches per logical call <= 1, and the settled money is
/// exactly what was dispatched.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_starved_pool_racers_never_double_dispatch() {
    let pg = Pg::with(Opts { pool_max: 6, acquire_ms: 150, settle_conc: 3, seal_wait_ms: 5_000 }).await;
    let spend = pg.ambient();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..40 {
        let (s, n) = (spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let mut k = key;
            let mut sent = 0u32;
            for _ in 0..300 {
                match once_counted(&s, k, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await {
                    Ok(Once::Sent(_)) => {
                        sent += 1;
                        break;
                    }
                    Ok(Once::Skipped(sk)) => match sk.prior {
                        Prior::Voided { retry_under } => k = retry_under,
                        Prior::Undecided(Undecided::InFlight) => tokio::time::sleep(Duration::from_millis(20)).await,
                        Prior::Billed(_) | Prior::Undecided(Undecided::Unclaimed(_)) => break,
                        Prior::Undecided(other) => {
                            // an undecided that is not InFlight: nobody may resend; stop
                            let _ = other;
                            break;
                        }
                    },
                    Err(PayError::Stopped(Stopped::LedgerDown { .. })) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(_) => break,
                }
            }
            sent
        }));
    }
    let mut sent = 0;
    for h in hs {
        sent += h.await.unwrap();
    }
    let dispatched = n.load(Ordering::SeqCst);
    assert!(dispatched <= 1, "{dispatched} dispatches for one logical call under a starved pool");
    assert_eq!(sent, dispatched.min(sent));
    pg.flush().await;
}

// =================================================================================================
// (2) UNKNOWN COUNTED AS ZERO
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_costs_that_are_not_a_provider_word_stay_counted() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let mut expect_unknown = 0u64;
    let ok_costs = [CallCost::unknown(), CallCost::stated(Usd::ZERO), CallCost::stated(u("0.000000"))];
    for c in ok_costs {
        let r = pay_rd(&spend, rd_ok(c)).await;
        assert!(r.is_ok());
        assert_eq!(charge_of(&pg, &r).await, Charge::Unknown { bound: flat() });
        expect_unknown += 1;
    }
    let costs = vec![FailCost::unknown(), FailCost::stated(Usd::ZERO)];
    for c in costs {
        let r = pay_rd(&spend, Err(err(c))).await;
        assert!(matches!(r, Err(PayError::Call { .. })));
        assert_eq!(charge_of(&pg, &r).await, Charge::Unknown { bound: flat() }, "{c:?}");
        expect_unknown += 1;
    }
    assert_eq!(pg.amb_counted().await, expect_unknown * HOLD_MICRO);
    assert_open_unknown(pg.amb_sum().await, expect_unknown, expect_unknown * HOLD_MICRO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_a_vendor_proof_is_free_and_nothing_else() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    for proof in [REFUSED, NotActedOn::documented("another vendor", "its documented 4xx")] {
        let r = pay_rd(&spend, Err(err(FailCost::not_acted_on(proof)))).await;
        assert!(matches!(r, Err(PayError::Call { .. })));
    }
    assert_eq!(pg.amb_counted().await, 0);
    assert_final(pg.amb_sum().await, 0, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_panics_settle_unknown_never_zero() {
    let pg = Pg::new().await;
    for which in 0..4 {
        let s = pg.ambient();
        let res = AssertUnwindSafe(async move {
            match which {
                0 => s
                    .pay(PRICE, move || async move {
                        if which == 0 {
                            panic!("attacker: panic inside call");
                        }
                        rd_ok(CallCost::free())
                    })
                    .await
                    .map(|_| ()),
                1 => s
                    .pay(PRICE, move || {
                        if which == 1 {
                            panic!("attacker: panic in the sync prefix");
                        }
                        async move { rd_ok(CallCost::free()) }
                    })
                    .await
                    .map(|_| ()),
                2 => s.pay(PRICE, move || async move { Ok::<_, Bad>(Rd(C::Panic)) }).await.map(|_| ()),
                _ => s.pay(PRICE, move || async move { Err::<Rd, _>(Bad(F::Panic)) }).await.map(|_| ()),
            }
        })
        .catch_unwind()
        .await;
        assert!(res.is_err(), "case {which}: panic must resume in the caller");
    }
    assert_eq!(pg.amb_counted().await, 4 * HOLD_MICRO, "every panic stays counted at its hold");
    assert_open_unknown(pg.amb_sum().await, 4, 4 * HOLD_MICRO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_pay_once_panics_read_undecided_and_never_resend() {
    let pg = Pg::new().await;
    for which in 0..4 {
        let s = pg.ambient();
        let key = test_key();
        let s2 = s.clone();
        let res = AssertUnwindSafe(async move {
            match which {
                0 => s2.pay_once(key, PRICE, move || async move { if which == 0 { panic!("x") } eff_ok(CallCost::free()) }).await.map(|_| ()),
                1 => s2.pay_once(key, PRICE, move || { if which == 1 { panic!("x") } async move { eff_ok(CallCost::free()) } }).await.map(|_| ()),
                2 => s2.pay_once(key, PRICE, move || async move { Ok::<_, Bad>(Eff(C::Panic)) }).await.map(|_| ()),
                _ => s2.pay_once(key, PRICE, move || async move { Err::<Eff, _>(Bad(F::Panic)) }).await.map(|_| ()),
            }
        })
        .catch_unwind()
        .await;
        assert!(res.is_err());
        pg.flush().await;
        let n = Arc::new(AtomicU32::new(0));
        let sk = skipped(once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(n.load(Ordering::SeqCst), 0, "case {which}: re-sent after a panic");
        assert!(
            matches!(
                sk.prior,
                Prior::Undecided(Undecided::Unknown { .. }) | Prior::Undecided(Undecided::Failed(ErrCost::Unknown { .. }))
            ),
            "case {which}: {:?}",
            sk.prior
        );
    }
    assert_eq!(pg.amb_counted().await, 4 * HOLD_MICRO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_caller_dropped_mid_call_cost_is_still_booked() {
    let cases: Vec<(&str, Result<CallCost, FailCost>, u64, bool)> = vec![
        ("ok stated", Ok(CallCost::stated(u("0.004"))), 4_000, true),
        ("ok unknown", Ok(CallCost::unknown()), HOLD_MICRO, false),
        ("err stated", Err(FailCost::stated(u("0.003"))), 3_000, true),
        ("err unknown", Err(FailCost::unknown()), HOLD_MICRO, false),
        ("err refused 404", Err(FailCost::not_acted_on(REFUSED)), 0, true),
        ("err 504", Err(FailCost::unknown()), HOLD_MICRO, false),
    ];
    for (name, outcome, counted, fin) in cases {
        let pg = Pg::new().await;
        let started = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (s, st, g) = (pg.ambient(), started.clone(), gate.clone());
        let h = tokio::spawn(async move {
            let _ = s
                .pay(PRICE, move || async move {
                    st.store(true, Ordering::SeqCst);
                    g.notified().await;
                    match outcome {
                        Ok(c) => rd_ok(c),
                        Err(c) => Err(err(c)),
                    }
                })
                .await;
        });
        wait_for("start", || started.load(Ordering::SeqCst)).await;
        h.abort();
        let _ = h.await;
        gate.notify_one();
        assert_eq!(pg.amb_counted().await, counted, "{name}");
        if fin {
            assert_final(pg.amb_sum().await, counted, 0);
        } else {
            assert_open_unknown(pg.amb_sum().await, 1, HOLD_MICRO);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_pay_once_caller_dropped_inflight_then_unclaimed() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        let _ = s
            .pay_once(key, PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                g.notified().await;
                eff_ok(CallCost::stated(u("0.004")))
            })
            .await;
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    h.abort();
    let _ = h.await;
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::InFlight));
    gate.notify_one();
    pg.flush().await;
    let sk = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Unclaimed(u("0.004"))));
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_final(pg.amb_sum().await, 4_000, 0);
}

/// The call's runtime is torn down mid-call (ledger built on the TEST runtime): the hold stays counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_runtime_shutdown_mid_call_leaves_unknown_at_hold() {
    let pg = Pg::new().await;
    pg.warm_sockets_on_this_runtime().await;
    let spend = pg.ambient();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let st = started.clone();
    rt.spawn(async move {
        let _ = spend
            .pay(PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(3600)).await;
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    rt.shutdown_background();
    assert_eq!(pg.amb_counted().await, HOLD_MICRO);
    assert_open_unknown(pg.amb_sum().await, 1, HOLD_MICRO);
}

/// "A task aborted at any later point settles that cost, never Unknown": the reply's `cost()` runs in
/// the poll that sees the result; the instant it ran, kill the runtime. Whatever the timing, the row must
/// end Stated/Unclaimed at 4000 (never left Unknown at the hold, never lost).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_runtime_shutdown_right_after_cost_known_books_the_stated_cost() {
    let pg = Pg::new().await;
    let rounds = 40usize;
    for i in 0..rounds {
        pg.warm_sockets_on_this_runtime().await;
        let spend = pg.ambient();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let known = Arc::new(AtomicBool::new(false));
        let k2 = known.clone();
        // A `pay` that ends before the cost is known never ran the closure: say why, instead of waiting
        // out a flag that can no longer be raised.
        let (ended_tx, mut ended) = tokio::sync::oneshot::channel::<String>();
        rt.spawn(async move {
            let r = spend
                .pay(PRICE, move || async move { Ok::<_, Bad>(Flagged(k2, CallCost::stated(u("0.004")))) })
                .await;
            let _ = ended_tx.send(match r {
                Ok(_) => "paid".to_owned(),
                Err(PayError::Stopped(s)) => format!("stopped: {s:?}"),
                Err(PayError::OutOfMoney(e)) => format!("out of money: {e:?}"),
                Err(PayError::Call { .. }) => "the call failed".to_owned(),
            });
        });
        wait_for("cost known", || {
            if known.load(Ordering::SeqCst) {
                return true;
            }
            if let Ok(how) = ended.try_recv() {
                panic!("round {i}: pay ended before the cost was known: {how}");
            }
            false
        })
        .await;
        if i % 3 == 1 {
            tokio::time::sleep(Duration::from_micros(300)).await;
        }
        rt.shutdown_background();
    }
    let s = pg.amb_sum().await;
    assert_final(s, rounds as u64 * 4_000, 0);
    assert_eq!(pg.amb_counted().await, rounds as u64 * 4_000);
}

/// Same with an Err whose stated cost is known the moment `E::cost()` is polled — via the error path.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_every_closed_call_under_load_is_accounted_exactly() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let ran = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for i in 0..120u32 {
        let (s, r) = (spend.clone(), ran.clone());
        hs.push(tokio::spawn(async move {
            s.pay(PRICE, move || async move {
                r.fetch_add(1, Ordering::SeqCst);
                if i % 5 == 0 {
                    Err(err(FailCost::stated(u("0.003"))))
                } else {
                    rd_ok(CallCost::stated(u("0.004")))
                }
            })
            .await
            .map(|_| ())
        }));
    }
    let (mut oks, mut errs) = (0u64, 0u64);
    for h in hs {
        match h.await.unwrap() {
            Ok(()) => oks += 1,
            Err(PayError::Call { .. }) => errs += 1,
            Err(PayError::Stopped(s)) => panic!("stopped: {s:?}"),
            Err(PayError::OutOfMoney(_)) => panic!("out of money on an unmetered payer"),
        }
    }
    assert_eq!(u64::from(ran.load(Ordering::SeqCst)), oks + errs);
    assert_final(pg.amb_sum().await, oks * 4_000 + errs * 3_000, 0);
}

// =================================================================================================
// (3) CANCELLED BEFORE SEND
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_ambient_cancel_before_send_is_a_voided_zero() {
    let pg = Pg::new().await;
    let flag = Arc::new(AtomicBool::new(true));
    let spend = pg.ambient_with(CancelCheck::from_fn({
        let flag = flag.clone();
        move || flag.load(Ordering::SeqCst)
    }));
    let n = Arc::new(AtomicU32::new(0));
    for _ in 0..5 {
        let n2 = n.clone();
        let r = spend
            .pay(PRICE, move || async move {
                n2.fetch_add(1, Ordering::SeqCst);
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))));
    }
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_eq!(pg.amb_counted().await, 0);
    assert_final(pg.amb_sum().await, 0, 0);

    // pay_once: Voided successor; a replay does not poll the check
    let polls = Arc::new(AtomicU32::new(0));
    let (f2, p2) = (flag.clone(), polls.clone());
    let spend = pg.ambient_with(CancelCheck::from_fn(move || {
        p2.fetch_add(1, Ordering::SeqCst);
        f2.load(Ordering::SeqCst)
    }));
    let key = test_key();
    let r = once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await;
    assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))));
    pg.flush().await;
    let sk = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    let Prior::Voided { retry_under } = sk.prior else { panic!("{:?}", sk.prior) };
    flag.store(false, Ordering::SeqCst);
    assert!(once_counted(&spend, retry_under, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap().sent().is_ok());
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_final(pg.amb_sum().await, 4_000, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_dropped_with_work_future_cancels_leaked_spends() {
    let pg = Pg::new().await;
    let (k, allowance) = pg.allowance(Usd::dollars(1)).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Spend>();
    let wk = WorkKey::from(Uuid::new_v4());
    let h = tokio::spawn(async move {
        let _ = allowance
            .with_work(&wk, |spend| async move {
                tx.send(spend).unwrap();
                std::future::pending::<()>().await;
            })
            .await;
    });
    let leaked = rx.recv().await.unwrap();
    assert!(leaked.pay(PRICE, || async { rd_ok(CallCost::stated(u("0.004"))) }).await.is_ok());
    h.abort();
    let _ = h.await;
    let n = Arc::new(AtomicU32::new(0));
    let n2 = n.clone();
    let r = leaked
        .pay(PRICE, move || async move {
            n2.fetch_add(1, Ordering::SeqCst);
            rd_ok(CallCost::stated(u("0.004")))
        })
        .await;
    assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled | Stopped::Sealed { .. }))), "dispatched after the with_work future was dropped");
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_final(pg.allowance_sum(&k).await, 4_000, 0);
}

// =================================================================================================
// (5) PRIOR TABLE
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_prior_table_after_every_failure_shape() {
    let hold = u("0.005");
    let unk = Prior::Undecided(Undecided::Unknown { bound: flat() });
    let failed_unknown = Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound: flat() }));
    let cases: Vec<(String, Result<CallCost, FailCost>, Prior)> = vec![
        ("ok stated".into(), Ok(CallCost::stated(u("0.004"))), Prior::Billed(u("0.004"))),
        ("ok free".into(), Ok(CallCost::free()), Prior::Billed(Usd::ZERO)),
        ("ok at_price".into(), Ok(CallCost::at_price(PRICE)), Prior::Billed(hold)),
        ("ok unknown".into(), Ok(CallCost::unknown()), unk),
        ("ok stated(ZERO)".into(), Ok(CallCost::stated(Usd::ZERO)), unk),
        ("err stated".into(), Err(FailCost::stated(u("0.003"))), Prior::Undecided(Undecided::Failed(ErrCost::Billed(u("0.003"))))),
        ("err unknown".into(), Err(FailCost::unknown()), failed_unknown),
        ("err stated(ZERO)".into(), Err(FailCost::stated(Usd::ZERO)), failed_unknown),
    ];
    let pg = Pg::new().await;
    let spend = pg.ambient();
    for (name, outcome, want) in cases {
        let key = test_key();
        let n = Arc::new(AtomicU32::new(0));
        let first = match outcome {
            Ok(c) => once_counted(&spend, key, PRICE, &n, move || eff_ok(c)).await,
            Err(c) => once_counted(&spend, key, PRICE, &n, move || Err(err(c))).await,
        };
        match (&outcome, first) {
            (Ok(_), Ok(Once::Sent(_))) | (Err(_), Err(PayError::Call { .. })) => {}
            (_, other) => panic!("{name}: unexpected first result ok={}", other.is_ok()),
        }
        pg.flush().await;
        let sk = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(sk.prior, want, "{name}");
        assert_eq!(n.load(Ordering::SeqCst), 1, "{name}: re-dispatched under the same key");
    }
    for proof in [REFUSED, NotActedOn::documented("another vendor", "its documented 4xx")] {
        let key = test_key();
        let n = Arc::new(AtomicU32::new(0));
        let r = once_counted(&spend, key, PRICE, &n, move || Err(err(FailCost::not_acted_on(proof)))).await;
        assert!(matches!(r, Err(PayError::Call { .. })));
        pg.flush().await;
        let sk = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        let Prior::Voided { retry_under } = sk.prior else { panic!("{proof:?}: {:?}", sk.prior) };
        let sk2 = skipped(once_counted(&spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(sk2.prior, Prior::Voided { retry_under });
        assert_ne!(retry_under, key);
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}

// =================================================================================================
// (6) LISTED, (7) OVERRUN
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_listed_is_never_confirmed_even_unclaimed() {
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let r = pay_rd(&spend, rd_ok(CallCost::at_price(PRICE))).await.unwrap();
    let _ = r;
    let s = pg.amb_sum().await;
    assert_final(s, 5_000, 5_000);
    assert!(!s.is_confirmed());
    // dropped caller with a listed price
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s2, st, g) = (spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        let _ = s2
            .pay(PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                g.notified().await;
                rd_ok(CallCost::at_price(PRICE))
            })
            .await;
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    h.abort();
    let _ = h.await;
    gate.notify_one();
    let s = pg.amb_sum().await;
    assert_final(s, 10_000, 10_000);
    assert!(!s.is_confirmed(), "unclaimed listed money read as confirmed: {s:?}");
    // plus a stated call: total adds
    let _ = pay_rd(&spend, rd_ok(CallCost::stated(u("0.004")))).await.unwrap();
    assert_final(pg.amb_sum().await, 14_000, 10_000);
    // listed + unknown open sum
    let _ = pay_rd(&spend, rd_ok(CallCost::unknown())).await.unwrap();
    match pg.amb_sum().await {
        s @ Sum::Open { floor, ceiling, listed, unknown_calls, .. } => {
            assert_eq!((listed, unknown_calls), (u("0.01"), 1), "{s:?}");
            assert_eq!(floor.at_least().micro_usd(), 14_000);
            assert_eq!(ceiling.at_most().micro_usd(), 19_000);
        }
        s => panic!("{s:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_overrun_is_booked_in_full_and_stops_the_meter() {
    let pg = Pg::new().await;
    let (k, allowance) = pg.allowance(Usd::dollars(1)).await;
    let wk = WorkKey::from(Uuid::new_v4());
    let ledger = pg.ledger.clone();
    let capped = allowance
        .with_work(&wk, |spend| async move {
            let r = spend.pay(PRICE, || async { rd_ok(CallCost::stated(u("0.02"))) }).await.unwrap();
            // the settle is the outbox's; "later reserve" means after it landed
            ledger.flush(Duration::from_secs(30)).await.unwrap();
            let second = spend.pay(PRICE, || async { rd_ok(CallCost::free()) }).await;
            (r.paid_ref, second.map(|_| ()))
        })
        .await
        .unwrap();
    let (pref, second) = capped.value;
    match second {
        Err(PayError::OutOfMoney(e)) => assert_eq!(e.limit, Limit::Overrun),
        other => panic!("{:?}", other.err().map(|e| e.paid_ref())),
    }
    pg.flush().await;
    assert_eq!(
        pg.ledger.cost_of(&[pref.id()]).await.unwrap().remove(0),
        Some(Charge::Stated(u("0.02")))
    );
    assert_eq!(pg.ledger.overrun(&wk).await.unwrap().unwrap().excess, u("0.015"));
    assert_final(pg.allowance_sum(&k).await, 20_000, 0);
    // ambient: Err stated above hold + listed above hold
    let spend = pg.ambient();
    let r = pay_rd(&spend, Err(err(FailCost::stated(u("0.02"))))).await;
    assert!(matches!(r, Err(PayError::Call { .. })));
    pg.flush().await;
    let t = pg.ledger.today(AnyPayer::from(pg.amb_payer)).await.unwrap();
    assert_eq!(t.ambient_overrun, u("0.015"));
    assert_final(pg.amb_sum().await, 20_000, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_concurrent_overruns_accumulate_exactly() {
    let pg = Pg::new().await;
    let (k, allowance) = pg.allowance(Usd::dollars(50)).await;
    let wk = WorkKey::from(Uuid::new_v4());
    let gate = Arc::new(tokio::sync::Barrier::new(10));
    let capped = allowance
        .with_work(&wk, |spend| async move {
            let mut hs = vec![];
            for _ in 0..10 {
                let (s, g) = (spend.clone(), gate.clone());
                hs.push(tokio::spawn(async move {
                    s.pay(PRICE, move || async move {
                        g.wait().await;
                        rd_ok(CallCost::stated(u("0.02")))
                    })
                    .await
                    .is_ok()
                }));
            }
            let mut okn = 0i64;
            for h in hs {
                okn += i64::from(h.await.unwrap());
            }
            okn
        })
        .await
        .unwrap();
    assert_eq!(capped.value, 10);
    pg.flush().await;
    assert_eq!(pg.ledger.overrun(&wk).await.unwrap().unwrap().excess.micro_usd(), 10 * 15_000);
    assert_final(pg.allowance_sum(&k).await, 10 * 20_000, 0);
}

/// Two in-flight calls each stating the largest representable cost. The counters are `numeric`, so
/// both bills are RECORDED: nothing may panic a task, wedge the outbox, or leave a row unsettled or a
/// cap unsealed. What no read can do is say the total as ONE `Usd`: a typed `AmountOutOfRange`, never
/// a clamped or wrapped figure, while `audit` (stored == recomputed) still says the books balance.
async fn pg_two_max(ambient: bool) {
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    let pg = Pg::new().await;
    let two_pays = |spend: Spend| async move {
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let mut hs = vec![];
        for _ in 0..2 {
            let (s, g) = (spend.clone(), gate.clone());
            hs.push(tokio::spawn(async move {
                s.pay(PRICE, move || async move {
                    g.wait().await;
                    rd_ok(CallCost::stated(max))
                })
                .await
                .map(|_| ())
            }));
        }
        for h in hs {
            assert!(h.await.is_ok(), "pay task panicked on a max cost");
        }
    };
    let day = pg.ledger.today(AnyPayer::from(pg.amb_payer)).await.unwrap().day;
    let (counted_of, spend_of, counter_table) = if ambient {
        two_pays(pg.ambient()).await;
        let p = AnyPayer::from(pg.amb_payer);
        (Scope::PayerDay { payer: p, day }, Scope::PayerDay { payer: p, day }, "payer_day")
    } else {
        let (k, a) = pg.allowance(max).await;
        let capped = a.with_work(&WorkKey::from(Uuid::new_v4()), two_pays).await.unwrap();
        // The seal committed and says the family's figure is unsayable; it is not retried for ever.
        assert!(
            matches!(&capped.cap_spent, Spent::Unread { fault } if *fault == LedgerFault::OutOfRange { table: "reservation" }),
            "{:?}",
            capped.cap_spent
        );
        (Scope::Allowance(k), Scope::Allowance(k), "allowance")
    };
    let flushed = pg.ledger.flush(Duration::from_secs(15)).await;
    assert!(flushed.is_ok(), "ambient={ambient}: settles or seals never drained after two max stated costs: {flushed:?}");
    let out_of_range = |table| ReadError::Ledger(LedgerFault::OutOfRange { table });
    assert_eq!(pg.ledger.admission(counted_of).await.map(|_| ()), Err(out_of_range(counter_table)), "ambient={ambient}");
    assert_eq!(pg.ledger.spend(spend_of).await.map(|_| ()), Err(out_of_range("reservation")), "ambient={ambient}");
    assert_eq!(pg.ledger.audit(counted_of).await, Ok(vec![]), "ambient={ambient}: stored == recomputed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_two_max_stated_costs_ambient() {
    pg_two_max(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_two_max_stated_costs_capped() {
    pg_two_max(false).await;
}

/// One max stated cost from one call, then a normal call: counters must still add correctly, past
/// i64::MAX, and what no read can say as one `Usd` is a typed error.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn pg_one_max_stated_cost_then_more_money() {
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    let pg = Pg::new().await;
    let spend = pg.ambient();
    let r = pay_rd(&spend, rd_ok(CallCost::stated(max))).await;
    assert!(r.is_ok());
    let flushed = pg.ledger.flush(Duration::from_secs(15)).await;
    assert!(flushed.is_ok(), "{flushed:?}");
    assert_final(pg.amb_sum().await, i64::MAX as u64, 0);
    let r2 = pay_rd(&spend, rd_ok(CallCost::stated(u("0.004")))).await;
    assert!(r2.is_ok(), "{:?}", r2.err().map(|e| e.paid_ref()));
    let flushed = pg.ledger.flush(Duration::from_secs(15)).await;
    assert!(flushed.is_ok(), "{flushed:?}");
    // i64::MAX + 4_000 micro-dollars: exact in the counters, unsayable as a Usd.
    let t = pg.ledger.today(AnyPayer::from(pg.amb_payer)).await;
    assert_eq!(t.map(|_| ()), Err(ReadError::Ledger(LedgerFault::OutOfRange { table: "reservation" })));
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
