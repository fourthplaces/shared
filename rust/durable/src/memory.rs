use crate::{
    journal::Entry, store::*, Error, Failure, Key, Outcome, Receipt, Status,
};
use async_trait::async_trait;
use clock::{Clock, Stopwatch};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use uuid::Uuid;

pub fn memory_store(clock: Clock) -> Store {
    Store {
        inner: StoreInner::Memory(Arc::new(Memory(
            Mutex::new(State::default()),
            clock.stopwatch(),
        ))),
    }
}
pub(crate) struct Memory(Mutex<State>, Stopwatch);
#[derive(Default)]
struct State {
    builds: HashMap<String, Vec<Route>>,
    roots: HashMap<Key, Uuid>,
    events: HashMap<Uuid, SavedEvent>,
    deliveries: HashMap<Uuid, Delivery>,
    ready: VecDeque<Uuid>,
    running: HashSet<Uuid>,
    history: HashMap<Key, BTreeMap<u64, Attempt>>,
    sequence: u64,
}
struct SavedEvent {
    key: Key,
    build: String,
    name: String,
    payload: Value,
    parent: Option<Uuid>,
    ordinary: u64,
    completion: u64,
    prerequisite: Option<bool>,
    failed: bool,
    settled: bool,
    deliveries: Vec<Uuid>,
}
enum Phase {
    Waiting,
    Ready,
    Running { token: Uuid, until: Duration },
    BodyDone,
    Finished,
}
struct Delivery {
    event: Uuid,
    route: Route,
    phase: Phase,
    available_at: Option<Duration>,
    attempts: u32,
    history: u64,
    failure: Option<Failure>,
    children: u64,
    child_failed: bool,
    body_failed: bool,
    journal: BTreeMap<u64, Entry>,
}
impl Memory {
    fn lock(&self) -> Result<MutexGuard<'_, State>, Error> {
        self.0
            .lock()
            .map_err(|error| Error::Invariant(format!("memory store lock poisoned: {error}")))
    }
}
fn invariant(message: &str) -> Error {
    Error::Invariant(message.into())
}
fn current<'a>(
    s: &'a State,
    claim: &Claim,
    allow_failed: bool,
    now: Duration,
) -> Result<&'a Delivery, Error> {
    let d = s
        .deliveries
        .get(&claim.delivery)
        .ok_or(Error::LostOwnership)?;
    match d.phase {
        Phase::Running { token, until } if token == claim.token && until > now => {}
        _ => return Err(Error::LostOwnership),
    }
    if !allow_failed && d.failure.is_some() {
        return Err(Error::LostOwnership);
    }
    Ok(d)
}
fn add_event(
    s: &mut State,
    build: &str,
    key: Key,
    id: Uuid,
    name: &str,
    payload: Value,
    parent: Option<Uuid>,
) -> Result<(), Error> {
    let routes: Vec<_> = s
        .builds
        .get(build)
        .ok_or_else(|| invariant("unregistered deployment"))?
        .iter()
        .filter(|r| r.event == name)
        .cloned()
        .collect();
    let mut event = SavedEvent {
        key,
        build: build.to_owned(),
        name: name.to_owned(),
        payload,
        parent,
        ordinary: 0,
        completion: 0,
        prerequisite: None,
        failed: false,
        settled: false,
        deliveries: Vec::new(),
    };
    for route in routes {
        let delivery = Uuid::new_v4();
        let phase = if route.completion {
            event.completion += 1;
            Phase::Waiting
        } else {
            event.ordinary += 1;
            s.ready.push_back(delivery);
            Phase::Ready
        };
        event.deliveries.push(delivery);
        s.deliveries.insert(
            delivery,
            Delivery {
                event: id,
                route,
                phase,
                available_at: None,
                attempts: 0,
                history: 0,
                failure: None,
                children: 0,
                child_failed: false,
                body_failed: false,
                journal: BTreeMap::new(),
            },
        );
    }
    s.events.insert(id, event);
    propagate(s, id)
}
fn finish_delivery(s: &mut State, id: Uuid) -> Result<Option<Uuid>, Error> {
    let d = s
        .deliveries
        .get_mut(&id)
        .ok_or_else(|| invariant("missing delivery"))?;
    if !matches!(d.phase, Phase::BodyDone) || d.children != 0 {
        return Ok(None);
    }
    d.phase = Phase::Finished;
    let (event, completion, failed) =
        (d.event, d.route.completion, d.body_failed || d.child_failed);
    let e = s
        .events
        .get_mut(&event)
        .ok_or_else(|| invariant("missing delivery event"))?;
    let pending = if completion {
        &mut e.completion
    } else {
        &mut e.ordinary
    };
    *pending = pending
        .checked_sub(1)
        .ok_or_else(|| invariant("negative event pending count"))?;
    e.failed |= failed;
    Ok(Some(event))
}
/// Each event closes once. Parent delivery accounting includes the event's finalizers.
fn propagate(s: &mut State, mut id: Uuid) -> Result<(), Error> {
    loop {
        let e = s
            .events
            .get_mut(&id)
            .ok_or_else(|| invariant("missing event"))?;
        if e.ordinary == 0 && e.prerequisite.is_none() {
            e.prerequisite = Some(e.failed);
            for delivery in &e.deliveries {
                let d = s
                    .deliveries
                    .get_mut(delivery)
                    .ok_or_else(|| invariant("missing completion"))?;
                if matches!(d.phase, Phase::Waiting) {
                    d.phase = Phase::Ready;
                    s.ready.push_back(*delivery);
                }
            }
        }
        if e.settled || e.ordinary != 0 || e.completion != 0 {
            return Ok(());
        }
        e.settled = true;
        let (parent, failed) = (e.parent, e.failed);
        let Some(parent) = parent else {
            return Ok(());
        };
        let d = s
            .deliveries
            .get_mut(&parent)
            .ok_or_else(|| invariant("missing parent"))?;
        d.children = d
            .children
            .checked_sub(1)
            .ok_or_else(|| invariant("negative child count"))?;
        d.child_failed |= failed;
        match finish_delivery(s, parent)? {
            Some(next) => id = next,
            None => return Ok(()),
        }
    }
}
fn history_outcome(s: &mut State, delivery: Uuid, outcome: AttemptOutcome) -> Result<(), Error> {
    let d = s
        .deliveries
        .get(&delivery)
        .ok_or_else(|| invariant("missing attempt delivery"))?;
    let key = s
        .events
        .get(&d.event)
        .ok_or_else(|| invariant("missing attempt event"))?
        .key;
    s.history
        .get_mut(&key)
        .and_then(|h| h.get_mut(&d.history))
        .ok_or_else(|| invariant("missing attempt history"))?
        .outcome = outcome;
    Ok(())
}

#[async_trait]
impl Backend for Memory {
    async fn register(&self, build: &str, routes: &[Route]) -> Result<(), Error> {
        let mut s = self.lock()?;
        if let Some(existing) = s.builds.get(build) {
            if existing != routes {
                return Err(Error::Registration(
                    "deployment has different registrations".into(),
                ));
            }
        } else {
            s.builds.insert(build.to_owned(), routes.to_vec());
        }
        Ok(())
    }
    async fn admit(
        &self,
        build: &str,
        key: Key,
        name: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let mut s = self.lock()?;
        if let Some(&id) = s.roots.get(&key) {
            let e = s
                .events
                .get(&id)
                .ok_or_else(|| invariant("missing root event"))?;
            if e.name != name || e.payload != payload {
                return Err(Error::Conflict);
            }
            return Ok(receipt(key, id));
        }
        if !s.builds.contains_key(build) {
            return Err(Error::Registration("deployment was not started".into()));
        }
        let id = Uuid::new_v4();
        s.roots.insert(key, id);
        add_event(&mut s, build, key, id, name, payload, None)?;
        Ok(receipt(key, id))
    }
    async fn claim(&self, build: &str) -> Result<Option<Claim>, Error> {
        let mut s = self.lock()?;
        let now = self.1.elapsed();
        let expired: Vec<_> = s.running.iter().filter(|id| {
            s.deliveries.get(id).is_some_and(|d| s.events.get(&d.event).is_some_and(|e| e.build == build) && matches!(d.phase, Phase::Running { until, .. } if until <= now))
        }).copied().collect();
        for id in expired {
            let d = s
                .deliveries
                .get(&id)
                .ok_or_else(|| invariant("missing expired delivery"))?;
            let outcome = d
                .failure
                .clone()
                .map(AttemptOutcome::Failed)
                .unwrap_or(AttemptOutcome::Interrupted);
            history_outcome(&mut s, id, outcome)?;
            s.running.remove(&id);
            let d = s
                .deliveries
                .get_mut(&id)
                .ok_or_else(|| invariant("missing expired delivery"))?;
            let can_retry = d.attempts < d.route.max_attempts
                && d.failure.as_ref().is_none_or(|f| f.class.is_retryable());
            if can_retry {
                d.available_at = d
                    .failure
                    .as_ref()
                    .and_then(|f| f.class.retry_delay())
                    .filter(|delay| !delay.is_zero())
                    .map(|delay| now.saturating_add(delay));
                d.failure = None;
                d.phase = Phase::Ready;
                s.ready.push_back(id);
            } else {
                d.available_at = None;
                d.phase = Phase::BodyDone;
                d.body_failed = true;
                if let Some(event) = finish_delivery(&mut s, id)? {
                    propagate(&mut s, event)?;
                }
            }
        }
        let count = s.ready.len();
        for _ in 0..count {
            let id = s
                .ready
                .pop_front()
                .ok_or_else(|| invariant("ready queue changed"))?;
            let d = s
                .deliveries
                .get(&id)
                .ok_or_else(|| invariant("missing queued delivery"))?;
            let e = s
                .events
                .get(&d.event)
                .ok_or_else(|| invariant("missing queued event"))?;
            if e.build != build || d.available_at.is_some_and(|at| at > now) {
                s.ready.push_back(id);
                continue;
            }
            let token = Uuid::new_v4();
            let claim = Claim {
                delivery: id,
                token,
                handler: d.route.handler.clone(),
                event: e.name.clone(),
                payload: e.payload.clone(),
                completion: d.route.completion,
                prerequisite: if d.route.completion {
                    Outcome::from_failed(
                        e.prerequisite
                            .ok_or_else(|| invariant("completion prerequisite missing"))?,
                    )
                } else {
                    Outcome::Succeeded
                },
            };
            s.sequence = s
                .sequence
                .checked_add(1)
                .ok_or_else(|| invariant("history sequence overflow"))?;
            let seq = s.sequence;
            let key = e_key(&s, id)?;
            let d = s
                .deliveries
                .get_mut(&id)
                .ok_or_else(|| invariant("missing queued delivery"))?;
            d.attempts += 1;
            d.history = seq;
            d.failure = None;
            d.available_at = None;
            d.phase = Phase::Running {
                token,
                until: now + Duration::from_secs(LEASE_SECONDS as u64),
            };
            let number = d.attempts;
            s.history.entry(key).or_default().insert(
                seq,
                Attempt {
                    sequence: seq,
                    delivery: id,
                    handler: claim.handler.clone(),
                    number,
                    outcome: AttemptOutcome::Running,
                },
            );
            s.running.insert(id);
            return Ok(Some(claim));
        }
        Ok(None)
    }
    async fn renew(&self, claim: &Claim) -> Result<(), Error> {
        let mut s = self.lock()?;
        current(&s, claim, true, self.1.elapsed())?;
        let d = s
            .deliveries
            .get_mut(&claim.delivery)
            .ok_or(Error::LostOwnership)?;
        d.phase = Phase::Running {
            token: claim.token,
            until: self.1.elapsed() + Duration::from_secs(LEASE_SECONDS as u64),
        };
        Ok(())
    }
    async fn read(&self, claim: &Claim, position: u64) -> Result<Option<Entry>, Error> {
        let s = self.lock()?;
        let d = current(&s, claim, false, self.1.elapsed())?;
        if position > d.journal.len() as u64 {
            return Err(Error::ReplayMismatch);
        }
        Ok(d.journal.get(&position).cloned())
    }
    async fn save(&self, claim: &Claim, position: u64, value: Value) -> Result<(), Error> {
        let mut s = self.lock()?;
        let d = current(&s, claim, false, self.1.elapsed())?;
        if position != d.journal.len() as u64 {
            return Err(Error::ReplayMismatch);
        }
        s.deliveries
            .get_mut(&claim.delivery)
            .ok_or(Error::LostOwnership)?
            .journal
            .insert(position, Entry::Returned(value));
        Ok(())
    }
    async fn emit(
        &self,
        claim: &Claim,
        position: u64,
        name: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let mut s = self.lock()?;
        let d = current(&s, claim, false, self.1.elapsed())?;
        if let Some(entry) = d.journal.get(&position) {
            let Entry::Emitted(id) = entry else {
                return Err(Error::ReplayMismatch);
            };
            let e = s
                .events
                .get(&id.0)
                .ok_or_else(|| invariant("missing journal event"))?;
            if e.name != name || e.payload != payload {
                return Err(Error::ReplayMismatch);
            }
            return Ok(receipt(e.key, id.0));
        }
        if position != d.journal.len() as u64 {
            return Err(Error::ReplayMismatch);
        }
        let e = s
            .events
            .get(&d.event)
            .ok_or_else(|| invariant("missing parent event"))?;
        let (key, build) = (e.key, e.build.clone());
        let id = Uuid::new_v4();
        let d = s
            .deliveries
            .get_mut(&claim.delivery)
            .ok_or(Error::LostOwnership)?;
        d.children += 1;
        d.journal
            .insert(position, Entry::Emitted(crate::EventId(id)));
        add_event(&mut s, &build, key, id, name, payload, Some(claim.delivery))?;
        Ok(receipt(key, id))
    }
    async fn poison(&self, claim: &Claim, failure: &Failure) -> Result<(), Error> {
        let mut s = self.lock()?;
        current(&s, claim, true, self.1.elapsed())?;
        let d = s
            .deliveries
            .get_mut(&claim.delivery)
            .ok_or(Error::LostOwnership)?;
        let failure = d.failure.get_or_insert_with(|| failure.clone()).clone();
        history_outcome(&mut s, claim.delivery, AttemptOutcome::Failed(failure))
    }
    async fn finish(
        &self,
        claim: &Claim,
        result: Result<(), Failure>,
        position: u64,
    ) -> Result<(), Error> {
        let mut s = self.lock()?;
        let d = current(&s, claim, true, self.1.elapsed())?;
        let result = if let Some(failure) = &d.failure {
            Err(failure.clone())
        } else if result.is_ok() && position != d.journal.len() as u64 {
            Err(Failure::permanent(Error::ReplayMismatch))
        } else {
            result
        };
        history_outcome(
            &mut s,
            claim.delivery,
            match &result {
                Ok(()) => AttemptOutcome::Succeeded,
                Err(failure) => AttemptOutcome::Failed(failure.clone()),
            },
        )?;
        s.running.remove(&claim.delivery);
        let now = self.1.elapsed();
        let d = s
            .deliveries
            .get_mut(&claim.delivery)
            .ok_or(Error::LostOwnership)?;
        if let Some(delay) = (d.attempts < d.route.max_attempts)
            .then(|| result.as_ref().err().and_then(|f| f.class.retry_delay()))
            .flatten()
        {
            d.available_at = (!delay.is_zero()).then(|| now.saturating_add(delay));
            d.failure = None;
            d.phase = Phase::Ready;
            s.ready.push_back(claim.delivery);
        } else {
            d.available_at = None;
            d.body_failed = result.is_err();
            d.phase = Phase::BodyDone;
            if let Some(event) = finish_delivery(&mut s, claim.delivery)? {
                propagate(&mut s, event)?;
            }
        }
        Ok(())
    }
    async fn status(&self, key: Key) -> Result<Status, Error> {
        let s = self.lock()?;
        let e = s
            .roots
            .get(&key)
            .and_then(|id| s.events.get(id))
            .ok_or(Error::UnknownKey)?;
        Ok(if e.settled {
            Status::Settled(Outcome::from_failed(e.failed))
        } else {
            Status::Running
        })
    }
    async fn history(&self, key: Key, after: u64, limit: u32) -> Result<HistoryPage, Error> {
        check_page(limit)?;
        let s = self.lock()?;
        if !s.roots.contains_key(&key) {
            return Err(Error::UnknownKey);
        }
        let mut rows = s
            .history
            .get(&key)
            .into_iter()
            .flat_map(|h| h.range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded)))
            .take(limit as usize + 1)
            .map(|(_, a)| a.clone())
            .collect::<Vec<_>>();
        let more = rows.len() > limit as usize;
        if more {
            rows.pop();
        }
        let next = if more {
            rows.last().map(|a| a.sequence)
        } else {
            None
        };
        Ok(HistoryPage {
            attempts: rows,
            next,
        })
    }
}
fn e_key(s: &State, id: Uuid) -> Result<Key, Error> {
    let d = s
        .deliveries
        .get(&id)
        .ok_or_else(|| invariant("missing delivery"))?;
    Ok(s.events
        .get(&d.event)
        .ok_or_else(|| invariant("missing event"))?
        .key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route(event: &str, completion: bool, attempts: u32) -> Route {
        Route {
            event: event.into(),
            handler: format!("{event}:{completion}"),
            completion,
            max_attempts: attempts,
        }
    }
    fn clock() -> (Clock, clock::ClockControl) {
        Clock::manual(chrono::DateTime::UNIX_EPOCH)
    }
    async fn claim(store: &Store) -> Result<Claim, Error> {
        store
            .backend()
            .claim("original")
            .await?
            .ok_or_else(|| invariant("expected ready delivery"))
    }
    #[tokio::test]
    async fn only_original_deployment_recovers_and_old_owner_cannot_write() -> Result<(), Error> {
        let (clock, control) = clock();
        let store = memory_store(clock);
        let backend = store.backend();
        backend
            .register("original", &[route("root", false, 2)])
            .await?;
        backend
            .register("replacement", &[route("root", false, 2)])
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let old = claim(&store).await?;
        control.advance(Duration::from_secs(31));
        assert!(backend.claim("replacement").await?.is_none());
        assert_eq!(backend.status(key).await?, Status::Running);
        let resumed = claim(&store).await?;
        assert_eq!(old.delivery, resumed.delivery);
        assert_ne!(old.token, resumed.token);
        assert!(matches!(
            backend.emit(&old, 0, "child", json!({})).await,
            Err(Error::LostOwnership)
        ));
        backend.finish(&resumed, Ok(()), 0).await?;
        assert_eq!(
            backend.status(key).await?,
            Status::Settled(Outcome::Succeeded)
        );
        let history = backend.history(key, 0, 1).await?;
        assert!(matches!(
            history.attempts.first().map(|a| &a.outcome),
            Some(AttemptOutcome::Interrupted)
        ));
        let second = backend
            .history(
                key,
                history
                    .next
                    .ok_or_else(|| invariant("missing page cursor"))?,
                1,
            )
            .await?;
        assert!(matches!(
            second.attempts.first().map(|a| &a.outcome),
            Some(AttemptOutcome::Succeeded)
        ));
        Ok(())
    }
    #[tokio::test]
    async fn failed_parent_waits_for_children_and_work_emitted_by_finalizers() -> Result<(), Error>
    {
        let (clock, _) = clock();
        let store = memory_store(clock);
        let backend = store.backend();
        backend
            .register(
                "original",
                &[
                    route("root", false, 1),
                    route("root", true, 1),
                    route("child", true, 1),
                    route("tail", false, 1),
                ],
            )
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let parent = claim(&store).await?;
        backend.emit(&parent, 0, "child", json!({})).await?;
        backend
            .finish(
                &parent,
                Err(Failure::permanent("parent failed after acceptance")),
                1,
            )
            .await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let child_finalizer = claim(&store).await?;
        assert!(child_finalizer.completion);
        backend.emit(&child_finalizer, 0, "tail", json!({})).await?;
        backend.finish(&child_finalizer, Ok(()), 1).await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let tail = claim(&store).await?;
        backend.finish(&tail, Ok(()), 0).await?;
        let root_finalizer = claim(&store).await?;
        assert_eq!(root_finalizer.event, "root");
        assert_eq!(root_finalizer.prerequisite, Outcome::Failed);
        backend.emit(&root_finalizer, 0, "tail", json!({})).await?;
        backend.finish(&root_finalizer, Ok(()), 1).await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let final_tail = claim(&store).await?;
        backend.finish(&final_tail, Ok(()), 0).await?;
        assert_eq!(backend.status(key).await?, Status::Settled(Outcome::Failed));
        Ok(())
    }
    #[tokio::test]
    async fn successful_return_cannot_skip_saved_journal_entries() -> Result<(), Error> {
        let (clock, _) = clock();
        let store = memory_store(clock);
        let backend = store.backend();
        backend
            .register("original", &[route("root", false, 2)])
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let first = claim(&store).await?;
        backend.save(&first, 0, json!(42)).await?;
        backend
            .finish(&first, Err(Failure::retryable("after save")), 1)
            .await?;
        let second = claim(&store).await?;
        backend.finish(&second, Ok(()), 0).await?;
        assert_eq!(backend.status(key).await?, Status::Settled(Outcome::Failed));
        Ok(())
    }
}
