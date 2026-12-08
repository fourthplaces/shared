use crate::{journal::Entry, Error, EventId, Failure, Key, Outcome, Receipt, Status};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

// Recovery uses a lease rather than trusting a process's continued existence.
// A live callback renews six times per lease; neither interval changes retry limits.
pub(crate) const LEASE_SECONDS: i64 = 30;
pub(crate) const HEARTBEAT_SECONDS: u64 = 5;
pub(crate) const POLL_MILLIS: u64 = 100;

#[derive(Clone)]
pub struct Store {
    pub(crate) inner: StoreInner,
}
#[derive(Clone)]
pub(crate) enum StoreInner {
    Memory(Arc<crate::memory::Memory>),
    #[cfg(feature = "pg")]
    Postgres(Arc<crate::pg::Postgres>),
    #[cfg(feature = "sqlite")]
    Sqlite(Arc<crate::sqlite::Sqlite>),
}
impl Store {
    pub(crate) fn backend(&self) -> &dyn Backend {
        match &self.inner {
            StoreInner::Memory(value) => value.as_ref(),
            #[cfg(feature = "pg")]
            StoreInner::Postgres(value) => value.as_ref(),
            #[cfg(feature = "sqlite")]
            StoreInner::Sqlite(value) => value.as_ref(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Route {
    pub event: String,
    pub handler: String,
    pub completion: bool,
    pub max_attempts: u32,
}
#[derive(Clone, Debug)]
pub(crate) struct Claim {
    pub delivery: Uuid,
    pub token: Uuid,
    pub handler: String,
    pub event: String,
    pub payload: Value,
    pub completion: bool,
    pub prerequisite: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "failure", rename_all = "snake_case")]
pub enum AttemptOutcome {
    Running,
    Succeeded,
    Failed(Failure),
    Interrupted,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub sequence: u64,
    pub delivery: Uuid,
    pub handler: String,
    pub number: u32,
    pub outcome: AttemptOutcome,
}
/// A snapshot page, not a change feed: a running attempt can later acquire its outcome.
pub struct HistoryPage {
    pub attempts: Vec<Attempt>,
    pub next: Option<u64>,
}

#[async_trait]
pub(crate) trait Backend: Send + Sync {
    async fn register(&self, build: &str, routes: &[Route]) -> Result<(), Error>;
    async fn admit(
        &self,
        build: &str,
        key: Key,
        event: &str,
        payload: Value,
    ) -> Result<Receipt, Error>;
    async fn claim(&self, build: &str) -> Result<Option<Claim>, Error>;
    async fn renew(&self, claim: &Claim) -> Result<(), Error>;
    async fn read(&self, claim: &Claim, position: u64) -> Result<Option<Entry>, Error>;
    async fn save(&self, claim: &Claim, position: u64, value: Value) -> Result<(), Error>;
    async fn emit(
        &self,
        claim: &Claim,
        position: u64,
        event: &str,
        payload: Value,
    ) -> Result<Receipt, Error>;
    async fn poison(&self, claim: &Claim, failure: &Failure) -> Result<(), Error>;
    async fn finish(
        &self,
        claim: &Claim,
        result: Result<(), Failure>,
        position: u64,
    ) -> Result<(), Error>;
    async fn status(&self, key: Key) -> Result<Status, Error>;
    async fn history(&self, key: Key, after: u64, limit: u32) -> Result<HistoryPage, Error>;
}

pub(crate) fn receipt(key: Key, id: Uuid) -> Receipt {
    Receipt {
        key,
        event: EventId(id),
    }
}
pub(crate) fn check_page(limit: u32) -> Result<(), Error> {
    if limit == 0 {
        Err(Error::Setting("history page size must be positive".into()))
    } else {
        Ok(())
    }
}
