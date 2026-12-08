//! What a call is and what it cost: the vendor traits, the opaque cost carriers, and the receipt
//! types a paid call returns.

use std::fmt;

use crate::ids::{PaidRef, ReservationId};
use crate::usd::{Hold, Price, Usd};

/// A reply's cost, opaque: no variant to match, no number to get wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallCost(CallRepr);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CallRepr {
    /// Provider-stated, non-zero.
    Stated(Usd),
    /// The organ's own flat list price; settled as stated, stored and counted as listed.
    Listed(Price),
    Free,
    Unknown,
}

impl CallCost {
    /// The PROVIDER stated this non-zero cost in this response. `stated(Usd::ZERO) == unknown()`:
    /// a computed zero is never a zero.
    pub fn stated(u: Usd) -> CallCost {
        if u == Usd::ZERO {
            tracing::warn!("CallCost::stated(ZERO) is unknown(): only free() is a zero");
            return CallCost(CallRepr::Unknown);
        }
        CallCost(CallRepr::Stated(u))
    }

    /// The vendor bills a flat LIST price and the response states none.
    pub fn at_price(p: Price) -> CallCost {
        CallCost(CallRepr::Listed(p))
    }

    /// The provider stated "no charge". The ONLY zero: a missing usage field is `unknown()`, never
    /// `free()` (that row would read Stated $0.00 and the money would be invisible).
    pub fn free() -> CallCost {
        CallCost(CallRepr::Free)
    }

    /// May have been sent, answer lost, cut, opaque 5xx, usage field missing: counted at its hold.
    pub fn unknown() -> CallCost {
        CallCost(CallRepr::Unknown)
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn kind(self) -> CostKind {
        match self.0 {
            CallRepr::Stated(u) => CostKind::Stated {
                cost: u,
                listed: false,
            },
            CallRepr::Listed(p) => CostKind::Stated {
                cost: p.usd(),
                listed: true,
            },
            CallRepr::Free => CostKind::Stated {
                cost: Usd::ZERO,
                listed: false,
            },
            CallRepr::Unknown => CostKind::Unknown,
        }
    }
}

/// A vendor's own documented statement that a request it refused was NOT acted on: nothing was sent,
/// nothing was charged. It is the only way to a free error (`FailCost::not_acted_on`), and it names
/// who said so and where, so a reader of the adapter can check the claim against the vendor's page.
/// Budget cannot know what any vendor does with a 4xx; the adapter that wrote this proof can, and
/// owns the claim. No status code, timeout or message converts into one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NotActedOn {
    vendor: &'static str,
    documented_in: &'static str,
}

impl NotActedOn {
    /// For consts: `NotActedOn::documented("twilio", "twilio.com/docs/api/errors (4xx: not queued)")`.
    /// An empty vendor or an empty source is a COMPILE error in a const (a startup panic in a `let`):
    /// a proof that names nobody proves nothing.
    pub const fn documented(vendor: &'static str, documented_in: &'static str) -> NotActedOn {
        if vendor.is_empty() {
            panic!("NotActedOn::documented: the vendor is empty");
        }
        if documented_in.is_empty() {
            panic!("NotActedOn::documented: the source of the claim is empty");
        }
        NotActedOn {
            vendor,
            documented_in,
        }
    }

    pub fn vendor(&self) -> &'static str {
        self.vendor
    }

    pub fn documented_in(&self) -> &'static str {
        self.documented_in
    }
}

/// An error's cost, opaque. No `at_price`: a failed call never claims a list price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FailCost(FailRepr);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FailRepr {
    Stated(Usd),
    /// "Nothing happened", and the vendor's own documentation says so: the proof stays on the value.
    NotActedOn(NotActedOn),
    Unknown,
}

impl FailCost {
    pub fn stated(u: Usd) -> FailCost {
        if u == Usd::ZERO {
            tracing::warn!("FailCost::stated(ZERO) is unknown(): only free() is a zero");
            return FailCost(FailRepr::Unknown);
        }
        FailCost(FailRepr::Stated(u))
    }

    /// The vendor's own documented statement that this refusal did nothing and costs nothing. On an
    /// Err this also says "the effect did not happen": a keyed retry then reads Voided and SENDS
    /// AGAIN, so the only thing budget accepts is a `NotActedOn` proof. There is no way to derive one
    /// from a status code, a timeout, a 5xx or a 2xx: those carry no such statement and are
    /// `unknown()` (counted at their hold), never a zero.
    pub fn not_acted_on(proof: NotActedOn) -> FailCost {
        FailCost(FailRepr::NotActedOn(proof))
    }

    pub fn unknown() -> FailCost {
        FailCost(FailRepr::Unknown)
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn kind(self) -> CostKind {
        match self.0 {
            FailRepr::Stated(u) => CostKind::Stated {
                cost: u,
                listed: false,
            },
            FailRepr::NotActedOn(_) => CostKind::Stated {
                cost: Usd::ZERO,
                listed: false,
            },
            FailRepr::Unknown => CostKind::Unknown,
        }
    }
}

/// What the engine reads out of either cost carrier.
#[cfg(any(feature = "pg", feature = "fakes"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CostKind {
    Stated { cost: Usd, listed: bool },
    Unknown,
}

mod kind {
    pub trait Sealed {}
}

/// Which verb a reply type goes through: `Repeatable` (a read; `pay`) or `Effect` (a side effect;
/// `pay_once`). Sealed: only those two exist.
pub trait ReplyKind: kind::Sealed {}

/// A reply that is harmless to repeat (a read, a completion, a geocode): `pay` takes only these.
/// A marker, never implemented: a reply type names it once, as `type Kind = Repeatable;`.
#[derive(Debug, Clone, Copy)]
pub enum Repeatable {}

/// A reply whose repeat is not harmless (send, charge, post): `pay_once` takes only these. Its
/// `cost()` should be `stated()` or `at_price()`: an Ok effect reply whose cost is `unknown()`
/// reads `Undecided(Unknown)` to every retry.
#[derive(Debug, Clone, Copy)]
pub enum Effect {}

impl kind::Sealed for Repeatable {}
impl kind::Sealed for Effect {}
impl ReplyKind for Repeatable {}
impl ReplyKind for Effect {}

/// Implemented by the organ, ONCE PER VENDOR, on a REPLY type. No blanket impl, no default.
///
/// `Kind` is the verb, and a type has ONE `Metered` impl, so one kind: a reply cannot be both
/// `Repeatable` and `Effect` (two impls of one trait for one type do not compile). That is what
/// stops an effect from being passed to `pay`, where a crash and a rerun would send it twice.
pub trait Metered {
    type Kind: ReplyKind;
    fn cost(&self) -> CallCost;
}

/// Implemented on an ERROR type. `FailCost` has no `at_price`.
pub trait MeteredErr {
    fn cost(&self) -> FailCost;
}

/// Metered-error carrier for a type you do not own: a PURE COST CARRIER, `MeteredErr` and nothing
/// else; never a reply, never Repeatable or Effect.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeteredFailure<T>(T, FailCost);

impl<T> MeteredFailure<T> {
    /// ONE constructor: the cost is a `FailCost`, built the one way `FailCost` is built, so a new
    /// way to cost a failure is added there and nowhere else.
    pub fn new(value: T, cost: FailCost) -> Self {
        MeteredFailure(value, cost)
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> MeteredErr for MeteredFailure<T> {
    fn cost(&self) -> FailCost {
        self.1
    }
}

impl<T: fmt::Display> fmt::Display for MeteredFailure<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: std::error::Error> std::error::Error for MeteredFailure<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Metered + Repeatable carrier for a foreign READ reply: the named opt-in to `pay`. A foreign
/// EFFECT reply is wrapped in the organ's OWN type, which implements `Effect`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MeteredReply<T>(T, CallCost);

impl<T> MeteredReply<T> {
    /// ONE constructor: the cost is a `CallCost`, built the one way `CallCost` is built.
    pub fn new(value: T, cost: CallCost) -> Self {
        MeteredReply(value, cost)
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Metered for MeteredReply<T> {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        self.1
    }
}

/// The receipt of a paid call that ran. `Debug` without requiring `T: Debug`.
pub struct Billed<T> {
    pub value: T,
    pub paid_ref: PaidRef,
}

impl<T> fmt::Debug for Billed<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Billed")
            .field("paid_ref", &self.paid_ref)
            .finish_non_exhaustive()
    }
}

/// `#[must_use]`. No Deref, no `into_value`, no unwrap-style accessor: the only way to the value
/// is `sent()`, which hands back the `Skipped` arm to handle.
#[must_use = "a Once::Skipped means the call did NOT run under this call; handle it"]
pub enum Once<T> {
    Sent(Billed<T>),
    /// A row already sat under the key, so `call` was never invoked. NOT a success: whether the
    /// effect happened is in `prior` (`Billed` yes; `Voided` no, retry; `Undecided` unknown).
    Skipped(Skipped),
}

impl<T> Once<T> {
    pub fn sent(self) -> Result<Billed<T>, Skipped> {
        match self {
            Once::Sent(b) => Ok(b),
            Once::Skipped(u) => Err(u),
        }
    }
}

impl<T> fmt::Debug for Once<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Once::Sent(b) => f.debug_tuple("Sent").field(b).finish(),
            Once::Skipped(u) => f.debug_tuple("Skipped").field(u).finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Skipped {
    pub paid_ref: PaidRef,
    pub prior: Prior,
}

/// What is under your key, read from the row as it is NOW (a late settle can change it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Prior {
    /// The call returned Ok, was paid (0 for free) AND a caller took the reply: done.
    Billed(Usd),
    /// Provably NOT done. Retry under `retry_under` (= key.successor()), the ONE key every racer
    /// computes.
    Voided { retry_under: ReservationId },
    /// Do NOT resend automatically.
    Undecided(Undecided),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Undecided {
    /// A live call holds the key: ask again later.
    InFlight,
    /// May have been sent; no result was recorded, or an Ok reply came with no stated cost. `bound`
    /// is the hold the call was admitted under.
    Unknown { bound: Hold },
    /// Returned Ok, paid (0 for free), the caller was dropped before it took the reply.
    Unclaimed(Usd),
    /// Returned Err and may have had effect (billed, or cost unknown).
    Failed(ErrCost),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrCost {
    Billed(Usd),
    Unknown { bound: Hold },
}
