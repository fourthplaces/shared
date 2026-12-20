//! The contract suite: written ONCE, generic over the ledger, run two ways. Against `FakeLedger`
//! it is fast and needs no database (R81); against `PgLedger` it needs a scratch database
//! (`TEST_DATABASE_URL`). It lives inside the crate (feature `contract-suite`) so it can drive the
//! crate-private engine and its opening and seal functions.
//!
//! A check that only makes sense on Postgres is skipped on the fake WITH a printed reason, never
//! silently; the report names every check that ran and every one that was skipped.

mod admit;
mod attempts;
mod callsite;
mod caps;
mod fixture;
mod kit;
mod lifecycle;
mod migration;
mod misuse;
mod overshoot;
mod pay;
mod pay_keyed;
mod pay_outbox;
mod pgonly;
mod reads;
mod room;
mod settle;
mod spans;
mod stop;
mod types;
mod wallet;
mod wallet_pg;
mod work;

use std::future::Future;
use std::pin::Pin;

pub use fixture::{fake_fixture, noon, pg_fixture, warm_pool, Fixture, Kind, PgScratch};

// Not `Send`: a check drives `with_work` and `with_cap` with async closures, whose futures are only known to be
// Send at a concrete call site, and a check never leaves its test's own thread.
type Check = for<'a> fn(&'a Fixture) -> Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Where a check can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runs {
    Both,
    /// Pg only: skipped on the fake, with this reason.
    PgOnly(&'static str),
}

struct Entry {
    id: &'static str,
    title: &'static str,
    runs: Runs,
    check: Check,
}

macro_rules! checks {
    ($($id:literal, $runs:expr, $title:literal => $f:path;)*) => {
        fn entries() -> Vec<Entry> {
            vec![$(Entry { id: $id, title: $title, runs: $runs, check: |fx| Box::pin($f(fx)) }),*]
        }
    };
}

use Runs::{Both, PgOnly};

checks! {
    "C01", Both, "settle twice: the second is AlreadyClosed" => settle::c01;
    "C02", Both, "different settles conflict; nothing moves" => settle::c02;
    "C03", Both, "the settle table, row by row" => settle::c03;
    "C04", Both, "unknown is never zero; only free() is" => settle::c04;
    "C05", Both, "64 concurrent reserves never cross the cap" => admit::c05;
    "C06", Both, "each cap refuses with its own limit; precedence" => admit::c06;
    "C07", Both, "overrun: excess booked, meter stops, ambient only alerts" => settle::c07;
    "C08", Both, "an Unknown close never moves a counter" => settle::c08;
    "C09", Both, "caps and seals through with_work" => lifecycle::c09;
    "C10", Both, "settle is not gated by the seal" => lifecycle::c10;
    "C12", Both, "sweeps close only aged holds, never move a counter" => lifecycle::c12;
    "C13", Both, "record_replay counts nothing" => reads::c13;
    "C14", Both, "void: released, tombstoned, never overwrites evidence" => settle::c14;
    "C15", Both, "midnight: a hold bills the day of its reserve" => settle::c15;
    "C16", Both, "idempotent setup and every setup refusal" => lifecycle::c16;
    "C17", Both, "cost_of: order, length, never-issued" => reads::c17;
    "C18", Both, "spend: exclusive buckets, honest sums" => reads::c18;
    "C22", Both, "payer kinds at the day level" => admit::c22;
    "C23", Both, "a hold equal to the headroom is admitted" => admit::c23;
    "C24", Both, "an unreadable ledger is a fault, never a zero" => reads::c24;
    "C81", Both, "an allowance's room is its cap after every grant, against the counted number" => reads::c81;
    "C82", Both, "a switched-off Spend refuses new calls for $0 and lets the calls already out finish" => stop::c82;
    "C83", Both, "the start check says what pay would say at every limit, and writes nothing" => room::c83;
    "C84", Both, "a started job gets allowance overshoot, but payer days remain hard across concurrency and midnight" => overshoot::c84;
    "C86", Both, "a run's own cap inside a started job is a hard cap; only the job's allowance takes the overshoot" => overshoot::c86;
    "C87", Both, "a wallet takes money in once under a key and says what it holds; a ledger that cannot answer is a fault, never an empty wallet" => wallet::c87;
    "C88", Both, "a set-aside needs money left above zero and sets its whole amount aside; six asks at once land one, and debt stops at the biggest set-aside" => wallet::c88;
    "C89", Both, "work is billed once after its spending has stopped, never past its line; a bill that ran answers first and a bad line writes nothing" => wallet::c89;
    "C90", Both, "the activity lists every top-up and line newest first and pages without a row twice or missing, also while a bill lands" => wallet::c90;
    "C91", Both, "the day totals are the days asked for, today first, cut at UTC midnight on the ledger's clock" => wallet::c91;
    "C25", Both, "settle of a ticket with no row" => settle::c25;
    "C26", Both, "Price and Hold" => types::c26;
    "C33", Both, "Usd: the unit, the grammar, the display" => types::c33;
    "C34", Both, "named ids and the checked values" => types::c34;
    "C35", Both, "the id rule and the successor" => types::c35;
    "C37", Both, "the refusal says why" => admit::c37;
    "C31", Both, "Rule I: one id, one row" => admit::c31;
    "C50", Both, "the owner of a key" => admit::c50;
    "C21", Both, "pay: drop, cancel, panic, fault, settle retry" => pay::c21;
    "C44", Both, "a dropped or timed-out pay still completes" => pay::c44;
    "C45", Both, "a panic is Unknown after dispatch, Voided before" => pay::c45;
    "C46", Both, "admission precedes dispatch" => pay::c46;
    "C49", Both, "Prior says whether the EFFECT happened" => pay_keyed::c49;
    "C52", Both, "the successor key: racers collide on one row" => pay_keyed::c52;
    "C53", Both, "the attempt guard" => pay_keyed::c53;
    "C56", Both, "the listed cost" => pay_keyed::c56;
    "C61", Both, "listed provenance in the sum" => pay_keyed::c61;
    "C62", Both, "the cost is known in the poll the call returns" => pay_keyed::c62;
    "C47", Both, "failed-void outbox" => pay_outbox::c47;
    "C51", Both, "outbox lifetime and flush" => pay_outbox::c51;
    "C41", Both, "outbox contract and flush" => pay_outbox::c41;
    "C42", Both, "the call site in the contract compiles and works" => callsite::c42;
    "C55", Both, "the closure and the seal" => caps::c55;
    "C57", Both, "payer kinds" => caps::c57;
    "C58", Both, "derived and named ids" => caps::c58;
    "C59", Both, "nested caps share the seal" => caps::c59;
    "C60", Both, "the seal reads once, under the locks" => caps::c60;
    "C63", Both, "refusals as values" => attempts::c63;
    "C65", Both, "the fake is the real engine" => attempts::c65;
    "C66", Both, "cancel is dropping the future" => attempts::c66;
    "C67", Both, "ceilings only: two allowances share the day cap" => attempts::c67;
    "C68", Both, "the crash loop and the allowance" => attempts::c68;
    "C69", Both, "free is a vendor's proof, never a number" => misuse::c69;
    "C70", Both, "money is named by a stored noun: attempts share one allowance" => misuse::c70;
    "C71", Both, "a skipped call is never a success" => misuse::c71;
    "C72", Both, "the day is the ledger's clock" => misuse::c72;
    "C73", Both, "a read that is not a total is not a number" => misuse::c73;
    "C74", Both, "same-key racers at a full cap: replay, never refused" => misuse::c74;
    "C75", Both, "racing payer creation: one Now, one CapConflict" => misuse::c75;
    "C77", Both, "a future dropped during the seal wait still cancels its Spends" => attempts::c77;
    "C80", Both, "a task that dies under a waiting caller is TaskLost, and its row still closes" => pay_outbox::c80;
    "C28", Both, "laws hold after every check" => caps::c28;
    "C38", Both, "sweep starvation: paging finds the dead meter" => lifecycle::c38;
    "C76", PgOnly("a hand-written allowance row needs a database"), "an allowance with no grant is a fault, never no cap" => misuse::c76;
    "C78", PgOnly("numeric overflow (22003) is a Postgres fact"), "a counter past its column is AmountOutOfRange, atomically" => misuse::c78;
    "C79", PgOnly("a CHECK on the row is a Postgres fact"), "an Unknown close states no charge" => misuse::c79;
    "C19", PgOnly("cancel-safety of the reserve future needs a database call"), "dropping a reserve future leaves no orphan" => pgonly::c19;
    "C20", PgOnly("pool of two needs a pool"), "pool of two: no second connection while holding one" => pgonly::c20;
    "C27", PgOnly("statements and transactions need a database"), "the opening and the seal own their statements" => pgonly::c27;
    "C29", PgOnly("statement counts are a Postgres fact"), "one statement each" => pgonly::c29;
    "C30", PgOnly("the lock matrix is a Postgres fact"), "lock matrix and E4 interleavings" => pgonly::c30;
    "C32", PgOnly("lock modes are a Postgres fact"), "an uncommitted open and grant do not block reserves" => pgonly::c32;
    "C36", PgOnly("lock timeouts are a Postgres fact"), "lock timeouts" => pgonly::c36;
    "C39", PgOnly("wait columns are a Postgres fact"), "wait columns name the row that waited" => pgonly::c39;
    "C43", PgOnly("a late tombstone needs real lock ordering"), "reserve against a late tombstone" => pgonly::c43;
    "C48", PgOnly("statement shapes are a Postgres fact"), "the opening statements" => pgonly::c48;
    "C85", PgOnly("an upgrade of a database that already holds rows needs a database"), "the next migration step keeps every row, and open refuses a database that is behind" => migration::c85;
    "C92", PgOnly("a guard, a lock, a session time zone and a statement count are Postgres facts"), "the wallet's tables guard themselves, one lock numbers every row, the day label does not move with the session, and a read is one statement" => wallet_pg::c92;
    "C93", Both, "named work: the same keys and amount return the same scope; anything changed is refused" => work::c93;
    "C94", Both, "a recovered phase has only the room it had left, unknown holds included" => work::c94;
    "C95", Both, "a lost or unanswerable authority stops every Spend before any provider, and a foreign one is refused" => work::c95;
    "C96", Both, "a close can be repeated, stays closed, and takes late bills" => work::c96;
    "C97", Both, "callback work is never attached to, keeps its own cleanup, and a sweep cannot end named work" => work::c97;
    "C98", PgOnly("row-lock order is a Postgres fact"), "ownership is decided on one connection before the money locks, and the first to commit decides" => work::c98;
    "C99", PgOnly("an upgrade of a database that already holds rows needs a database"), "step 0006 keeps old money, takes old writers, and stops an old sweep of named work" => migration::c99;
    "C100", Both, "named work saves its first daily-limit refusal, exact, and its whole family reads it through later refusals, a close and a new worker" => work::c100;
    "C101", Both, "a refused start saves the same with no reservation, whichever worker heard it, while a replaced worker's purchase stays fenced and its start stays local" => work::c101;
    "C102", Both, "other limits, callback work and ambient work save nothing and keep their own memory" => work::c102;
    "C103", Both, "a save that fails or loses its reply is a ledger fault with memory empty, and a read that fails is never nothing saved" => work::c103;
    "C104", Both, "a task killed inside its save voids nothing, and the next attempt saves the refusal" => work::c104;
    "C105", PgOnly("waiting on an uncommitted row is a Postgres fact"), "a refusal is told only after its row commits, and of saves at once one row stands" => work::c105;
    "C106", PgOnly("an upgrade of a database that already holds rows needs a database"), "step 0007 keeps every column of every row, invents no refusal, and its table takes only the root of named work" => migration::c106;
    "C107", Both, "a reserved purchase carries through midnight and settles its original bill once" => work::c107;
    "C108", Both, "a purchase can settle above its hold and records the excess once" => work::c108;
    "C109", Both, "concurrent calls wait for in-flight sibling holds on the same route to settle instead of false OutOfMoney" => pay::c109;
    "C110", Both, "active holds stay tracked across outbox async settlement, reserve storms, and mid-reserve task aborts" => pay::c110;
    "C111", Both, "concurrent waiters against permanent Unknown exhaustion terminate immediately with bounded RPCs and no refusal-driven storm" => pay::c111;
    "C112", Both, "soft should_wind_down counts settled and permanent Unknown spend (Rule U) while ignoring transient open holds" => pay::c112;
    "C113", Both, "RouteHoldState pruning and consecutive stale refusals remain monotone without ABA or false exhaustion" => pay::c113;
}

/// Every check id, in run order.
pub fn ids() -> Vec<&'static str> {
    entries().iter().map(|e| e.id).collect()
}

/// What `run` did.
#[derive(Debug, Default, Clone)]
pub struct Report {
    pub passed: Vec<&'static str>,
    pub skipped: Vec<(&'static str, &'static str)>,
}

/// Runs ONE check on a fresh fixture; panics (naming the check) when it fails.
pub async fn run_one<F, Fut>(id: &str, make: F) -> Report
where
    F: Fn() -> Fut,
    Fut: Future<Output = Fixture>,
{
    let mut report = Report::default();
    let all = entries();
    let e = all
        .iter()
        .find(|e| e.id == id)
        .unwrap_or_else(|| panic!("no contract check named {id}"));
    let fx = make().await;
    match (e.runs, fx.kind()) {
        (Runs::PgOnly(why), Kind::Fake) => {
            println!("{} skipped on the fake: {why}", e.id);
            report.skipped.push((e.id, why));
        }
        _ => {
            println!("{} {}", e.id, e.title);
            (e.check)(&fx).await;
            fx.laws().await;
            report.passed.push(e.id);
        }
    }
    fx.close().await;
    report
}

/// Runs every check, each on a fresh fixture.
pub async fn run<F, Fut>(make: F) -> Report
where
    F: Fn() -> Fut,
    Fut: Future<Output = Fixture>,
{
    let mut total = Report::default();
    for id in ids() {
        let r = run_one(id, &make).await;
        total.passed.extend(r.passed);
        total.skipped.extend(r.skipped);
    }
    total
}
