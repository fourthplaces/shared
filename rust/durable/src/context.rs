use crate::{journal::Entry, store::Claim, Error, Event, Failure, Receipt, Store};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

/// One delivery's ordered journal. It cannot be cloned or shared for concurrent writes.
pub struct Ctx<D> {
    pub deps: Arc<D>,
    pub(crate) store: Store,
    pub(crate) claim: Claim,
    pub(crate) progress: Arc<Progress>,
    pub(crate) types: Arc<crate::event::EventTypes>,
}
/// Authority for a dependency to fence its own database writes, without journal access.
#[derive(Clone)]
pub struct Execution {
    #[cfg_attr(not(any(feature = "pg", feature = "sqlite")), allow(dead_code))]
    pub(crate) store: Store,
    #[cfg_attr(not(any(feature = "pg", feature = "sqlite")), allow(dead_code))]
    pub(crate) claim: Claim,
}
#[derive(Default)]
pub(crate) struct Progress {
    pub position: AtomicU64,
    failure: Mutex<Option<Failure>>,
}
impl Progress {
    pub(crate) fn failure(&self) -> Option<Failure> {
        match self.failure.lock() {
            Ok(value) => value.clone(),
            Err(_) => Some(Failure::permanent("delivery progress mutex poisoned")),
        }
    }
}
impl<D> Ctx<D> {
    pub fn execution(&self) -> Execution {
        Execution {
            store: self.store.clone(),
            claim: self.claim.clone(),
        }
    }
    async fn fail(&self, failure: Failure) -> Failure {
        let failure = match self.progress.failure.lock() {
            Ok(mut value) => value.get_or_insert(failure).clone(),
            Err(_) => Failure::permanent("delivery progress mutex poisoned"),
        };
        if let Err(error) = self.store.backend().poison(&self.claim, &failure).await {
            tracing::error!(%error, delivery = %self.claim.delivery, "could not persist delivery failure");
        }
        failure
    }
    fn position(&self) -> Result<u64, Failure> {
        if let Some(failure) = self.progress.failure() {
            return Err(failure);
        }
        let position = self.progress.position.load(Ordering::Relaxed);
        if position >= i64::MAX as u64 {
            return Err(Failure::permanent("journal position exhausted"));
        }
        Ok(position)
    }
    pub async fn run<T, F, Fut>(&mut self, work: F) -> Result<T, Failure>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Failure>>,
    {
        let position = self.position()?;
        let entry = match self.store.backend().read(&self.claim, position).await {
            Ok(entry) => entry,
            Err(error) => return Err(self.fail(error.failure()).await),
        };
        let value = match entry {
            Some(Entry::Returned(value)) => match serde_json::from_value(value) {
                Ok(value) => value,
                Err(error) => return Err(self.fail(Failure::permanent(error)).await),
            },
            Some(Entry::Emitted(_)) => {
                return Err(self.fail(Error::ReplayMismatch.failure()).await)
            }
            None => {
                let value = match work().await {
                    Ok(value) => value,
                    Err(error) => return Err(self.fail(error).await),
                };
                let saved = match serde_json::to_value(&value) {
                    Ok(value) => value,
                    Err(error) => return Err(self.fail(Failure::permanent(error)).await),
                };
                if let Err(error) = self
                    .store
                    .backend()
                    .save(&self.claim, position, saved)
                    .await
                {
                    return Err(self.fail(error.failure()).await);
                }
                value
            }
        };
        self.progress
            .position
            .store(position + 1, Ordering::Relaxed);
        Ok(value)
    }
    pub async fn emit<E: Event>(&mut self, event: E) -> Result<Receipt, Failure> {
        let position = self.position()?;
        if let Err(error) = self.types.check::<E>() {
            return Err(self.fail(error.failure()).await);
        }
        let payload = match serde_json::to_value(event) {
            Ok(value) => value,
            Err(error) => return Err(self.fail(Failure::permanent(error)).await),
        };
        match self
            .store
            .backend()
            .emit(&self.claim, position, E::NAME, payload)
            .await
        {
            Ok(receipt) => {
                self.progress
                    .position
                    .store(position + 1, Ordering::Relaxed);
                Ok(receipt)
            }
            Err(error) => Err(self.fail(error.failure()).await),
        }
    }
}
