//! Who may act for named work. A worker that lost its work must not buy, open or close anything for it, so every
//! such step checks ownership first, in the same atomic step as the money: one transaction on Postgres, one mutex
//! on the fake. An [`Authority`] is made by the backend it belongs to, so the check always runs where the money is.
//!
//! budget never learns what owning work means: the caller's [`crate::pg::PurchaseAuthority`] answers. On the fake
//! the state is a test's switch ([`crate::fakes::AuthorityControl`]), and it stands for no real lease.

use std::fmt;
#[cfg(feature = "pg")]
use std::sync::Arc;

#[cfg(feature = "fakes")]
use crate::errors::AuthorityFailed;

/// One worker's right to act for named work. Clone, Send, Sync, and no public constructor: `budget::pg::authority`
/// or `FakeLedger::authority` makes one. An old worker's clone stays that worker's: it never picks up a
/// replacement's right.
#[derive(Clone)]
pub struct Authority(pub(crate) Kind);

#[derive(Clone)]
pub(crate) enum Kind {
    #[cfg(feature = "pg")]
    Postgres(Arc<dyn crate::pg::PurchaseAuthority>),
    #[cfg(feature = "fakes")]
    Fake(crate::fakes::AuthorityId),
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Authority(..)")
    }
}

/// An authority handed to a ledger it does not belong to: no check can run, so nothing may go ahead. Only `fakes` makes
/// this reachable: with `pg` alone there is one kind of authority.
#[cfg(feature = "fakes")]
pub(crate) fn foreign() -> AuthorityFailed {
    AuthorityFailed::CheckFailed {
        reason: "this authority belongs to another ledger".to_owned(),
    }
}
