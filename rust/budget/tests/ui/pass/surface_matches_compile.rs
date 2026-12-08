#![deny(unused_must_use)]
use budget::*;

// Every plain-data value is Clone + PartialEq + Eq + Hash.
fn plain<T: Clone + PartialEq + Eq + std::hash::Hash + std::fmt::Debug>() {}
fn copy<T: Copy>() {}

#[derive(Debug)]
struct NotDebug;

fn _statics() {
    plain::<Usd>(); plain::<Price>(); plain::<CallCost>(); plain::<FailCost>(); plain::<NotActedOn>(); copy::<NotActedOn>(); plain::<Hold>();
    plain::<Split>(); plain::<Exhausted>(); plain::<Limit>(); plain::<Stopped>();
    plain::<Skipped>(); plain::<Prior>(); plain::<Undecided>(); plain::<ErrCost>(); plain::<SealReason>();
    plain::<Misuse>(); plain::<LedgerFault>(); plain::<Sum>(); plain::<Spent>(); plain::<PaidRef>();
    plain::<ReservationId>(); plain::<MissFactor>();
    copy::<Usd>(); copy::<Price>(); copy::<Hold>(); copy::<Sum>(); copy::<CallCost>();
    plain::<budget::ledger::Day>(); plain::<budget::ledger::MeterState>(); plain::<budget::ledger::WorkKey>();
    copy::<budget::ledger::WorkKey>(); copy::<budget::ledger::AllowanceKey>(); copy::<budget::ledger::Payer>();
    plain::<budget::ledger::Pending>(); plain::<budget::ledger::Charge>();
}

// Billed and Once print without T: Debug, so unwrap_err works on any reply type.
fn _debug(b: Billed<std::convert::Infallible>, o: Once<u8>) {
    let _ = format!("{b:?} {o:?}");
}

// A match on each outcome enum, with the exact arm count and no wildcard, compiles.
fn _arms(e: PayError<u8>, s: Stopped, p: Prior, u: Undecided, m: Misuse, n: NestError, sp: Spent, sum: Sum, f: LedgerFault) {
    // Five variants, one per thing a caller DOES about a ledger fault; a sixth would be a compile error here.
    match f { LedgerFault::Unavailable => {}, LedgerFault::Busy { .. } => {}, LedgerFault::NotPermitted => {}, LedgerFault::OutOfRange { .. } => {}, LedgerFault::Bug { .. } => {} }
    match e { PayError::OutOfMoney(_) => {}, PayError::Stopped(_) => {}, PayError::Call { .. } => {} }
    match s { Stopped::Sealed { .. } => {}, Stopped::Cancelled => {}, Stopped::LedgerDown { .. } => {}, Stopped::TaskLost { .. } => {}, Stopped::Misuse(_) => {}, Stopped::Authority(_) => {} }
    match p { Prior::Billed(_) => {}, Prior::Voided { .. } => {}, Prior::Undecided(_) => {} }
    match u { Undecided::InFlight => {}, Undecided::Unknown { .. } => {}, Undecided::Unclaimed(_) => {}, Undecided::Failed(_) => {} }
    match m { Misuse::UnknownPayer { .. } => {}, Misuse::KeyIsReplay { .. } => {}, Misuse::KeyOwnedElsewhere { .. } => {}, Misuse::BadHold(_) => {} }
    match n { NestError::NotUnderCap => {}, NestError::ExceedsParent { .. } => {}, NestError::TooDeep => {}, NestError::Sealed { .. } => {}, NestError::Authority(_) => {}, NestError::Ledger(_) => {} }
    match sp { Spent::Sealed(_) => {}, Spent::Unread { .. } => {} }
    match sum { Sum::Final { .. } => {}, Sum::Open { .. } => {} }
}

// `?` on a HoldError inside a function returning PayError<E> compiles for any E.
fn _question_mark(q: Usd) -> Result<Hold, PayError<NotDebug>> where NotDebug: std::fmt::Debug {
    let p = Price::new(q)?;
    let h = Hold::split(Split { estimated: q, enforced: Usd::ZERO, miss: MissFactor::from_per_mille(0) })?;
    let _ = h;
    Ok(p.into())
}

// A price table is a const, written once.
const PRICE: Price = Price::lit("0.005");
const MISS: MissFactor = MissFactor::from_per_mille(150);

// The app-side errors have exactly their arms (matches with no wildcard).
fn _app_arms(c: budget::ledger::CapError, a: budget::ledger::AllowanceError, o: budget::ledger::OpenError) {
    use budget::ledger::OpenError;
    match o { OpenError::SettleNotBelowPool { .. } => {}, OpenError::RetryBackwards { .. } => {}, OpenError::OutboxStart => {}, OpenError::MigrationMissing { .. } => {}, OpenError::CapConflict(_) => {}, OpenError::Ledger(_) => {} }
    match c { budget::ledger::CapError::KeyInUse => {}, budget::ledger::CapError::Sealed { .. } => {}, budget::ledger::CapError::Ledger(_) => {} }
    match a {
        budget::ledger::AllowanceError::UnknownPayer(_) => {}, budget::ledger::AllowanceError::OwnerMismatch { .. } => {},
        budget::ledger::AllowanceError::NumbersChanged { .. } => {}, budget::ledger::AllowanceError::Ledger(_) => {},
        budget::ledger::AllowanceError::ModeConflict { .. } => {},
    }
}

fn main() { let _ = (PRICE, MISS); }
