//! Identity and the small checked values: ids, days, caps, and the seal words.

use chrono::NaiveDate;
#[cfg(any(feature = "pg", feature = "fakes"))]
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::usd::Usd;

/// The one error of every checked constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum BadValue {
    #[error("the nil uuid is not an id")]
    Nil,
    #[error("zero is not allowed here")]
    Zero,
    #[error("not a key budget minted: a reservation key comes from `ReservationId::for_new_row()` and nothing else")]
    NotMinted,
    #[error("a reference is 1 to 200 characters, each a letter, a digit or one of . _ : / # -")]
    NotAReference,
}

/// Namespace of every derived id: `v5(NAMESPACE_URL, "budget.ids")`. A literal, not a lazy static,
/// because a global in an organ is banned (tidy) and because this number is a wire format: changing
/// it renames every payer and every key. The test below recomputes it from the name.
const IDS_NS: Uuid = Uuid::from_u128(0xd45e_f353_51a8_565d_8668_419d_0039_56f2);

/// `v5(NAMESPACE_URL, "budget.retry")`: the namespace of `ReservationId::successor`.
#[cfg(any(feature = "pg", feature = "fakes"))]
const RETRY_NS: Uuid = Uuid::from_u128(0x4106_39fa_fdbc_5f0f_8728_69ca_fa1d_db90);

/// `v5(NAMESPACE_URL, "budget.minted")`: the namespace of the check tag every minted
/// `ReservationId` carries in its last four bytes.
const MINT_NS: Uuid = Uuid::from_u128(0x90ac_c320_91c9_5f2b_900c_5a02_ac04_7a2d);

/// A noun the APP already stores under an id that does not change between runs: a workspace, a
/// search, a payment. `Payer::of`, `AllowanceKey::of` and `IdemKey::of` take one and nothing
/// else, so a fresh random uuid per attempt (a new allowance for every retry: a crash loop that
/// spends N allowances) is not a call that compiles.
///
/// The orphan rule is the lock: an app cannot implement this for `Uuid` or `String`, only for a
/// type of its own, so the line that says "this id is stable" is written once, on a named type.
/// Implement it for an attempt id and you have written a lie in a place a reviewer can grep.
pub trait Noun {
    /// The same noun gives the same id on every run.
    fn noun_id(&self) -> Uuid;
}

/// `v5(IDS_NS, family ++ input)`: the input bytes AS GIVEN (no trim, no case fold), so one input
/// in two families is two ids and a nil or odd input is still a valid id.
fn derive(family: &str, input: &[u8]) -> Uuid {
    let mut bytes = Vec::with_capacity(family.len() + input.len());
    bytes.extend_from_slice(family.as_bytes());
    bytes.extend_from_slice(input);
    Uuid::new_v5(&IDS_NS, &bytes)
}

/// Encodes and decodes a uuid newtype as a column (feature `pg` only). Decoding goes through the
/// type's own `from_column`, so a column can never smuggle in a value the constructors refuse.
#[cfg(feature = "pg")]
macro_rules! mod_sqlx {
    ($name:ident) => {
        impl sqlx::Type<sqlx::Postgres> for $name {
            fn type_info() -> sqlx::postgres::PgTypeInfo {
                <Uuid as sqlx::Type<sqlx::Postgres>>::type_info()
            }
        }
        impl<'q> sqlx::Encode<'q, sqlx::Postgres> for $name {
            fn encode_by_ref(
                &self,
                buf: &mut sqlx::postgres::PgArgumentBuffer,
            ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
                <Uuid as sqlx::Encode<'q, sqlx::Postgres>>::encode_by_ref(&self.0, buf)
            }
        }
        impl<'r> sqlx::Decode<'r, sqlx::Postgres> for $name {
            fn decode(v: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
                let u = <Uuid as sqlx::Decode<'r, sqlx::Postgres>>::decode(v)?;
                $name::from_column(u).map_err(Into::into)
            }
        }
    };
}

/// An id the LEDGER holds, read back from a column: any non-nil uuid. Crate-private: a cap is
/// NAMED to the app by its key (`AllowanceKey`, `WorkKey`), once, and the stored id is derived from
/// that key inside budget, so there is no second name for the app to hold.
#[cfg(any(feature = "pg", feature = "fakes"))]
macro_rules! uuid_id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub(crate) struct $name(Uuid);
        impl $name {
            pub(crate) fn uuid(self) -> Uuid { self.0 }
        }
        #[cfg(feature = "pg")]
        impl $name {
            pub(crate) fn from_column(u: Uuid) -> Result<Self, BadValue> {
                if u.is_nil() { Err(BadValue::Nil) } else { Ok($name(u)) }
            }
        }
        #[cfg(feature = "pg")]
        mod_sqlx!($name);
    };
}

/// An id DERIVED from the app's own noun: `v5(IDS_NS, family ++ bytes)`, so it is infallible and
/// never nil. A column that holds one is read back as it was derived.
macro_rules! derived_id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);
        impl $name {
            pub fn uuid(self) -> Uuid { self.0 }
            #[cfg(feature = "pg")]
            pub(crate) fn from_column(u: Uuid) -> Result<Self, BadValue> {
                if u.is_nil() { Err(BadValue::Nil) } else { Ok($name(u)) }
            }
        }
        #[cfg(feature = "pg")]
        mod_sqlx!($name);
    };
}

derived_id!(
    /// A capped payer, spent from only through an allowance. The app's noun, mapped once.
    Payer
);
derived_id!(
    /// A payer spent from directly, bounded by its day cap alone (sign-in SMS).
    AmbientPayer
);
derived_id!(
    /// One piece of work under an allowance. For `with_work` it is ONE attempt: FRESH per attempt (a
    /// `WorkKey::from(Uuid::new_v4())` minted where the attempt starts), and a reused one is `Sealed`/`KeyInUse`.
    /// For `Allowance::work` and `Work::cap` it is saved by the caller and used again by each recovering worker.
    WorkKey
);
derived_id!(
    /// ONE unit of money (a search). Stable across reruns: the allowance is idempotent on it. Derive
    /// it from the search's own id, never a new random one per attempt (each would get a full
    /// allowance) and never one constant for every search (they would share one).
    AllowanceKey
);
derived_id!(
    /// The allowance a key names: derived from the key, never chosen. Public so the activity can say which allowance a bill was taken
    /// from; no caller can build one, only read the uuid of one it was handed and join it to what the ledger stores under it.
    AllowanceId
);
#[cfg(any(feature = "pg", feature = "fakes"))]
uuid_id!(
    /// A cap's row: a root cap's is derived from its `WorkKey`; a callback child's is minted here; a named
    /// child's is derived from its parent and its key.
    MeterId
);

#[cfg(any(feature = "pg", feature = "fakes"))]
impl MeterId {
    /// Resolve the same sequence of named caps as Work::cap, without opening any of them.
    pub(crate) fn named_path(root: WorkKey, children: &[WorkKey]) -> MeterId {
        children.iter().fold(root.meter(), MeterId::of_child)
    }

    /// A nested cap's id: minted inside budget (its owner is its allowance's, so no key names it).
    pub(crate) fn mint() -> MeterId {
        MeterId(Uuid::new_v4())
    }

    /// A named child's id. The parent is part of it, so one key under two parents is two scopes, and the
    /// family keeps it from ever being a root's id.
    pub(crate) fn of_child(parent: MeterId, key: &WorkKey) -> MeterId {
        let mut pair = Vec::with_capacity(32);
        pair.extend_from_slice(parent.0.as_bytes());
        pair.extend_from_slice(key.0.as_bytes());
        MeterId(derive("child-meter:", &pair))
    }
}

/// WorkKey is the one id a FRESH random uuid is right for: one attempt, one key, ended once. Named work keeps the uuid
/// it was given, so a retry that makes a new one is new work.
impl From<Uuid> for WorkKey {
    fn from(u: Uuid) -> Self {
        WorkKey(derive("work:", u.as_bytes()))
    }
}

impl Payer {
    /// The app's noun (a workspace) mapped to its day counter. Stable by type: a payer minted
    /// from a random uuid at boot would start every restart with an empty counter.
    pub fn of(n: &impl Noun) -> Self {
        Payer(derive("payer:", n.noun_id().as_bytes()))
    }

    /// A payer that exists once for the whole app. A literal, so it cannot be a runtime-random
    /// string.
    pub fn named(name: &'static str) -> Self {
        Payer(derive("payer:", name.as_bytes()))
    }

    #[cfg(feature = "fakes")]
    pub(crate) fn from_test_uuid(u: Uuid) -> Self {
        Payer(derive("payer:", u.as_bytes()))
    }
}

impl AmbientPayer {
    /// A literal, so a runtime-random name (a new day counter every boot) does not compile.
    pub fn named(name: &'static str) -> Self {
        AmbientPayer(derive("payer-ambient:", name.as_bytes()))
    }

    #[cfg(feature = "fakes")]
    pub(crate) fn from_test_name(name: &str) -> Self {
        AmbientPayer(derive("payer-ambient:", name.as_bytes()))
    }
}

impl WorkKey {
    /// The suite's stable names for attempts that must meet again; an app has `From<Uuid>` only.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn from_test_name(name: &str) -> Self {
        WorkKey(derive("work:", name.as_bytes()))
    }

    /// The root cap this key opens: derived, so a read needs no lookup.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn meter(&self) -> MeterId {
        MeterId(derive("meter:", self.0.as_bytes()))
    }
}

impl AllowanceKey {
    /// The unit of money's noun (a search). The same noun on a rerun is the same allowance; there
    /// is no way in from a bare uuid, so "a new allowance per attempt" has no spelling.
    pub fn of(n: &impl Noun) -> Self {
        AllowanceKey(derive("allowance-key:", n.noun_id().as_bytes()))
    }

    /// One unit of money for the whole app (a backfill budget). A literal for the same reason as
    /// `Payer::named`.
    pub fn named(name: &'static str) -> Self {
        AllowanceKey(derive("allowance-key:", name.as_bytes()))
    }

    #[cfg(feature = "fakes")]
    pub(crate) fn from_test_uuid(u: Uuid) -> Self {
        AllowanceKey(derive("allowance-key:", u.as_bytes()))
    }

    /// The allowance this key names: derived, so a read needs no lookup.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn allowance(&self) -> AllowanceId {
        AllowanceId(derive("allowance:", self.0.as_bytes()))
    }
}

/// What reads take: either kind of payer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnyPayer {
    Capped(Payer),
    Ambient(AmbientPayer),
}

impl AnyPayer {
    pub fn uuid(self) -> Uuid {
        match self {
            AnyPayer::Capped(p) => p.uuid(),
            AnyPayer::Ambient(p) => p.uuid(),
        }
    }
}

impl From<Payer> for AnyPayer {
    fn from(p: Payer) -> Self {
        AnyPayer::Capped(p)
    }
}

impl From<AmbientPayer> for AnyPayer {
    fn from(p: AmbientPayer) -> Self {
        AnyPayer::Ambient(p)
    }
}

/// A NAME the caller owns for `pay_once`; `pay` mints its own and returns it in `paid_ref`.
///
/// Every id a caller can BUILD is one budget minted: 12 random bytes and a 4-byte tag over them
/// (`MINT_NS`). `from_uuid` checks the tag, so a constant, a nil, a search id or any uuid the
/// organ did not mint is `BadValue::NotMinted`. That is what stops `from_uuid(CONSTANT)` from
/// giving two different effects one key, where the second would be answered "already done" and
/// never sent. An id read back from the ledger's own column is taken as stored (a replayed v1
/// row carries an old uuid), through the crate-private `from_column`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReservationId(Uuid);

/// The last four bytes of a minted id: a keyed digest of the first twelve.
fn mint_tag(head: &[u8]) -> [u8; 4] {
    let d = Uuid::new_v5(&MINT_NS, head);
    let b = d.as_bytes();
    [b[0], b[1], b[2], b[3]]
}

fn assemble(head: &[u8; 12]) -> Uuid {
    let mut out = [0u8; 16];
    out[..12].copy_from_slice(head);
    out[12..].copy_from_slice(&mint_tag(head));
    Uuid::from_bytes(out)
}

impl ReservationId {
    /// An organ that owns a stable key mints it ONCE, in the same step that inserts its row.
    pub fn for_new_row() -> Self {
        ReservationId::mint()
    }

    /// Reads a key back from the organ's own row. Only an id `for_new_row` (or `successor`)
    /// produced passes.
    pub fn from_uuid(u: Uuid) -> Result<Self, BadValue> {
        if u.is_nil() {
            return Err(BadValue::Nil);
        }
        let b = u.as_bytes();
        if b[12..] == mint_tag(&b[..12]) {
            Ok(ReservationId(u))
        } else {
            Err(BadValue::NotMinted)
        }
    }

    pub fn uuid(self) -> Uuid {
        self.0
    }

    /// An id the LEDGER holds, taken as stored (nil is still refused).
    #[cfg(any(feature = "pg", feature = "contract-suite"))]
    pub(crate) fn from_column(u: Uuid) -> Result<Self, BadValue> {
        if u.is_nil() {
            Err(BadValue::Nil)
        } else {
            Ok(ReservationId(u))
        }
    }

    /// The ONE key a retry uses after `Prior::Voided`. Pure and deterministic: never equal to
    /// `self`; every racer that meets `Voided` on `k` gets the same value. Crate-private: the
    /// only way to a successor is `Prior::Voided { retry_under }`, so it cannot be asked of a row
    /// that is not voided (a double send) or lost (a resend of an effect that happened).
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn successor(self) -> ReservationId {
        let d = Uuid::new_v5(&RETRY_NS, self.0.as_bytes());
        let mut head = [0u8; 12];
        head.copy_from_slice(&d.as_bytes()[..12]);
        ReservationId(assemble(&head))
    }

    /// A fresh id: random head, valid tag.
    pub(crate) fn mint() -> Self {
        let r = Uuid::new_v4();
        let mut head = [0u8; 12];
        head.copy_from_slice(&r.as_bytes()[..12]);
        ReservationId(assemble(&head))
    }
}

/// The id of a past call recorded as a REPLAY (app tooling, v1 history): any non-nil uuid, because
/// the call it names was not minted here. Only `ReplayLedger::record_replay` takes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReplayId(Uuid);

impl ReplayId {
    pub fn from_uuid(u: Uuid) -> Result<Self, BadValue> {
        if u.is_nil() {
            Err(BadValue::Nil)
        } else {
            Ok(ReplayId(u))
        }
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn reservation(self) -> ReservationId {
        ReservationId(self.0)
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn of_reservation(r: ReservationId) -> ReplayId {
        ReplayId(r.0)
    }
}

/// ONE line of a wallet: the money set aside for one piece of work. The caller names it with the id of that piece of work, so the line is
/// found again from the work and never from a number budget handed back. Any non-nil uuid, because budget stores it and never reads what
/// it means; it is not derived (a line's id IS the id of the request it was set aside for, so a derivation would be a second name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LineId(Uuid);

impl LineId {
    pub fn from_uuid(u: Uuid) -> Result<Self, BadValue> {
        if u.is_nil() {
            Err(BadValue::Nil)
        } else {
            Ok(LineId(u))
        }
    }

    pub fn uuid(self) -> Uuid {
        self.0
    }
}

/// The whole of what one `set_aside_in` set aside: a request, a search with its slots, a turn. Budget stores it beside every line of the
/// set-aside and never reads its meaning; the activity hands it back so the caller can say what each line was for. Any non-nil uuid, as
/// `LineId` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnitId(Uuid);

impl UnitId {
    pub fn from_uuid(u: Uuid) -> Result<Self, BadValue> {
        if u.is_nil() {
            Err(BadValue::Nil)
        } else {
            Ok(UnitId(u))
        }
    }

    pub fn uuid(self) -> Uuid {
        self.0
    }
}

#[cfg(feature = "pg")]
impl LineId {
    pub(crate) fn from_column(u: Uuid) -> Result<Self, BadValue> {
        Self::from_uuid(u)
    }
}

#[cfg(feature = "pg")]
impl UnitId {
    pub(crate) fn from_column(u: Uuid) -> Result<Self, BadValue> {
        Self::from_uuid(u)
    }
}

#[cfg(feature = "pg")]
mod_sqlx!(LineId);
#[cfg(feature = "pg")]
mod_sqlx!(UnitId);

/// What an operator typed beside a top-up (`--ref`), kept as typed. An IDENTIFIER and not prose: a top-up is never changed or deleted
/// and the customer reads its reference, so a newline or markup typed here would be there for good. 1 to 200 characters, each a letter,
/// a digit or one of `. _ : / # -` (the table's CHECK is the database's side of this rule).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reference(String);

impl Reference {
    pub fn new(s: &str) -> Result<Reference, BadValue> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '#' | '-');
        if (1..=200).contains(&s.len()) && s.chars().all(allowed) {
            Ok(Reference(s.to_owned()))
        } else {
            Err(BadValue::NotAReference)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(feature = "pg")]
mod_sqlx!(ReservationId);

/// Proof the LEDGER acknowledged a reservation under this id. Only budget builds one. It proves a
/// row exists, not that it is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaidRef(ReservationId);

impl PaidRef {
    pub fn id(self) -> ReservationId {
        self.0
    }

    pub fn uuid(self) -> Uuid {
        self.0.uuid()
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn new(id: ReservationId) -> Self {
        PaidRef(id)
    }
}

code_enum! {
    /// Why a cap ended: its closure returned, or the app's sweep sealed it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SealReason {
        Finished => "finished",
        Swept => "swept",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeterState {
    Open,
    Sealed(SealReason),
}

/// A UTC day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Day(NaiveDate);

impl Day {
    /// Crate-private: a day built from a wall clock the app owns (`Utc::now()`) is a day the
    /// ledger's injected clock may disagree with, and a read of it is a silent $0. The app names
    /// a calendar date (`from_ymd`) or reads `Today.day` and steps from it.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn of(t: DateTime<Utc>) -> Day {
        Day(t.date_naive())
    }

    /// The day a stored `date` names, for the wallet's day totals: the ledger's own SQL decided it, so no wall clock is involved.
    #[cfg(feature = "pg")]
    pub(crate) fn of_date(d: NaiveDate) -> Day {
        Day(d)
    }

    /// The day before; `None` at the start of the calendar.
    pub fn pred(self) -> Option<Day> {
        self.0.pred_opt().map(Day)
    }

    pub fn from_ymd(y: i32, m: u32, d: u32) -> Option<Day> {
        NaiveDate::from_ymd_opt(y, m, d).map(Day)
    }

    pub fn date(self) -> NaiveDate {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayCap {
    /// Hard admission ceiling on settled, held and unknown costs for the UTC reservation day.
    /// Actual provider charges above their holds remain recorded in full.
    /// `Limited(0)` is a paused payer; no number never means "no cap".
    Limited(Usd),
    /// Still keeps counters.
    Unmetered,
}

/// An amount of money that is only ever added: > 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cap(Usd);

impl Cap {
    pub fn new(u: Usd) -> Result<Cap, BadValue> {
        if u == Usd::ZERO {
            Err(BadValue::Zero)
        } else {
            Ok(Cap(u))
        }
    }

    pub fn usd(self) -> Usd {
        self.0
    }
}

/// The idempotency key of ONE grant: derived from the noun the grant is FOR (a payment, an
/// approved top-up), so a retry of the same grant carries the same key and is a replay. A random
/// key per retry would add the money again on every retry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdemKey(String);

impl IdemKey {
    pub fn of(n: &impl Noun) -> IdemKey {
        IdemKey(derive("idem:", n.noun_id().as_bytes()).to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(feature = "fakes")]
    pub(crate) fn from_test_uuid(u: Uuid) -> IdemKey {
        IdemKey(derive("idem:", u.as_bytes()).to_string())
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn from_test_name(name: &str) -> IdemKey {
        IdemKey(derive("idem:", name.as_bytes()).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespaces_are_the_names_they_claim() {
        assert_eq!(IDS_NS, Uuid::new_v5(&Uuid::NAMESPACE_URL, b"budget.ids"));
        assert_eq!(
            RETRY_NS,
            Uuid::new_v5(&Uuid::NAMESPACE_URL, b"budget.retry")
        );
        assert_eq!(
            MINT_NS,
            Uuid::new_v5(&Uuid::NAMESPACE_URL, b"budget.minted")
        );
    }

    #[test]
    fn derived_ids_are_stable_untrimmed_and_family_separated() {
        struct N(Uuid);
        impl Noun for N {
            fn noun_id(&self) -> Uuid {
                self.0
            }
        }
        let u = Uuid::from_u128(7);
        let n = N(u);
        assert_ne!(Payer::of(&n).uuid(), WorkKey::from(u).uuid());
        assert_ne!(WorkKey::from(u).uuid(), AllowanceKey::of(&n).uuid());
        assert_ne!(AmbientPayer::named("x").uuid(), Payer::of(&n).uuid());
        assert_ne!(
            WorkKey::from(Uuid::from_u128(1)).meter().uuid(),
            AllowanceKey::named("a").allowance().uuid()
        );
        assert!(!Payer::of(&N(Uuid::nil())).uuid().is_nil());
    }

    #[test]
    fn successor_is_pure_and_never_the_key() {
        let k = ReservationId::for_new_row();
        assert_eq!(
            ReservationId::from_uuid(k.successor().uuid()),
            Ok(k.successor())
        );
        assert_eq!(k.successor(), k.successor());
        assert_ne!(k.successor(), k);
        assert_ne!(k.successor().successor(), k.successor());
    }
}
