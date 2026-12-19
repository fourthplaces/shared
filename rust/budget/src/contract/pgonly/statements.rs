//! C27, C29, C48: the shape of the statements. The opening is one statement, a cap's open is one
//! insert, the seal is one transaction; nothing is partial when one fails and nothing is per paid
//! call.

use std::time::Duration;

use sqlx::Row;
use uuid::Uuid;

use crate::cap::{CapLedger, Spent};
use crate::engine::{Engine, Route};
use crate::errors::{AllowanceError, CapError, LedgerFault, NestError};
use crate::fakes::{Op, Script};
use crate::ids::{AllowanceKey, AnyPayer, DayCap, MeterId, SealReason, WorkKey};
use crate::reads::Scope;

use super::super::fixture::Fixture;
use super::super::kit::*;
use super::super::spans::SpanLog;

/// Refuses on demand, at the statement or at COMMIT, so a check can watch what a failure leaves.
const REFUSE: &str = "CREATE FUNCTION budget.suite_refuse() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN RAISE EXCEPTION 'suite: refused'; END $$";

/// Logs which client statement inserted each row: two inserts by ONE statement log the same text.
const SPY: &str = "
    CREATE TABLE public.spy (tbl text NOT NULL, q text NOT NULL);
    CREATE FUNCTION public.spy_fn() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN INSERT INTO public.spy VALUES (TG_TABLE_NAME, current_query()); RETURN NULL; END $$;
    CREATE TRIGGER spy AFTER INSERT ON budget.allowance FOR EACH ROW EXECUTE FUNCTION public.spy_fn();
    CREATE TRIGGER spy AFTER INSERT ON budget.grant FOR EACH ROW EXECUTE FUNCTION public.spy_fn();
    CREATE TRIGGER spy AFTER INSERT ON budget.meter FOR EACH ROW EXECUTE FUNCTION public.spy_fn();";

/// Waits until every connection is back in the pool. `fetch_one` stops at the first row, so a
/// statement is logged only when its connection later drains the rest of the reply; counting before
/// that drain would bill a statement to whichever window happens to be open when it lands.
pub(in crate::contract) async fn quiet(fx: &Fixture) {
    within("the pool to settle", async {
        let pool = &fx.pg().pool;
        while usize::try_from(pool.size()).must() != pool.num_idle() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
}

/// A `tracing` callsite another test thread registered before this log existed can be cached as
/// "nobody listens", and then no statement is ever logged here. A statement count of ZERO is
/// therefore never a ledger fact (every call below runs at least one), so the log proves it can
/// hear a statement before any count is believed: run a canary, and re-arm the interest cache
/// until the canary is heard.
pub(in crate::contract) async fn arm(fx: &Fixture, log: &SpanLog) {
    for _ in 0..200 {
        quiet(fx).await;
        log.reset_statements();
        sqlx::query("SELECT 1")
            .fetch_one(&fx.pg().pool)
            .await
            .must_with("canary statement");
        quiet(fx).await;
        if log.statements() > 0 {
            return;
        }
        tracing::callsite::rebuild_interest_cache();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the statement log never heard a canary statement");
}

pub(in crate::contract) async fn mark(fx: &Fixture, log: &SpanLog) {
    quiet(fx).await;
    log.reset_statements();
}

pub(in crate::contract) async fn statements(fx: &Fixture, log: &SpanLog) -> u64 {
    quiet(fx).await;
    log.statements()
}

async fn exec(fx: &Fixture, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(&fx.pg().pool)
        .await
        .must_with(sql);
}

async fn count_of(fx: &Fixture, sql: &str, id: Uuid) -> i64 {
    sqlx::query(sql)
        .bind(id)
        .fetch_one(&fx.pg().pool)
        .await
        .must()
        .get(0)
}

/// `(allowance rows, grant rows)` of one allowance.
async fn opened(fx: &Fixture, a: AllowanceKey) -> (i64, i64) {
    let id = a.allowance().uuid();
    (
        count_of(
            fx,
            "SELECT count(*) FROM budget.allowance WHERE allowance = $1",
            id,
        )
        .await,
        count_of(
            fx,
            "SELECT count(*) FROM budget.grant WHERE allowance = $1",
            id,
        )
        .await,
    )
}

async fn meter_state(fx: &Fixture, m: MeterId) -> (String, Option<String>) {
    let row = sqlx::query("SELECT state, sealed_reason FROM budget.meter WHERE meter = $1")
        .bind(m)
        .fetch_one(&fx.pg().pool)
        .await
        .must();
    (row.get(0), row.get(1))
}

async fn assert_open(fx: &Fixture, ms: &[MeterId], what: &str) {
    for m in ms {
        assert_eq!(
            meter_state(fx, *m).await,
            ("open".to_owned(), None),
            "{what}: {m:?} is untouched"
        );
    }
}

/// Every pub function of the Postgres half, signature only (up to its `{` or `;`).
fn public_signatures() -> Vec<String> {
    let sources = [
        include_str!("../../pg/mod.rs"),
        include_str!("../../pg/admin_impl.rs"),
        include_str!("../../pg/caps.rs"),
        include_str!("../../pg/engine.rs"),
        include_str!("../../pg/fault.rs"),
        include_str!("../../pg/reads.rs"),
        include_str!("../../pg/sweeps.rs"),
        include_str!("../../pg/wallet.rs"),
    ];
    let mut out = Vec::new();
    for src in sources {
        for marker in ["pub fn ", "pub async fn "] {
            for (at, _) in src.match_indices(marker) {
                let rest = src.get(at..).must();
                let end = rest.find(['{', ';']).unwrap_or(rest.len());
                out.push(rest.get(..end).must().to_owned());
            }
        }
    }
    out
}

pub(in super::super) async fn c27(fx: &Fixture) {
    let ledger = fx.pg().ledger.clone();
    exec(fx, REFUSE).await;

    // a failed `allowance` leaves no allowance without its opening grant: the grant insert is
    // refused INSIDE the statement, and the allowance row it came with must not survive.
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    exec(
        fx,
        "CREATE TRIGGER refuse BEFORE INSERT ON budget.grant FOR EACH ROW EXECUTE FUNCTION budget.suite_refuse()",
    )
    .await;
    let e = ledger.allowance(payer, &akey, usd(100)).await.must_err();
    assert!(
        matches!(e, AllowanceError::Ledger(LedgerFault::Bug { .. })),
        "{e:?}"
    );
    assert_eq!(
        opened(fx, akey).await,
        (0, 0),
        "no allowance without its grant"
    );
    exec(fx, "DROP TRIGGER refuse ON budget.grant").await;
    ledger.allowance(payer, &akey, usd(100)).await.must();
    assert_eq!(opened(fx, akey).await, (1, 1));

    // a NumbersChanged leaves nothing partial: no second grant, no second allowance
    let e = ledger.allowance(payer, &akey, usd(7)).await.must_err();
    assert!(matches!(e, AllowanceError::NumbersChanged { .. }), "{e:?}");
    assert_eq!(opened(fx, akey).await, (1, 1));

    // the closure runs BETWEEN the cap's open and its seal: when it runs the key's meter is open and
    // committed (another connection sees it), and nothing is held on its behalf; afterwards it is
    // sealed.
    let alw = ledger.allowance(payer, &akey, usd(100)).await.must();
    let key = WorkKey::from(Uuid::new_v4());
    let pool = fx.pg().pool.clone();
    let seen = alw
        .with_work(&key, move |_spend| async move {
            let row = sqlx::query("SELECT state FROM budget.meter WHERE meter = $1")
                .bind(key.meter())
                .fetch_optional(&pool)
                .await;
            row.map(|r| r.map(|r| r.get::<String, _>(0)))
        })
        .await
        .must();
    assert_eq!(seen.value.must(), Some("open".to_owned()));
    assert!(matches!(seen.cap_spent, Spent::Sealed(_)));
    assert_eq!(
        meter_state(fx, key.meter()).await,
        ("sealed".to_owned(), Some("finished".to_owned()))
    );

    // a dropped `with_work` future seals nothing: the key stays open for the app's sweep
    let key = WorkKey::from(Uuid::new_v4());
    let dropped = tokio::time::timeout(
        Duration::from_millis(150),
        alw.with_work(&key, |_spend| std::future::pending::<()>()),
    )
    .await;
    assert!(dropped.is_err());
    assert_open(fx, &[key.meter()], "a dropped closure").await;
    assert_eq!(
        ledger
            .allowance(payer, &akey, usd(100))
            .await
            .must()
            .with_work(&key, |_s| async {})
            .await
            .must_err(),
        CapError::KeyInUse
    );

    // a dropped SEAL leaves no half-sealed family: the seal is parked on the nested cap's row
    // (it already holds the root's), the future is dropped, and its transaction rolls back.
    let u = fx.unit(usd(1_000), usd(100)).await;
    let tx = super::hold_rows(
        fx,
        "SELECT 1 FROM budget.meter WHERE meter = $1 FOR NO KEY UPDATE",
        u.leaf.uuid(),
    )
    .await;
    let parked = tokio::time::timeout(Duration::from_millis(200), fx.engine.seal(u.root)).await;
    assert!(parked.is_err(), "the seal waits for the nested cap's row");
    tx.rollback().await.must();
    within("the dropped seal's rollback", async {
        loop {
            if meter_state(fx, u.root).await.0 == "open" {
                let free: Result<_, sqlx::Error> = sqlx::query(
                    "SELECT 1 FROM budget.meter WHERE meter = $1 FOR NO KEY UPDATE NOWAIT",
                )
                .bind(u.root)
                .fetch_all(&fx.pg().pool)
                .await;
                if free.is_ok() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_open(fx, &[u.root, u.leaf], "a dropped seal").await;

    // a failed COMMIT of a seal leaves nothing partial: a deferred trigger refuses at COMMIT, after
    // the family was locked, sealed and read.
    exec(
        fx,
        "CREATE CONSTRAINT TRIGGER refuse AFTER UPDATE ON budget.meter DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW EXECUTE FUNCTION budget.suite_refuse()",
    )
    .await;
    let e = fx.engine.seal(u.root).await.must_err();
    assert!(matches!(e, LedgerFault::Bug { .. }), "{e:?}");
    assert_open(fx, &[u.root, u.leaf], "a failed COMMIT").await;
    // ... and through `with_work`: the closure's work stands, the figure is Unread, the key stays
    // open. The refusal is a Bug fault, so the seal is neither queued to the outbox nor retried
    // ((21)), and the meter stays open for the app's sweep even after the fault is gone.
    let key = WorkKey::from(Uuid::new_v4());
    let capped = alw.with_work(&key, |_spend| async { 1 }).await.must();
    assert_eq!(capped.value, 1);
    assert!(
        matches!(
            capped.cap_spent,
            Spent::Unread {
                fault: LedgerFault::Bug { .. }
            }
        ),
        "{:?}",
        capped.cap_spent
    );
    assert_eq!(
        fx.hub.pending().seals,
        0,
        "a bug-faulted seal must not be queued to the outbox"
    );
    assert_open(fx, &[key.meter()], "a failed COMMIT through with_work").await;
    exec(fx, "DROP TRIGGER refuse ON budget.meter").await;
    fx.flush().await;
    assert_open(fx, &[key.meter()], "a bug-faulted seal is not retried").await;
    fx.engine.seal(u.root).await.must();
    assert_eq!(
        meter_state(fx, u.leaf).await,
        ("sealed".to_owned(), Some("finished".to_owned()))
    );

    // the crate-private functions are not reachable from outside (tests/ui does the compile-fail
    // half); here: the PUBLIC signatures of the Postgres half that take a caller's connection or transaction are exactly the verbs
    // whose whole point is to share the caller's transaction (wallet design section 12, question 1). Any other public verb that does
    // is a new place a caller's transaction reaches into budget's tables, so it fails here until it is named below.
    // Step 0014 adds `set_closed_work_hold_in`, used by the planning payment settle path to adjust a closed turn's wallet hold
    // in the caller's transaction.
    let sigs = public_signatures();
    assert!(!sigs.is_empty());
    let mut naming: Vec<String> = sigs
        .iter()
        .filter(|sig| sig.contains("PgConnection") || sig.contains("Transaction"))
        .map(|sig| {
            let after = sig.split("fn ").nth(1).must();
            after.split('(').next().must().trim().to_owned()
        })
        .collect();
    naming.sort();
    assert_eq!(
        naming,
        ["ensure_wallet_in", "set_aside_in", "set_closed_work_hold_in", "top_up_in"],
        "the public operations taking a caller's connection or transaction are not the authorized set"
    );
}

pub(in super::super) async fn c29(fx: &Fixture) {
    // reserve, settle and void are exactly ONE statement each; spend_each is one for N keys; a cap's
    // open is one; a nested open is one on the happy path and two on a miss; the seal is one
    // transaction whose cost depends on the family's depth and never on its paid calls.
    let log = SpanLog::default();
    let guard = log.install();
    arm(fx, &log).await;
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    let route = u.route();
    mark(fx, &log).await;
    let r = admit(fx, &route, 100).await;
    assert_eq!(statements(fx, &log).await, 1, "reserve is one statement");
    mark(fx, &log).await;
    settle(fx, &r, stated(50)).await.must();
    assert_eq!(statements(fx, &log).await, 1, "settle is one statement");
    let r2 = admit(fx, &route, 100).await;
    mark(fx, &log).await;
    fx.engine
        .void(r2.id, r2.hold, &route, r2.proof())
        .await
        .must();
    assert_eq!(statements(fx, &log).await, 1, "void is one statement");
    // the start check is a read of the same decision: one statement, whatever the answer.
    for micro in [1, 5_000_000] {
        mark(fx, &log).await;
        fx.engine.room_for(hold(micro), &route).await.must();
        assert_eq!(
            statements(fx, &log).await,
            1,
            "room_for is one statement, on room and on a refusal"
        );
    }
    let ids: Vec<WorkKey> = (0..10).map(|_| WorkKey::from(Uuid::new_v4())).collect();
    mark(fx, &log).await;
    fx.ledger.spend_each(&ids).await.must();
    assert_eq!(
        statements(fx, &log).await,
        1,
        "spend_each is one statement for N keys"
    );

    // the opening: the one INSERT .. SELECT, after the one read that says the payer is capped; a
    // replay adds the one read that compares it (C48 shows the insert is a single statement).
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    mark(fx, &log).await;
    let alw = fx
        .pg()
        .ledger
        .allowance(payer, &akey, usd(500))
        .await
        .must();
    let first = statements(fx, &log).await;
    mark(fx, &log).await;
    fx.pg()
        .ledger
        .allowance(payer, &akey, usd(500))
        .await
        .must();
    let replay = statements(fx, &log).await;
    assert_eq!(
        (first, replay),
        (2, 3),
        "allowance: payer read + one insert; a replay reads once more"
    );

    // a cap's open
    let key = WorkKey::from(Uuid::new_v4());
    mark(fx, &log).await;
    let root = fx.engine.open_cap(akey.allowance(), &key).await.must();
    assert_eq!(
        statements(fx, &log).await,
        1,
        "open_cap is exactly one statement"
    );
    mark(fx, &log).await;
    assert_eq!(
        fx.engine.open_cap(akey.allowance(), &key).await.must_err(),
        CapError::KeyInUse
    );
    assert_eq!(
        statements(fx, &log).await,
        2,
        "a refused open reads once to say why"
    );

    // a nested open
    mark(fx, &log).await;
    let nested = fx.engine.open_nested(root, usd(10), None).await.must();
    assert_eq!(
        statements(fx, &log).await,
        1,
        "a nested open is one statement"
    );
    mark(fx, &log).await;
    let e = fx.engine.open_nested(root, usd(5_000), None).await.must_err();
    assert!(matches!(e, NestError::ExceedsParent { .. }), "{e:?}");
    assert_eq!(
        statements(fx, &log).await,
        2,
        "a nested open that misses reads once to say why"
    );

    // the seal: one transaction. Its statements: the root's lock, one children read per level (the
    // last empty), the update, ONE family read, plus whatever BEGIN and COMMIT cost the logger
    // (measured on an empty transaction).
    mark(fx, &log).await;
    let empty = fx.pg().pool.begin().await.must();
    empty.commit().await.must();
    let framing = statements(fx, &log).await;
    let seal_cost = |meter: MeterId| {
        let log = log.clone();
        async move {
            mark(fx, &log).await;
            fx.engine.seal(meter).await.must();
            statements(fx, &log).await
        }
    };
    let plain = fx.another_attempt(&u).await.1;
    let bare = seal_cost(plain).await;
    assert_eq!(
        bare,
        framing + 4,
        "lock root, children (none), update, ONE read"
    );
    let busy = fx.another_attempt(&u).await.1;
    for _ in 0..5 {
        let r = admit(fx, &Route::Cap(busy), 10).await;
        settle(fx, &r, stated(5)).await.must();
    }
    assert_eq!(seal_cost(busy).await, bare, "nothing per paid call");
    assert_eq!(
        seal_cost(busy).await,
        bare,
        "an idempotent re-seal costs the same"
    );
    assert_eq!(
        seal_cost(root).await,
        bare + 1,
        "a nested cap adds one children read per level, not one per call"
    );

    // audit reads existence, stored counters, and recomputed sums in ONE statement per scope so
    // concurrent writes never produce a torn snapshot and false drift.
    let today = fx.ledger.today(AnyPayer::from(payer)).await.must().day;
    for scope in [
        Scope::Allowance(akey),
        Scope::Cap(key),
        Scope::PayerDay { payer: AnyPayer::from(payer), day: today },
    ] {
        mark(fx, &log).await;
        assert!(fx.ledger.audit(scope).await.must().is_empty(), "audit {scope:?}");
        assert_eq!(statements(fx, &log).await, 1, "audit {scope:?} is one statement");
    }
    let unknown_payer = crate::ids::Payer::from_test_uuid(Uuid::new_v4());
    for missing_scope in [
        Scope::Allowance(crate::fakes::test_allowance_key()),
        Scope::Cap(WorkKey::from(Uuid::new_v4())),
        Scope::PayerDay { payer: AnyPayer::from(unknown_payer), day: today },
    ] {
        mark(fx, &log).await;
        assert!(fx.ledger.audit(missing_scope).await.is_err(), "missing {missing_scope:?}");
        assert_eq!(statements(fx, &log).await, 1, "missing audit {missing_scope:?} is one statement");
    }

    let _ = (alw, nested);
    drop(guard);
}

pub(in super::super) async fn c48(fx: &Fixture) {
    // The opening statements. A spy trigger logs the client statement behind every insert.
    exec(fx, SPY).await;
    let ledger = fx.pg().ledger.clone();
    let spied = || async {
        let rows = sqlx::query("SELECT tbl, q FROM public.spy ORDER BY tbl, q")
            .fetch_all(&fx.pg().pool)
            .await
            .must();
        rows.iter()
            .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
            .collect::<Vec<_>>()
    };

    // `allowance`'s insert and its opening grant are ONE statement
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    ledger.allowance(payer, &akey, usd(100)).await.must();
    let rows = spied().await;
    let [(t1, q1), (t2, q2)] = rows.as_slice() else {
        panic!("a first allowance inserts exactly an allowance and a grant: {rows:?}");
    };
    assert_eq!((t1.as_str(), t2.as_str()), ("allowance", "grant"));
    assert_eq!(q1, q2, "both inserts came from one client statement");
    assert!(q1.contains("INSERT INTO budget.allowance") && q1.contains("INSERT INTO budget.grant"));
    assert_eq!(opened(fx, akey).await, (1, 1));

    // a NumbersChanged leaves no new row
    let e = ledger.allowance(payer, &akey, usd(9)).await.must_err();
    assert!(matches!(e, AllowanceError::NumbersChanged { .. }), "{e:?}");
    assert_eq!(spied().await, rows);

    // a lost commit: the first call committed and its reply was lost; the rerun is the same
    // allowance and writes nothing
    let lost = crate::fakes::test_allowance_key();
    fx.st.push(Script::FailAfterCommit {
        op: Op::OpenAllowance,
        fault: LedgerFault::Unavailable,
    });
    let e = fx.allowance(payer, &lost, usd(40)).await.must_err();
    assert!(
        matches!(e, AllowanceError::Ledger(LedgerFault::Unavailable)),
        "{e:?}"
    );
    assert_eq!(
        opened(fx, lost).await,
        (1, 1),
        "the lost-reply call committed"
    );
    let before = spied().await;
    fx.allowance(payer, &lost, usd(40)).await.must();
    assert_eq!(spied().await, before);
    assert_eq!(opened(fx, lost).await, (1, 1));

    // an unknown payer: nothing written
    let ghost = crate::fakes::test_payer();
    let gkey = crate::fakes::test_allowance_key();
    let e = ledger.allowance(ghost, &gkey, usd(1)).await.must_err();
    assert_eq!(e, AllowanceError::UnknownPayer(ghost));
    assert_eq!(opened(fx, gkey).await, (0, 0));
    assert_eq!(spied().await, before);

    // `open_cap` is ONE insert; its conflict answers KeyInUse for an open key, Sealed for an ended
    // one, and writes nothing
    let aid = akey.allowance();
    let metered = || async {
        spied()
            .await
            .into_iter()
            .filter(|(t, _)| t == "meter")
            .collect::<Vec<_>>()
    };
    let key = WorkKey::from(Uuid::new_v4());
    let log = SpanLog::default();
    let guard = log.install();
    mark(fx, &log).await;
    let root = fx.engine.open_cap(aid, &key).await.must();
    assert_eq!(statements(fx, &log).await, 1);
    drop(guard);
    let inserts = metered().await;
    let [(_, q)] = inserts.as_slice() else {
        panic!("one insert, one meter row: {inserts:?}");
    };
    assert!(q.starts_with("INSERT INTO budget.meter"), "{q}");
    assert_eq!(
        fx.engine.open_cap(aid, &key).await.must_err(),
        CapError::KeyInUse
    );
    fx.engine.seal(root).await.must();
    assert_eq!(
        fx.engine.open_cap(aid, &key).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    let swept = WorkKey::from(Uuid::new_v4());
    fx.engine.open_cap(aid, &swept).await.must();
    fx.ledger.seal_swept(&swept).await.must();
    assert_eq!(
        fx.engine.open_cap(aid, &swept).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );
    assert_eq!(metered().await.len(), 2, "refused opens inserted nothing");
}
