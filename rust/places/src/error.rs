/// The schema or table could not be brought up.
#[derive(Debug, thiserror::Error)]
pub enum MigrateFailed {
    #[error("places migration failed: {0}")]
    Db(#[source] sqlx::Error),
    /// A body in `lookup_cache` could not be parsed during the one-time known_area backfill.
    /// The row's cache key identifies which response is corrupt or in an unexpected shape.
    #[error("places migration failed: cache row {key:?} could not be parsed: {error}")]
    CacheParse {
        key: String,
        error: crate::mapbox::ParseFailed,
    },
}

impl From<sqlx::Error> for MigrateFailed {
    fn from(e: sqlx::Error) -> Self { Self::Db(e) }
}

/// A candidate could not be saved.
#[derive(Debug, thiserror::Error)]
#[error("places save failed: {0}")]
pub struct SaveFailed(#[source] pub(crate) sqlx::Error);

/// A place could not be read back.
#[derive(Debug, thiserror::Error)]
#[error("places get failed: {0}")]
pub struct GetFailed(#[source] pub(crate) sqlx::Error);

/// A `Places::resolve_area` or `find_in_circle` call failed.
#[derive(Debug, thiserror::Error)]
#[error("places find failed: {0}")]
pub struct FindFailed(#[from] pub(crate) sqlx::Error);

/// The area membership sequence could not be read.
#[derive(Debug, thiserror::Error)]
pub enum SeqReadFailed {
    /// The database did not answer.
    #[error("places area membership sequence could not be read: {0}")]
    Db(#[source] sqlx::Error),
    /// The stored counter is negative, which the CHECK constraint should prevent.
    #[error("places area membership sequence holds a negative value")]
    Corrupt,
}

/// A `Places::lookup` call failed.
#[derive(Debug, thiserror::Error)]
pub enum LookupFailed {
    /// The query was empty after whitespace collapse; nothing to send.
    #[error("lookup query is empty")]
    EmptyQuery,
    /// The handle was misconfigured: bad `base_url` or failed TLS setup.
    #[error("lookup configuration error: {0}")]
    Configuration(String),
    /// Budget refused before the HTTP call was placed. Nothing was sent; no charge.
    #[error("lookup refused: {0}")]
    OutOfBudget(budget::Exhausted),
    /// Budget stopped mid-call. The charge may exist.
    #[error("lookup stopped: {0}")]
    BudgetStopped(budget::Stopped),
    /// Network error or non-2xx response. When the provider call was metered, `paid_ref`
    /// identifies the reservation so the caller can record the charge (visible via `Debug` only);
    /// `None` for unmetered/self-hosted providers.
    #[error("lookup HTTP error: {message}")]
    Http {
        message: String,
        paid_ref: Option<budget::PaidRef>,
    },
    /// The response body could not be decoded. `paid_ref` is `Some` when the HTTP call was
    /// billed (a fresh miss); `None` when the failure came from a cached body (data corruption
    /// or a Mapbox shape change that post-dates the cache row; the original charge is not here).
    #[error("lookup parse failed: {error}")]
    Parse {
        error: crate::mapbox::ParseFailed,
        paid_ref: Option<budget::PaidRef>,
    },
    /// The place store returned an error while reading or saving lookup state.
    /// `paid_ref` is `Some` when the failure happened after the Mapbox HTTP call was billed.
    #[error("lookup store error: {message}")]
    Store {
        message: String,
        paid_ref: Option<budget::PaidRef>,
    },
    /// The place store already holds areas from a different canonical provider (`existing`), so
    /// writing `requested` is forbidden without an explicit migration. `paid_ref` is `Some` if the
    /// conflict was detected only after a concurrent cross-process race paid for HTTP.
    #[error("places provider conflict: store holds {existing:?}, cannot write {requested:?}")]
    ProviderConflict {
        existing: String,
        requested: String,
        paid_ref: Option<budget::PaidRef>,
    },
    /// `Places` was not built with a geocoder configuration; call `Places::with_lookup`,
    /// `Places::with_pelias`, or `Places::with_provider`.
    #[error("lookup not configured")]
    NotConfigured,
}

impl LookupFailed {
    /// Ledger reservation booked by this failed lookup, if a metered provider call was placed
    /// before failing.
    pub fn paid_ref(&self) -> Option<budget::PaidRef> {
        match self {
            LookupFailed::Http { paid_ref, .. }
            | LookupFailed::Parse { paid_ref, .. }
            | LookupFailed::Store { paid_ref, .. }
            | LookupFailed::ProviderConflict { paid_ref, .. } => *paid_ref,
            LookupFailed::EmptyQuery
            | LookupFailed::Configuration(_)
            | LookupFailed::OutOfBudget(_)
            | LookupFailed::BudgetStopped(_)
            | LookupFailed::NotConfigured => None,
        }
    }
}
