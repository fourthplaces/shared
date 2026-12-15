//! C30: the lock matrix and E4, the interleavings that must never deadlock.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::engine::{Attempt, Engine, Weighed, NotSent, Reserve, ReserveError, SettleError};
use crate::errors::{CapError, LedgerFault, LifecycleError, NestError, SetupError};
use crate::ids::{AllowanceKey, Cap, IdemKey, ReservationId, WorkKey};
use crate::reads::{Abandon, Counted};

use super::super::fixture::Fixture;
use super::super::kit::*;
use super::{hold_rows, lock_sql};

/// A row a second connection can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Allowance,
    Root,
    Leaf,
    PayerDay,
    Reservation,
}

/// How a function takes a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    /// A counter lock (`FOR NO KEY UPDATE`).
    Nku,
    /// The nested open's check on its parent (`FOR SHARE`).
    Share,
    /// The `FOR KEY SHARE` an insert takes through a foreign key.
    KeyShare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Update,
    NoKeyUpdate,
    KeyShare,
}

impl Held {
    fn sql(self) -> &'static str {
        match self {
            Held::Update => "UPDATE",
            Held::NoKeyUpdate => "NO KEY UPDATE",
            Held::KeyShare => "KEY SHARE",
        }
    }

    /// Postgres's row-lock conflict table, for the modes the ledger uses.
    fn blocks(self, take: Take) -> bool {
        match self {
            Held::Update => true,
            Held::NoKeyUpdate => matches!(take, Take::Nku | Take::Share),
            Held::KeyShare => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Call {
    Reserve,
    SettleStated,
    SettleUnknown,
    SettleFinal,
    VoidOwn,
    VoidOther,
    Tombstone,
    Sweep,
    OpenCap,
    OpenNested,
    Seal,
    Reads,
}

const CALLS: [Call; 12] = [
    Call::Reserve,
    Call::SettleStated,
    Call::SettleUnknown,
    Call::SettleFinal,
    Call::VoidOwn,
    Call::VoidOther,
    Call::Tombstone,
    Call::Sweep,
    Call::OpenCap,
    Call::OpenNested,
    Call::Seal,
    Call::Reads,
];

const ROWS: [Row; 5] = [
    Row::Allowance,
    Row::Root,
    Row::Leaf,
    Row::PayerDay,
    Row::Reservation,
];

/// The Lock order table of the detail doc, as data: what each function takes. A tombstone and the
/// opens take no counter lock, only the foreign-key `FOR KEY SHARE` of their insert; the nested open
/// adds `FOR SHARE` on its parent (the root, in this rig).
fn takes(c: Call) -> &'static [(Row, Take)] {
    use Row::*;
    use Take::*;
    match c {
        Call::Reserve => &[(Allowance, Nku), (Root, Nku), (Leaf, Nku), (PayerDay, Nku)],
        Call::SettleStated | Call::VoidOwn => &[
            (Allowance, Nku),
            (Root, Nku),
            (Leaf, Nku),
            (PayerDay, Nku),
            (Reservation, Nku),
        ],
        Call::SettleUnknown => &[(Reservation, Nku)],
        Call::Sweep => &[],
        Call::SettleFinal | Call::VoidOther | Call::Reads => &[],
        Call::Tombstone => &[(Allowance, KeyShare), (Leaf, KeyShare)],
        Call::OpenCap => &[(Allowance, KeyShare)],
        Call::OpenNested => &[(Root, Share), (Allowance, KeyShare)],
        Call::Seal => &[(Root, Nku), (Leaf, Nku)],
    }
}

/// The order a function takes its counter locks in, where it takes several.
fn order(c: Call) -> &'static [Row] {
    match c {
        Call::Reserve => &[Row::Allowance, Row::Root, Row::Leaf, Row::PayerDay],
        Call::SettleStated | Call::VoidOwn => &[
            Row::Allowance,
            Row::Root,
            Row::Leaf,
            Row::PayerDay,
            Row::Reservation,
        ],
        Call::Seal => &[Row::Root, Row::Leaf],
        _ => &[],
    }
}

struct Rig {
    unit: super::super::fixture::Unit,
    open: Res,
    tombstone: ReservationId,
    attempt: Attempt,
    other: Attempt,
    key: WorkKey,
}

async fn rig(fx: &Fixture, call: Call) -> Rig {
    // A nested leaf under a root under a limited payer so Row::PayerDay exercises budget.payer_day.
    let payer = fx.capped_payer(crate::ids::DayCap::Limited(usd(10_000_000))).await;
    let unit = fx.unit_for(payer, usd(1_000_000), usd(500_000)).await;
    let open = admit(fx, &unit.route(), 100).await;
    if matches!(call, Call::SettleFinal) {
        settle(fx, &open, stated(10)).await.must();
    }
    if matches!(call, Call::Sweep) {
        fx.clock.advance(Duration::from_secs(7_200));
    }
    Rig {
        unit,
        open,
        tombstone: new_key(),
        attempt: Attempt::new(),
        other: Attempt::new(),
        key: WorkKey::from(Uuid::new_v4()),
    }
}

fn target(r: &Rig, row: Row) -> (&'static str, &'static str, Uuid) {
    match row {
        Row::Allowance => ("allowance", "allowance", r.unit.aid.uuid()),
        Row::Root => ("meter", "meter", r.unit.root.uuid()),
        Row::Leaf => ("meter", "meter", r.unit.leaf.uuid()),
        Row::PayerDay => ("payer_day", "payer", r.unit.payer.uuid()),
        Row::Reservation => ("reservation", "id", r.open.id.uuid()),
    }
}

type Done<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;

/// The call, as a future that says whether it did what the rig expects once it is let through.
fn run<'a>(fx: &'a Fixture, r: &'a Rig, call: Call, sweep_closed: u64) -> Done<'a> {
    let route = r.unit.route();
    fn said<T: std::fmt::Debug, E: std::fmt::Debug>(
        got: Result<T, E>,
        want: impl FnOnce(&T) -> bool,
    ) -> Result<(), String> {
        match got {
            Ok(v) if want(&v) => Ok(()),
            other => Err(format!("{other:?}")),
        }
    }
    Box::pin(async move {
        match call {
            Call::Reserve => said(
                fx.engine
                    .reserve(new_key(), hold(10), &route, &Attempt::new(), Weighed::AtTheLimit, None)
                    .await,
                |v| matches!(v, Reserve::Admitted(_)),
            ),
            Call::SettleStated => said(settle(fx, &r.open, stated(40)).await, |s| {
                matches!(s, crate::engine::Settlement::Closed { .. })
            }),
            Call::SettleUnknown => said(settle(fx, &r.open, unknown(None)).await, |s| {
                matches!(s, crate::engine::Settlement::Closed { .. })
            }),
            Call::SettleFinal => said(settle(fx, &r.open, stated(10)).await, |s| {
                matches!(s, crate::engine::Settlement::AlreadyClosed { .. })
            }),
            Call::VoidOwn => said(
                fx.engine
                    .void(r.open.id, r.open.hold, &route, r.open.proof())
                    .await,
                |v| matches!(v, crate::engine::Voided::Released { .. }),
            ),
            Call::VoidOther => said(
                fx.engine
                    .void(
                        r.open.id,
                        r.open.hold,
                        &route,
                        NotSent::by_attempt(&r.other),
                    )
                    .await,
                |v| matches!(v, crate::engine::Voided::NotYours),
            ),
            Call::Tombstone => said(
                fx.engine
                    .void(
                        r.tombstone,
                        hold(7),
                        &route,
                        NotSent::by_attempt(&r.attempt),
                    )
                    .await,
                |v| matches!(v, crate::engine::Voided::Tombstoned),
            ),
            Call::Sweep => said(
                fx.ledger
                    .close_abandoned(
                        Abandon::Caps(&[r.unit.key]),
                        Duration::from_secs(3_600),
                        nz(10),
                    )
                    .await,
                |s| s.closed == sweep_closed,
            ),
            Call::OpenCap => said(fx.engine.open_cap(r.unit.aid, &r.key).await, |_| true),
            Call::OpenNested => said(fx.engine.open_nested(r.unit.root, usd(10), None).await, |_| true),
            Call::Seal => said(fx.engine.seal(r.unit.root).await, |_| true),
            Call::Reads => {
                let spend = fx.ledger.spend_at(Counted::Meter(r.unit.root)).await;
                let counted = fx.ledger.admission_at(Counted::Allowance(r.unit.aid)).await;
                match (spend, counted) {
                    (Ok(_), Ok(_)) => Ok(()),
                    other => Err(format!("{other:?}")),
                }
            }
        }
    })
}

/// True when someone holds the row (a `NOWAIT` lock attempt is refused with 55P03).
async fn locked(fx: &Fixture, r: &Rig, row: Row) -> bool {
    let (table, key, id) = target(r, row);
    let sql = format!("{} NOWAIT", lock_sql(table, key, "NO KEY UPDATE"));
    match sqlx::query(&sql).bind(id).fetch_all(&fx.pg().pool).await {
        Ok(_) => false,
        Err(sqlx::Error::Database(d)) if d.code().as_deref() == Some("55P03") => true,
        Err(e) => panic!("probing {row:?}: {e}"),
    }
}

async fn matrix(fx: &Fixture) {
    for call in CALLS {
        for row in ROWS {
            for held in [Held::Update, Held::NoKeyUpdate, Held::KeyShare] {
                let what = format!("{call:?} with {row:?} held {}", held.sql());
                let expect_block = takes(call)
                    .iter()
                    .any(|(r, take)| *r == row && held.blocks(*take));
                let rig = rig(fx, call).await;
                let (table, key, id) = target(&rig, row);
                let tx = hold_rows(fx, &lock_sql(table, key, held.sql()), id).await;
                let sweep_closed = if row == Row::Reservation && held.blocks(Take::Nku) {
                    0
                } else {
                    1
                };
                let mut f = run(fx, &rig, call, sweep_closed);
                let first = tokio::time::timeout(Duration::from_millis(200), &mut f).await;
                match (first, expect_block) {
                    (Ok(done), false) => done.must_with(&what),
                    (Err(_), true) => {
                        // Where the function takes several counter locks in a row, it is parked on
                        // the held one: everything before it in the order is already locked by
                        // the function, everything after it is not yet.
                        if let Some(at) = order(call).iter().position(|r| *r == row) {
                            for (i, earlier_or_later) in order(call).iter().enumerate() {
                                if i != at {
                                    assert_eq!(
                                        locked(fx, &rig, *earlier_or_later).await,
                                        i < at,
                                        "{what}: lock order, row {earlier_or_later:?}"
                                    );
                                }
                            }
                        }
                        tx.rollback().await.must();
                        within(&what, f).await.must_with(&what);
                        continue;
                    }
                    (Ok(_), true) => panic!("{what}: must wait for the row, it did not"),
                    (Err(_), false) => panic!("{what}: must not wait for the row, it did"),
                }
                tx.rollback().await.must();
            }
        }
    }
    fx.flush().await;
}

trait Fault {
    fn fault(&self) -> Option<&LedgerFault>;
}

impl Fault for ReserveError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            ReserveError::Ledger(f) => Some(f),
            ReserveError::Misuse(_) => None,
        }
    }
}
impl Fault for SettleError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            SettleError::Ledger(f) => Some(f),
            _ => None,
        }
    }
}
impl Fault for SetupError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            SetupError::Ledger(f) => Some(f),
            _ => None,
        }
    }
}
impl Fault for CapError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            CapError::Ledger(f) => Some(f),
            _ => None,
        }
    }
}
impl Fault for NestError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            NestError::Ledger(f) => Some(f),
            _ => None,
        }
    }
}
impl Fault for LifecycleError {
    fn fault(&self) -> Option<&LedgerFault> {
        match self {
            LifecycleError::Ledger(f) => Some(f),
            LifecycleError::CapNotOpen(_) | LifecycleError::NamedWork(_) => None,
        }
    }
}
impl Fault for LedgerFault {
    fn fault(&self) -> Option<&LedgerFault> {
        Some(self)
    }
}

/// Counts a deadlock (SQLSTATE 40P01) and hands the success back.
fn watch<T, E: Fault>(r: Result<T, E>, deadlocks: &AtomicU32) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            if matches!(e.fault(), Some(LedgerFault::Bug { sqlstate: crate::errors::Sqlstate::Code(c), .. }) if c == b"40P01") {
                deadlocks.fetch_add(1, Ordering::SeqCst);
            }
            None
        }
    }
}

#[derive(Clone)]
struct Lane {
    akey: AllowanceKey,
    aid: crate::ids::AllowanceId,
    root: crate::ids::MeterId,
    leaf: crate::ids::MeterId,
    other: crate::ids::MeterId,
    key: WorkKey,
    other_key: WorkKey,
}

/// A small deterministic generator: the interleaving is random, the run is repeatable.
fn next(seed: &mut u64) -> u16 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    u16::try_from(*seed >> 48).unwrap_or(0)
}

async fn reserve_settle(
    engine: &Arc<dyn Engine>,
    route: crate::engine::Route,
    seed: &mut u64,
    deadlocks: &AtomicU32,
    finish: Finish,
) {
    let attempt = Attempt::new();
    let id = new_key();
    let h = hold(10 + i64::from(next(seed) % 50));
    let reserved = engine
        .reserve(id, h, &route, &attempt, Weighed::AtTheLimit, None)
        .await;
    let Some(Reserve::Admitted(a)) = watch(reserved, deadlocks) else {
        return;
    };
    match finish {
        Finish::Settle => {
            let actual = if next(seed) % 3 == 0 {
                unknown(None)
            } else {
                stated(5 + i64::from(next(seed) % 20))
            };
            watch(engine.settle(&a.ticket, actual).await, deadlocks);
        }
        Finish::Void => {
            watch(
                engine
                    .void(id, h, &route, NotSent::by_attempt(&attempt))
                    .await,
                deadlocks,
            );
        }
        Finish::Leave => {}
    }
}

#[derive(Clone, Copy)]
enum Finish {
    Settle,
    Void,
    Leave,
}

fn floor(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

pub(in super::super) async fn c30(fx: &Fixture) {
    // THE LOCK MATRIX: a second connection holds each of allowance, root meter, nested meter,
    // payer_day and the reservation row in turn (FOR UPDATE, FOR NO KEY UPDATE, FOR KEY SHARE) and
    // the check says exactly which functions wait, against the Lock order table of the detail doc.
    matrix(fx).await;

    // E4: random interleavings of reserve, settle, void, grant, open, seal, nested opens, sweeps
    // and seals across several payers, allowances and attempts never meet a deadlock (40P01). A
    // ticker ages the open holds so the sweeps have something to close.
    let mut lanes = Vec::new();
    for _ in 0..3 {
        let u = fx.unit(usd(1_000_000), usd(500_000)).await;
        let (other_key, other) = fx.another_attempt(&u).await;
        lanes.push(Lane {
            akey: u.akey,
            aid: u.aid,
            root: u.root,
            leaf: u.leaf,
            other,
            key: u.key,
            other_key,
        });
    }
    let deadlocks = Arc::new(AtomicU32::new(0));
    let clock = fx.clock.clone();
    let ticker = tokio::spawn(async move {
        loop {
            clock.advance(Duration::from_secs(1));
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let mut tasks = Vec::new();
    for t in 0..12u64 {
        let (engine, ledger, lanes, deadlocks) = (
            fx.engine(),
            fx.ledger.clone(),
            lanes.clone(),
            deadlocks.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let mut seed = t * 7919 + 13;
            for step in 0..25 {
                let lane = lanes.get(usize::from(next(&mut seed)) % 3).cloned().must();
                let route = crate::engine::Route::Cap(lane.leaf);
                let other_route = crate::engine::Route::Cap(lane.other);
                match next(&mut seed) % 9 {
                    0 => {
                        reserve_settle(&engine, route, &mut seed, &deadlocks, Finish::Settle).await
                    }
                    1 => {
                        reserve_settle(&engine, other_route, &mut seed, &deadlocks, Finish::Settle)
                            .await
                    }
                    2 => reserve_settle(&engine, route, &mut seed, &deadlocks, Finish::Void).await,
                    3 => {
                        let key = IdemKey::from_test_name(&format!("e4-{t}-{step}"));
                        watch(
                            ledger.grant(&lane.akey, Cap::new(usd(1)).must(), key).await,
                            &deadlocks,
                        );
                    }
                    4 => {
                        // a nested open, and a call through the new cap
                        if let Some(child) =
                            watch(engine.open_nested(lane.root, usd(1_000), None).await, &deadlocks)
                        {
                            reserve_settle(
                                &engine,
                                crate::engine::Route::Cap(child),
                                &mut seed,
                                &deadlocks,
                                Finish::Settle,
                            )
                            .await;
                        }
                    }
                    5 => {
                        // a fresh attempt: open, spend, seal
                        let key = WorkKey::from(Uuid::new_v4());
                        if let Some(m) = watch(engine.open_cap(lane.aid, &key).await, &deadlocks) {
                            reserve_settle(
                                &engine,
                                crate::engine::Route::Cap(m),
                                &mut seed,
                                &deadlocks,
                                Finish::Settle,
                            )
                            .await;
                            watch(engine.seal(m).await, &deadlocks);
                        }
                    }
                    6 => {
                        // a crashed attempt: a hold left open, then the app's sweep seals it
                        let key = WorkKey::from(Uuid::new_v4());
                        if let Some(m) = watch(engine.open_cap(lane.aid, &key).await, &deadlocks) {
                            reserve_settle(
                                &engine,
                                crate::engine::Route::Cap(m),
                                &mut seed,
                                &deadlocks,
                                Finish::Leave,
                            )
                            .await;
                            watch(ledger.seal_swept(&key).await, &deadlocks);
                        }
                    }
                    7 => {
                        // a whole family sealed while its leaf is being called
                        let key = WorkKey::from(Uuid::new_v4());
                        if let Some(m) = watch(engine.open_cap(lane.aid, &key).await, &deadlocks) {
                            if let Some(child) =
                                watch(engine.open_nested(m, usd(500), None).await, &deadlocks)
                            {
                                reserve_settle(
                                    &engine,
                                    crate::engine::Route::Cap(child),
                                    &mut seed,
                                    &deadlocks,
                                    Finish::Settle,
                                )
                                .await;
                            }
                            watch(engine.seal(m).await, &deadlocks);
                        }
                    }
                    _ => {
                        watch(
                            ledger
                                .close_abandoned(
                                    Abandon::Caps(&[lane.key, lane.other_key]),
                                    floor(1),
                                    nz(5),
                                )
                                .await,
                            &deadlocks,
                        );
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await.must();
    }
    ticker.abort();
    assert_eq!(
        deadlocks.load(Ordering::SeqCst),
        0,
        "no interleaving may deadlock (40P01)"
    );
}
