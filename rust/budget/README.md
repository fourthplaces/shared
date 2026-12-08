# budget

Budget is the money counter for every paid call: a language model, a web search, a text message.

Before a paid call goes out, budget sets aside the most that call could cost. After the call, it writes down what the call really cost. If the money is not there, your call never goes out.

Without it, a loop, a crash and restart, or ten workers at once spend money nobody agreed to. A text goes out twice because a worker crashed and tried again. A call whose bill got lost shows up as "$0" and nobody sees the hole.

Every `rust` block here is a doctest (`cargo test -p budget --doc`): compiled, and run unless it says `no_run`. Lines starting with `# ` are hidden setup.

## The words

| word | plain meaning |
|---|---|
| hold | the most one call can cost. Counted before the call goes out. If the real cost is never learned, the call stays counted at its hold. |
| settle | write down what the call really cost, after it ends |
| cap | a ceiling. It sets no money aside. It only refuses calls that would pass it. |
| attempt | one try at a unit of work. A crash means a new attempt. |
| room | whether a call of a given hold would be admitted right now, at every level. Asked before any work starts (`Spend::with_room`). |
| wallet | what one payer paid in, minus what its work really cost it. Opened once with `open_wallet`, filled with `top_up`, asked with `wallet`. |
| line | money set aside in a wallet for one piece of work, whole, when the work starts. The most that work can ever be billed. |
| unit | everything one set-aside set aside (a request, a search with its slots, a turn). Budget stores its id beside every line and never reads what it means. |
| bill | what a finished piece of work really cost, taken from its line: the cost, never more than the line. What it cost past the line is `absorbed`, written down and never the payer's. |
| overshoot | the most a job that has started may pass its allowance's limit and the payer's day cap by. One number for the whole app, stated once in the policy and read back with `PgLedger::overshoot()`, so a program that states a worst case never types it a second time. A nested cap does not get it. |

Every call is checked against every level above it, and each level has its own call:

| level | you want to limit | the call (in the app) | where the amount goes |
|---|---|---|---|
| payer | everything one payer spends in a day | `ledger.create_payer(payer, DayCap::Limited(usd))` | the day cap |
| allowance | one search, however many tries | `ledger.allowance(payer, &key, usd)` | the allowance |
| attempt | one try at that search | `allowance.with_work(&work_key, closure)` | nowhere: it draws on the allowance |
| nested cap | a part of one try (a grader) | `spend.with_cap(usd, closure)` | the nested cap |

Two names, two jobs. `Allowance::with_work` starts an attempt and takes no amount: the allowance is the bound. `Spend::with_cap` makes a nested cap and takes an amount. To cap one search at 50 cents, you want the allowance.

## The rules it keeps

- **The cap holds.** A call that would pass any level never starts, and your closure is dropped unrun. Landing exactly on the cap is allowed. The one exception is a job that has started (`Spend::with_room`): it may pass its allowance's limit and the payer's day cap by the app's one overshoot, and no further. A nested cap it opens (`with_cap`) is still a hard cap.
- **Never paid twice.** With a key, a side effect runs at most once, across crashes and restarts.
- **Unknown is never zero.** A call of unknown cost stays counted at its hold, and every total says so.
- **A crash loop has a ceiling.** Ten attempts after ten crashes draw on one allowance.
- **Running out of money is an answer, not a crash.** You get a value to match on.
- **A known cost is not lost.** If writing it down fails, budget retries. If the process dies first, the app's sweep closes the call as "unknown, counted at its hold".

It cannot promise one thing: the hold is your claim about the most a call can cost. Claim too little and a call can cost more. Budget records an "overrun" and refuses later calls on that cap. It makes the miss visible. It cannot prevent it.

## Quick start

You write three things per vendor: a price, what a reply costs, what an error costs. Then you pay with one call. The test runs on the fake ledger, the real engine in memory.

```rust
use budget::fakes::FakeLedger;
use budget::ledger::Charge;
use budget::{
    Billed, CallCost, FailCost, Hold, Metered, MeteredErr, NotActedOn, PayError, Price, Repeatable, Spend,
    Usd,
};
# #[derive(Clone)] struct ChatClient { bill: Option<Usd> }
# impl ChatClient { async fn chat(&self, _: &str) -> Result<ChatReply, ChatError> { Ok(ChatReply { billed: self.bill }) } }

// A flat price is the HOLD. Price::lit("0") does not compile: a hold of nothing admits anything.
const CHAT_PRICE: Price = Price::lit("0.005");

#[derive(Debug)]
struct ChatReply {
    billed: Option<Usd>, // what the provider said the call cost, if it said
}

impl Metered for ChatReply {
    type Kind = Repeatable; // running a chat twice is harmless, so `pay` accepts it
    fn cost(&self) -> CallCost {
        match self.billed {
            Some(c) => CallCost::stated(c),
            None => CallCost::unknown(), // never guess zero
        }
    }
}

// Free is a vendor's documented claim, never a number: who says a refused request did nothing, and
// where. An empty vendor or source does not compile. A status code, a timeout or a 5xx cannot make
// one, so an error with no proof is `unknown()` and stays counted at its hold.
const NOT_QUEUED: NotActedOn = NotActedOn::documented("chat vendor", "https://vendor.example/docs/errors");

#[derive(Debug)]
enum ChatError {
    Refused { status: u16 },
    Timeout,
}

impl MeteredErr for ChatError {
    fn cost(&self) -> FailCost {
        match self {
            ChatError::Refused { .. } => FailCost::not_acted_on(NOT_QUEUED), // the vendor documents that a refusal did nothing: free
            ChatError::Timeout => FailCost::unknown(), // it may have been billed
        }
    }
}

async fn ask(spend: &Spend, client: ChatClient, prompt: String) -> Result<Billed<ChatReply>, PayError<ChatError>> {
    // The closure owns what it uses. Budget runs it only AFTER the money is held.
    spend.pay(CHAT_PRICE, move || async move { client.chat(&prompt).await }).await
}

#[tokio::main]
async fn main() {
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(1));

    let stated = Usd::parse("0.0031").unwrap();
    let paid = ask(&spend, ChatClient { bill: Some(stated) }, "hi".into()).await.unwrap();
    // charge_of waits for the settle to land. The settle runs in the background.
    assert_eq!(fake.charge_of(paid.paid_ref).await, Charge::Stated(stated));

    // No bill in the reply is not free: it stays counted at the hold. `bound` IS the hold, the same
    // type you declared (a price is a flat hold), so `==` says it is the same number.
    let paid = ask(&spend, ChatClient { bill: None }, "hi".into()).await.unwrap();
    assert_eq!(fake.charge_of(paid.paid_ref).await, Charge::Unknown { bound: Hold::from(CHAT_PRICE) });
}
```

`ChatClient` is your own client. Budget needs two things from it: it is cheap to clone (the closure must own what it uses, and one that borrows a local does not compile, on purpose), and its call returns `Result<YourReply, YourError>`. Below, `ask` is a function like this one. If a reply or error type is not yours, the orphan rule stops you implementing budget's traits on it: wrap it, `MeteredReply::new(reply, CallCost::at_price(PRICE))` and `MeteredFailure::new(error, FailCost::unknown())` (or `MeteredFailure::new(error, FailCost::not_acted_on(PROOF))` for a refusal the vendor documents as free). One constructor each: the cost is a `CallCost` or a `FailCost`, built the one way those are built.

Money is a `Usd`, whole millionths of a dollar, so it is exact:

```rust
use budget::Usd;

assert_eq!(Usd::parse("0.005").unwrap(), Usd::from_micro_usd(5_000).unwrap()); // a u64 in: a Usd is never negative
assert_eq!(Usd::cents(50), Usd::parse("0.50").unwrap());
assert_eq!(Usd::dollars(2).micro_usd(), 2_000_000_u64); // and the same u64 out, so a value round-trips
```

## One short example per job

Each block is standalone. Where it says `ask`, a hidden stub stands in for a function like the quick start's.

**Repeat a call.** That is `pay`, above. A retry is a second `pay` with its own hold, and the first try stays counted, so a retry loop can never pass the cap. Never put a `pay` inside `tokio::time::timeout` or a `select!` against a timer: the call still goes out and costs money, and you lose only the receipt. Put the timeout INSIDE the closure and return your own error, with cost `FailCost::unknown()`.

### Pay once with a key (a text message)

An effect cannot be taken back. Say so on the reply type, `type Kind = Effect;`, and `pay_once` takes it while `pay` refuses it. You also need a key: a `ReservationId` that your own row has held since the row was born. Mint it with `ReservationId::for_new_row()` in the step that inserts the row, never in the function that sends.

```rust
use budget::fakes::FakeLedger;
use budget::{
    CallCost, MeteredFailure, Effect, Metered, Once, PayError, Price, Prior, ReservationId, Spend, Stopped,
    Usd,
};

const SMS_PRICE: Price = Price::lit("0.0079");

struct SmsSent;
impl Metered for SmsSent {
    type Kind = Effect; // cannot be un-sent
    fn cost(&self) -> CallCost {
        CallCost::at_price(SMS_PRICE) // no price in the response: the list price, counted as "listed"
    }
}

async fn send(spend: &Spend, key: ReservationId) -> &'static str {
    match spend.pay_once(key, SMS_PRICE, || async { Ok::<_, MeteredFailure<()>>(SmsSent) }).await {
        Ok(Once::Sent(_)) => "sent now",
        Ok(Once::Skipped(skipped)) => match skipped.prior {
            Prior::Billed(_) => "already sent",
            // Provably not sent. The only licence to send again: save `retry_under` on your row.
            Prior::Voided { .. } => "not sent: retry under the new key",
            // May or may not have gone out. A person decides. Never resend by machine.
            Prior::Undecided(_) => "parked for a person",
        },
        Err(PayError::OutOfMoney(_)) => "out of money",
        Err(PayError::Stopped(Stopped::LedgerDown { .. })) => "ledger down: try later with the SAME key",
        // Cancelled left the key Voided: ask again and you are told to use `retry_under`.
        // Sealed ended the unit of work. Misuse is a bug in the caller: log it loudly.
        Err(PayError::Stopped(_)) => "stopped: end this unit of work",
        Err(PayError::Call { .. }) => "provider error",
    }
}

#[tokio::main]
async fn main() {
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(1));
    // Your row holds this uuid from birth. from_uuid refuses any uuid budget did not make.
    let key = ReservationId::from_uuid(ReservationId::for_new_row().uuid()).unwrap();

    assert_eq!(send(&spend, key).await, "sent now");
    fake.flush().await;
    assert_eq!(send(&spend, key).await, "already sent");
}
```

`Once` is `#[must_use]` and has no unwrap: the only road to the value is `sent()`, which hands you the `Skipped` arm.

### Cap a unit of work (the app's job)

An organ only holds `&Spend`. The app opens the allowance and starts the attempts. A `Noun` is anything with an id you already store, stable across restarts, so budget never takes a bare random uuid. One search may spend two cents in all, however many attempts it takes:

```rust
use std::error::Error;

use budget::fakes::FakeLedger;
use budget::ledger::{Admin, AllowanceKey, CapLedger, DayCap, Noun, Payer, Reads, WorkKey}; // Admin: create_payer, set_day_cap, grant
use budget::{Capped, Usd};
use uuid::Uuid;
# use budget::{Billed, CallCost, MeteredFailure, MeteredReply, PayError, Price, Spend};
# async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
#     spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
# }

struct Search(Uuid);
impl Noun for Search {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

// Generic over the ledger: the app passes its PgLedger, a test passes a FakeLedger.
async fn attempt(ledger: &(impl CapLedger + Admin), search: &Search, attempt_id: Uuid)
    -> Result<Capped<usize>, Box<dyn Error + Send + Sync>>
{
    let payer = Payer::named("workspace");
    ledger.create_payer(payer, DayCap::Limited(Usd::dollars(5))).await?; // on purpose, with a cap
    // The money for ONE search. Asking again after a crash gives the SAME allowance back.
    let allowance = ledger.allowance(payer, &AllowanceKey::of(search), Usd::cents(2)).await?;
    // One with_work per attempt, a fresh key each time, no amount: it draws on the allowance.
    Ok(allowance
        .with_work(&WorkKey::from(attempt_id), async |spend| {
            let mut answered = 0;
            while ask(&spend).await.is_ok() {
                answered += 1;
            }
            answered
        })
        .await?)
}

#[tokio::main]
async fn main() {
    let (fake, search) = (FakeLedger::open(), Search(Uuid::new_v4()));
    // Each reply is of unknown cost, so each stays counted at its $0.005 hold: four fit in $0.02.
    assert_eq!(attempt(&fake, &search, Uuid::new_v4()).await.unwrap().value, 4);
    // A new attempt is a new WorkKey on the SAME allowance, whose money is already counted.
    assert_eq!(attempt(&fake, &search, Uuid::new_v4()).await.unwrap().value, 0);
}
```

Rules of the attempt: a `WorkKey` is one attempt (an open key is `CapError::KeyInUse`, an ended one `Sealed`: use a fresh key every time). To cancel, drop the `with_work` future: calls not yet out come back `Stopped::Cancelled` for $0, and holds already placed stay counted. A panic in the closure does not seal the attempt: the app's sweep does. To add money, `grant`: a different number passed to `allowance` is `AllowanceError::NumbersChanged`.

What `with_work` (and `with_cap`) returns is a `Capped { value, cap_spent }`. `cap_spent` is `Spent::Sealed(sum)`, or `Spent::Unread` when the ledger hiccuped while closing the books: that has no number, so it cannot be read as zero.

### Work that outlives one worker

`with_work` ends with its closure. When a phase must survive a restart and carry on against the limit it started with, name it instead. The app saves the keys and the original amount once, and hands budget an `Authority`: its own answer to "does this worker still own this work?", which `budget::pg::authority` wraps around a `PurchaseAuthority`.

```rust
use budget::fakes::FakeLedger;
use budget::ledger::{Admin, AllowanceKey, CapLedger, DayCap, Noun, Payer, WorkKey};
use budget::{AuthorityFailed, CallCost, Limit, MeteredFailure, MeteredReply, PayError, Price, Stopped, Usd};
use uuid::Uuid;

struct Phase(Uuid);
impl Noun for Phase {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

async fn cost(spend: &budget::Spend, cents: u32) -> Result<(), PayError<MeteredFailure<()>>> {
    let reply = move || async move { Ok(MeteredReply::new((), CallCost::stated(Usd::cents(cents)))) };
    spend.pay(Price::new(Usd::cents(cents)).unwrap(), reply).await.map(|_billed| ())
}

#[tokio::main]
async fn main() {
    let fake = FakeLedger::open();
    let payer = Payer::named("workspace");
    fake.create_payer(payer, DayCap::Unmetered).await.unwrap();
    let allowance = fake.allowance(payer, &AllowanceKey::of(&Phase(Uuid::new_v4())), Usd::dollars(10)).await.unwrap();
    // Saved by the app before it starts. A retry that made these again would be new work.
    let (work_key, phase_key) = (WorkKey::from(Uuid::new_v4()), WorkKey::from(Uuid::new_v4()));

    let (first_worker, ownership) = fake.authority();
    let work = allowance.work(&work_key, first_worker).await.unwrap();
    let phase = work.cap(&phase_key, Usd::dollars(1)).await.unwrap();
    let spend = phase.spend(); // what a paid library takes, as from a callback
    cost(&spend, 60).await.unwrap();

    // The worker is replaced. Its Spend buys nothing more, and no call goes out.
    ownership.lose();
    assert!(matches!(cost(&spend, 1).await, Err(PayError::Stopped(Stopped::Authority(AuthorityFailed::Lost)))));

    // The next worker comes back to the same phase, with its 60 cents still spent: no fresh room.
    let (next_worker, _ownership) = fake.authority();
    let work = allowance.work(&work_key, next_worker).await.unwrap();
    let phase = work.cap(&phase_key, Usd::dollars(1)).await.unwrap();
    let refused = cost(&phase.spend(), 50).await;
    assert!(matches!(refused, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Meter));
    cost(&phase.spend(), 40).await.unwrap();

    // Closing is a decision too: it checks the worker, and it does not prove every bill has arrived.
    let _sum = work.close().await.unwrap();
}
```

Dropping a `Work` closes nothing, and a closed scope stays closed. A call admitted before a takeover finishes and its receipt is recorded: the promise is about new purchases, not packets already sent. A sweep may not seal named work (`LifecycleError::NamedWork`), though its holds stay visible and closable. Each step that checks ownership does it in one transaction with the money, so the app's check must read the same database budget writes.

Named work also keeps its first daily-limit refusal before returning it. For example, a $2 request can be refused when $9 counts against a $10 daily limit. The limit was not reached; the request would exceed it. `work.daily_limit_refusal().await` returns that original `Exhausted` after a restart, including its date and amounts. A child reads the same evidence as its root and siblings. Closing the work keeps the evidence; a new root starts with none.

This read returns `Result<Option<Exhausted>, LedgerFault>`. `None` means no daily-limit refusal was recorded, not that the work has money now. It needs no purchase authority. A missing money scope or an unreadable row is an error. The synchronous `Spend::daily_limit_refusal()` reports only what that process-local attempt observed; callback work retains that behavior.

### Read what was spent, and what is unknown

A total is `Sum::Final { total, .. }`, or `Sum::Open { floor, ceiling, unknown_calls, .. }` when calls are still in the air or of unknown cost. A `Floor` and a `Ceiling` are not a `Usd`: no `Display`, no `+`, so you cannot print one as if it were the total. Money spent with no search around it (a sign-in text) has only a day cap and uses an ambient spend:

```rust
use budget::fakes::FakeLedger;
use budget::ledger::{AmbientPayer, AnyPayer, CancelCheck, DayCap, Reads, Remaining}; // Remaining: Left, Over, Unlimited
use budget::{Sum, Usd};
# use budget::{Billed, CallCost, MeteredFailure, MeteredReply, PayError, Price, Spend};
# async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
#     spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
# }

// A payer's whole UTC day, with the unknowns said out loud.
async fn day_report(ledger: &impl Reads, payer: AnyPayer) -> String {
    let today = ledger.today(payer).await.unwrap();
    let spent = match today.buckets.sum() {
        Sum::Final { total, .. } => format!("spent exactly {total}"),
        Sum::Open { floor, ceiling, unknown_calls, .. } => format!(
            "spent between {} and {}, {unknown_calls} calls of unknown cost",
            floor.at_least(),
            ceiling.at_most()
        ),
    };
    // Cap minus COUNTED: calls in the air and of unknown cost count at their hold.
    let Remaining::Left(left) = today.remaining() else { return spent };
    format!("{spent}; {left} left")
}

#[tokio::main]
async fn main() {
    let signin = AmbientPayer::named("signin");
    let fake = FakeLedger::open().ambient_payer(signin, DayCap::Limited(Usd::dollars(5)));
    let spend = fake.ambient(signin, CancelCheck::never());
    ask(&spend).await.unwrap();
    ask(&spend).await.unwrap();

    let report = day_report(&fake, signin.into()).await;
    assert_eq!(report, "spent between $0.00 and $0.01, 2 calls of unknown cost; $4.99 left");
}
```

Later, from the ledger: `Reads::spend(Scope::Cap(key))` gives one attempt, nested caps inside. Reads take no locks. The day is a UTC day and the ledger's clock picks it.

### When the money runs out

`pay` returns `Err(PayError::OutOfMoney(Exhausted { limit, fill }))`. Your closure never ran, nothing was sent or spent. Not a failure: finish the work and say why.

The runnable version, with its asserts, is `examples/money_runs_out.rs` (`cargo run -p budget --example money_runs_out`).

`limit` says which ceiling was hit. The first full one wins, in this order: `Overrun` (`"overrun"`, a call cost more than its hold, the cap is stopped), `Meter` (`"meter"`, a nested cap), `Allowance` (`"allowance"`, shared by every attempt), `PayerDay` (`"payer_day"`, resets at the next UTC midnight). `fill` has the numbers: `cap`, `settled`, `unconfirmed`, `asked`. If `unconfirmed` is above zero, a later call may fit once those settle.

### Nested cap

Cap a sub-job (a grader) inside an attempt. Calls through the new `Spend` count against the small cap AND every level above it. Opening one sets no money aside.

The runnable version, with its asserts, is `examples/nested_cap.rs` (`cargo run -p budget --example nested_cap`).

Three levels deep at most (`NestError::TooDeep`). Under an ambient spend it is `NotUnderCap`, under an ended cap `Sealed`.

### Start a job

A job that is refused at its first call has already written its row, its group, its note. Ask first: `with_room(hold, f)` asks whether a call of `hold` would be admitted right now, at every level, and runs `f` only if it would. No room is `Err(StartFailed::OutOfMoney(..))` and `f` is dropped unrun. The check reserves nothing, so it is a door and not a lock: a second job started on the same room is told "room" too. Under named work only, a daily-limit refusal is saved before it is returned. Saving this observation needs no purchase authority; if saving fails, the answer is `StartFailed::Ledger`. The local observation is published only after saving succeeds. Actual purchases retain their ownership checks.

Once `f` runs, the job finishes, going over if it must. Inside `f` the Spend is weighed at its allowance's limit and the payer's day cap plus the app's one overshoot, and is stopped only there. A nested cap is the share the job handed to one piece of its work, so it is weighed at its own limit, for a started job as for a plain call. The overshoot is per level and not per job, so ten jobs at once leave the allowance and the day at most one overshoot past their cap. A call billed above its hold does not end the job, either. When `f` ends, a clone that leaked out of it is weighed at the cap again. The overshoot never outranks a seal, a cancel or a ledger fault: those still stop a job.

```rust
use budget::fakes::FakeLedger;
use budget::{Billed, CallCost, MeteredFailure, MeteredReply, PayError, Price, Spend, StartFailed, Usd};
# async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
#     spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
# }

// A job: ask until the money says stop.
async fn work(spend: &Spend) -> usize {
    let mut asked = 0;
    while ask(spend).await.is_ok() {
        asked += 1;
    }
    asked
}

#[tokio::main]
async fn main() {
    // The app states the overshoot once, in its `LedgerPolicy`; the fake takes it as a builder. A cap of two cents, a call that holds half a cent.
    let fake = FakeLedger::open().room_overshoot(Usd::cents(1));
    let spend = fake.cap(Usd::cents(2));

    // Plain calls stop at the cap, so four fit. The job below starts with room for one and goes on to the cap plus the overshoot: six.
    let went = spend.with_room(Price::lit("0.005"), |job| async move { work(&job).await }).await.unwrap();
    assert_eq!(went, 6);

    // The room is gone, and both a plain call and a start say so.
    assert!(matches!(ask(&spend).await, Err(PayError::OutOfMoney(_))));
    assert!(matches!(spend.with_room(Price::lit("0.005"), |_job| async {}).await, Err(StartFailed::OutOfMoney(_))));
}
```

### Stop a spend

The code that decides "this work is over" is often not the code that buys inside it, and the only thing both hold is a `Spend`. `spend.cancellable()` gives a copy of the same money with a switch: after `stop.now()` every call begun through the copy is refused `Stopped::Cancelled` for $0. A call already past its cancel poll finishes and is paid. Dropping a cap's closure is the end of the cap, not a stop inside it.

```rust
use budget::fakes::FakeLedger;
use budget::{Billed, CallCost, MeteredFailure, MeteredReply, PayError, Price, Spend, Stopped, Usd};
# async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
#     spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
# }

#[tokio::main]
async fn main() {
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(1));
    let (work, stop) = spend.cancellable();

    ask(&work).await.unwrap();
    stop.now();
    // Refused before it is sent, and free. A switch only adds a way to stop.
    assert!(matches!(ask(&work).await, Err(PayError::Stopped(Stopped::Cancelled))));
    // The original Spend, and any other switch of it, is untouched.
    ask(&spend).await.unwrap();
}
```

## The wallet

A wallet is money a payer paid in, and it is spent by lines and bills, not by calls. The vocabulary is separate from the spending above on purpose: a hold is one call's worst case, a line is one piece of work's, and a bill is taken after the work has stopped spending.

```text
balance    = top-ups + transferred in - bills - transferred out     InCredit(usd) or Overdrawn(usd)
held       = the lines still set aside
money left = balance - held                  WalletState::Open { spare } when above zero, else Closed { short }
```

```text
ledger.open_wallet(payer)                          once per payer; a payer nobody declared is WalletError::UnknownPayer
ledger.top_up(payer, TopUp { amount, kind, reference }, key)
                                                   credits once under the key; the same key for another amount, kind or reference is ToppedUp::KeyConflict
pg.set_aside_in(&mut tx, payer, &[Line::of(line_id, unit_id, amount)?], budget::ledger::WalletCoverage::OpenWallet)
                                                   in the CALLER's transaction: SetAside::Now sets every line aside whole (even when it is more than money left),
                                                   OutOfMoney(WalletNow) when money left is not above zero, NoWallet. PgLedger only, because it shares the transaction.
ledger.bill(BillOptions { allowance, floor, parts, release, keys_dead })
                                                   bills each part its share (never past its line), lets the release go, once:
                                                   Now(Bill) | Already | NotYet (a work key may still be spending) | FloorMoved (split from a stale floor)
ledger.wallet(payer)                               one read: balance, held and state
ledger.activity(payer, ActivityOptions { limit, after })      a page of every top-up, line and transfer, newest first
ledger.daily_totals(payer, last_days)              exactly that many UTC days, today first: topped_up, billed, absorbed
ledger.audit_wallet(payer)                         recomputes the five stored counters from rows; empty means they agree
```

Why the debt is bounded: a set-aside needs money left above zero and sets its whole amount aside, under one lock (the wallet's own row), and a bill never passes its line. So a wallet never owes more than the biggest set-aside it ever took, however many arrive at once. A `Closed` wallet is a statement about promises, not about spending: lines set aside count against it, which is why `WalletNow` carries `held` beside the state.

The reads take no lock and each is one statement's snapshot, so a wallet, a page and the day totals agree only at rest. `Reference` is an identifier (1 to 200 of letters, digits and `. _ : / # -`): a top-up is never changed or deleted and the payer reads its reference.

## Which build

| build | who | `Cargo.toml` line |
|---|---|---|
| organ | a crate that makes paid calls | `budget = { path = "../budget", default-features = false }` |
| app | the one program that runs everything | `budget = { path = "../budget" }` (default `pg`: `PgLedger`, setup, sweeps, reads, and `sqlx`) |
| tests | tests of an organ or the app | `budget = { path = "../budget", default-features = false, features = ["fakes"] }` under `[dev-dependencies]` only |

The organ build has no database code, and you cannot make a `Spend` in it. When the app is in the build, Cargo switches `pg` on for organs too. Imports: `budget::` (organs: `Spend`, `Cancel`, the cost types, `Price`, `Usd`, `Sum`, `PayError`, `StartFailed`), `budget::ledger` (the app: `CapLedger`, ids, `Reads`, `Admin`, `Sweeps`), `budget::pg` (the app: `PgLedger`, `migrate`, `PgPool`), `budget::fakes` (tests). An organ never imports `budget::ledger` or `budget::pg`.

The app's boot needs a database, so it is compile-checked and not run. Budget has no defaults and reads no env vars, and it never reads the clock: you pass your one world clock.

```rust,no_run
use std::num::NonZeroU32;

use budget::ledger::{Clock, LedgerPolicy, OpenError, Setup};
use budget::pg::{PgLedger, PgPool};

// Every knob is a std `NonZeroU32` (a zero does not compile) and every number is yours. Milliseconds
// are in the name. `open` refuses `retry_initial_ms > retry_max_ms` (`OpenError::RetryBackwards`).
const fn nz(n: u32) -> NonZeroU32 {
    match NonZeroU32::new(n) {
        Some(v) => v,
        None => panic!("a policy knob is never zero"),
    }
}
const POLICY: LedgerPolicy = LedgerPolicy {
    settle_concurrency: nz(4), // the pool must allow more connections than this
    reserve_lock_timeout_ms: nz(2_000),
    settle_lock_timeout_ms: nz(5_000),
    seal_wait_ms: nz(10_000),
    retry_initial_ms: nz(50),
    retry_max_ms: nz(5_000),
    room_overshoot_micro_usd: nz(1_000_000), // the most a started job may pass a limit by: $1, one number for the whole app
};

// Once per process, after `budget::pg::migrate(&pool)` has brought budget's tables up (safe on every start).
async fn boot(pool: PgPool, now: fn() -> chrono::DateTime<chrono::Utc>) -> Result<(), OpenError> {
    let setup = Setup { policy: POLICY, clock: Clock::from_fn(now), payers: &[] };
    let _ledger = PgLedger::open(pool, setup).await?;
    Ok(())
}
```

## Errors

`PayError<E>` is deliberately not a `std::error::Error`: `?` into a `Box<dyn Error>` does not compile, so "the money ran out" cannot turn into "it failed" by accident. Everything else here is a normal `Error`.

| error | means | do next |
|---|---|---|
| `PayError::OutOfMoney(Exhausted)` | a ceiling is full, closure not run | finish the work, say `limit.name()`. Not a failure. |
| `PayError::Call { error, paid_ref }` | the call ran and failed, cost settled from `error` | handle your error, keep `paid_ref` as the receipt |
| `StartFailed::OutOfMoney(Exhausted)` | `with_room` found no room: the job was not started and no money was held; named work saved any daily-limit refusal | refuse before any work, say `limit.name()`. Not a failure. |
| `StartFailed::{Sealed, Misuse, Ledger}` | the cap ended / an undeclared payer / the ledger could not say | never read as "there is room". `Misuse` is a bug in the caller: log loudly. |
| `Stopped::Sealed` | the cap this call goes through ended | end this unit of work. Never a bug. |
| `Stopped::Cancelled` | cancelled before sending, $0 | end this unit. For `pay_once` the key now reads `Voided`. |
| `Stopped::LedgerDown { fault, id }` | the ledger could not answer | end this unit. For `pay_once`, try later with the SAME key. |
| `Stopped::TaskLost { id }` | the task carrying the call ended without answering (aborted, e.g. runtime shutdown) | end this unit. The call may have gone out: its row is closed Unknown by the task's guard or the app's sweep. For `pay_once`, read the key before sending again. |
| `Stopped::Misuse(m)` | a bug in the caller (bad hold, undeclared payer, key owned elsewhere) | log loudly |
| `AllowanceError::NumbersChanged` | opened before with another cap, nothing written | `grant` to add money |
| `CapError::KeyInUse` / `Sealed` | the work key is open / already ended | use a fresh `WorkKey` |
| `NestError::ExceedsParent` / `TooDeep` | sub-cap too big / more than three levels | ask for less / flatten |
| `OpenError::CapConflict` | payer declared with another day cap | `set_day_cap` to change it |
| `OpenError::MigrationMissing { name }` | the database holds budget's tables but not this build's latest step | run `budget::pg::migrate` (or the migration program) first. Nothing was written. |

`Stopped::is_bug()` is true for `Misuse` and for a `LedgerDown` whose fault is a bug; a seal, a cancel and a lost task are never one. `LedgerFault` has five variants, one per thing you do about it: `Unavailable` (stop spending, retry later under the same key, never report "$0 spent": a row may exist), `Busy` (retry later), `NotPermitted` (page an operator), `Bug` (stop and log) and `OutOfRange`. `LedgerFault::OutOfRange` is not a lost bill: the ledger's counters are exact sums, and the total you asked for is above `i64::MAX` micro-dollars, which no `Usd` can say (a read never clamps or wraps it). The full tables are in `budget-detail.md`.

## This won't compile, on purpose

Most mistakes are stopped by the compiler: 98 programs in `tests/ui` must fail with a recorded message, and 4 must pass. Rustdoc only checks that these three fail, not why, so each names its error and was checked against its fixed twin.

An effect through `pay` (a rerun would send it twice). E0271, `Kind == Repeatable` not met:

```rust,compile_fail,E0271
use budget::{CallCost, MeteredFailure, Effect, Metered, Price, Spend};

struct SmsSent;
impl Metered for SmsSent {
    type Kind = Effect;
    fn cost(&self) -> CallCost { CallCost::free() }
}

async fn send(spend: &Spend) {
    let _ = spend.pay(Price::lit("0.0079"), || async { Ok::<_, MeteredFailure<()>>(SmsSent) }).await;
}
```

A price of nothing (it would admit every call). E0080, "a price cannot be zero":

```rust,compile_fail,E0080
use budget::Price;

const FREE: Price = Price::lit("0");
let _ = FREE;
```

A closure that borrows (the call can outlive you). E0373, the closure may outlive the function. Add `move`:

```rust,compile_fail,E0373
use budget::{CallCost, MeteredFailure, MeteredReply, Price, Spend};

async fn go(spend: &Spend) {
    let prompt = String::from("hello");
    let _ = spend
        .pay(Price::lit("0.005"), || async { let _ = &prompt; Ok::<_, MeteredFailure<()>>(MeteredReply::new((), CallCost::unknown())) })
        .await;
}
```

## What it does NOT do

- It does not know prices. You tell it the hold. It does not call the provider, retry, or wait: your closure calls, and a retry is a second `pay`.
- It does not decide who may spend. The app maps its own nouns (a workspace, a search) onto `Payer` and `AllowanceKey`.
- It does not run or schedule work. The app starts attempts and runs the sweeps that close abandoned ones.
- It does not store results or receipts, only money rows. Keep `paid_ref` on your own rows. No money type has `serde`: a value crosses a wall as `.micro_usd()` (a `u64`; a `Usd` never exceeds `i64::MAX`, so it fits a `bigint` column) or `.uuid()`.
- It cannot stop a send that started before `pay`, and it cannot check your hold. A hold below the real cost is bounded and shown, not prevented.
- It cannot keep a pooled Postgres connection alive past the runtime that opened it. The outbox finishes a killed call's close through your pool, and a query on a connection whose runtime was shut down never completes. Run `pay` on the runtime that built the pool; if you shut a runtime down while the ledger lives (a runtime per job), warm the pool from a surviving runtime first or give that work its own ledger and pool.

## More

`docs/plans/v2/organs/budget-detail.md`, section "README detail (moved 2026-10-03)", holds what was cut from here: the long test examples, the estimated-cost hold (`Hold::split`), hedged reads, the row-side key code, the full error and `LedgerFault` tables, the guarantee checks and the speed numbers. The contract is `budget.contract.md`.
