//! Mapbox forward geocode with Postgres response cache and lock-free HTTP execution.
//!
//! No database transaction or connection is held across the Mapbox HTTP call:
//! - Cache reads hit `places.lookup_cache` without locking.
//! - Concurrent same-key misses inside one `Places` handle coalesce behind an in-process
//!   singleflight turn so only one HTTP call runs while unrelated queries proceed in parallel.
//! - Cache persistence runs inside a short transaction taking `places.area_membership_order`
//!   first (matching `store::save` to prevent `40P01` deadlocks) and writes `places.lookup_cache`
//!   with `ON CONFLICT (key) DO NOTHING` so cross-process races never fail with `23505`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use budget::{CallCost, FailCost, MeteredFailure, MeteredReply, Price, Spend};
use sqlx::PgPool;

use crate::candidate::Candidate;
use crate::error::LookupFailed;
use crate::{mapbox, pelias, store};

/// Mapbox permanent forward geocode list price: $5.00 per 1 000 requests (Mapbox pricing page, 2026-10-01).
const MAPBOX_PRICE: Price = Price::lit("0.005");

const READ_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

struct WaitState {
    done: bool,
    wakers: Vec<Waker>,
}

struct WaitFuture {
    state: Arc<Mutex<WaitState>>,
}

impl Future for WaitFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.done {
            Poll::Ready(())
        } else {
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            Poll::Pending
        }
    }
}

struct InFlightGuard {
    key: String,
    map: Arc<Mutex<HashMap<String, Arc<Mutex<WaitState>>>>>,
    state: Arc<Mutex<WaitState>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Remove the entry BEFORE waking waiters so a waking caller that misses the cache
        // (e.g. if the leader failed or was cancelled) can cleanly become the next leader.
        {
            let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
        let wakers = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.done = true;
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

enum Turn {
    Lead(InFlightGuard),
    Wait(WaitFuture),
}

#[derive(Clone)]
enum Backend {
    Mapbox {
        token: String,
    },
    Pelias {
        api_key: Option<String>,
        price: Option<Price>,
    },
}

impl Backend {
    fn build_request(&self, base_url: &str, q: &str) -> Result<(String, reqwest::Url), LookupFailed> {
        let parsed_base = reqwest::Url::parse(base_url)
            .map_err(|error| LookupFailed::Configuration(error.to_string()))?;
        if !parsed_base.username().is_empty()
            || parsed_base.password().is_some()
            || parsed_base.query().is_some()
            || parsed_base.fragment().is_some()
        {
            return Err(LookupFailed::Configuration(
                "provider base_url must not contain userinfo, query parameters, or fragments".into(),
            ));
        }
        match self {
            Backend::Mapbox { token } => {
                let mut url = reqwest::Url::parse(&format!("{base_url}/search/geocode/v6/forward"))
                    .map_err(|error| LookupFailed::Configuration(error.to_string()))?;
                url.query_pairs_mut().extend_pairs([
                    ("q", q),
                    ("permanent", "true"),
                    ("autocomplete", "false"),
                    ("limit", "10"),
                ]);
                // Key holds all params but the token; base_url included so loopback never matches production.
                let key = url.as_str().to_owned();
                url.query_pairs_mut().append_pair("access_token", token);
                Ok((key, url))
            }
            Backend::Pelias { api_key, .. } => {
                let mut url = reqwest::Url::parse(&format!("{base_url}/v1/search"))
                    .map_err(|error| LookupFailed::Configuration(error.to_string()))?;
                url.query_pairs_mut().extend_pairs([("text", q), ("size", "10")]);
                // Key holds all params except any API key so credentials never enter `lookup_cache`.
                let key = url.as_str().to_owned();
                if let Some(secret) = api_key.as_deref().filter(|s| !s.is_empty()) {
                    url.query_pairs_mut().append_pair("api_key", secret);
                }
                Ok((key, url))
            }
        }
    }

    fn provider_name(&self) -> &'static str {
        match self {
            Backend::Mapbox { .. } => "mapbox",
            Backend::Pelias { .. } => "pelias",
        }
    }

    fn price(&self) -> Option<Price> {
        match self {
            Backend::Mapbox { .. } => Some(MAPBOX_PRICE),
            Backend::Pelias { price, .. } => *price,
        }
    }

    fn parse(&self, body: &str) -> Result<Vec<Candidate>, mapbox::ParseFailed> {
        match self {
            Backend::Mapbox { .. } => mapbox::parse(body),
            Backend::Pelias { .. } => pelias::parse(body),
        }
    }
}

/// Parses a cached `places.lookup_cache` row according to its cache-key URL path suffix.
pub(crate) fn parse_cached_body(key: &str, body: &str) -> Result<Vec<Candidate>, mapbox::ParseFailed> {
    if reqwest::Url::parse(key).is_ok_and(|u| u.path().ends_with("/v1/search")) {
        pelias::parse(body)
    } else {
        mapbox::parse(body)
    }
}

/// HTTP client, routing config, in-process singleflight map, and DB pool for `Places::lookup`.
/// Reuses the caller's pool because no DB connection is held across HTTP or budget calls.
#[derive(Clone)]
pub(crate) struct LookupHandle {
    client: Result<reqwest::Client, String>,
    base_url: String,
    backend: Backend,
    pool: PgPool,
    in_flight: Arc<Mutex<HashMap<String, Arc<Mutex<WaitState>>>>>,
}

impl LookupHandle {
    /// Mapbox geocoder handle. `base_url` is split from the token so loopback replay can point at
    /// a local server. Production passes `https://api.mapbox.com`; the token is never logged.
    pub(crate) fn new_mapbox(
        main_pool: &PgPool,
        base_url: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self::new_inner(main_pool, base_url, Backend::Mapbox { token: token.into() })
    }

    /// Pelias / Geocode Earth geocoder handle (`api_key` optional; `price: None` for self-hosted
    /// `$0` deployments).
    pub(crate) fn new_pelias(
        main_pool: &PgPool,
        base_url: impl Into<String>,
        api_key: Option<String>,
        price: Option<Price>,
    ) -> Self {
        Self::new_inner(main_pool, base_url, Backend::Pelias { api_key, price })
    }

    fn new_inner(main_pool: &PgPool, base_url: impl Into<String>, backend: Backend) -> Self {
        Self {
            client: reqwest::Client::builder()
                .read_timeout(READ_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .map_err(|e| e.without_url().to_string()),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            backend,
            pool: main_pool.clone(),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn acquire_turn(&self, key: &str) -> Turn {
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(key) {
            return Turn::Wait(WaitFuture {
                state: Arc::clone(existing),
            });
        }
        let state = Arc::new(Mutex::new(WaitState {
            done: false,
            wakers: Vec::new(),
        }));
        map.insert(key.to_owned(), Arc::clone(&state));
        Turn::Lead(InFlightGuard {
            key: key.to_owned(),
            map: Arc::clone(&self.in_flight),
            state,
        })
    }
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks via two O(log N) B-tree index seeks on `places.known_area (provider, feature_id)` that
/// the store does not already hold areas for a different provider.
async fn check_single_provider<'e, E>(
    executor: E,
    provider: &str,
    paid_ref: Option<budget::PaidRef>,
) -> Result<(), LookupFailed>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let other_provider: Option<String> = sqlx::query_scalar(
        "SELECT provider FROM ( \
             (SELECT provider FROM places.known_area WHERE provider < $1 LIMIT 1) \
             UNION ALL \
             (SELECT provider FROM places.known_area WHERE provider > $1 LIMIT 1) \
         ) _other LIMIT 1",
    )
    .bind(provider)
    .fetch_optional(executor)
    .await
    .map_err(|error| LookupFailed::Store {
        message: error.to_string(),
        paid_ref,
    })?;
    if let Some(existing) = other_provider {
        return Err(LookupFailed::ProviderConflict {
            existing,
            requested: provider.to_owned(),
            paid_ref,
        });
    }
    Ok(())
}

async fn read_cached(handle: &LookupHandle, key: &str) -> Result<Option<LookedUp>, LookupFailed> {
    let cached: Option<String> =
        sqlx::query_scalar("SELECT body FROM places.lookup_cache WHERE key = $1")
            .bind(key)
            .fetch_optional(&handle.pool)
            .await
            .map_err(|error| LookupFailed::Store {
                message: error.to_string(),
                paid_ref: None,
            })?;

    let Some(body) = cached else {
        return Ok(None);
    };
    let candidates = handle.backend.parse(&body).map_err(|error| LookupFailed::Parse {
        error,
        paid_ref: None,
    })?;
    Ok(Some(LookedUp {
        candidates,
        paid_ref: None,
    }))
}

/// Result of [`crate::Places::lookup`]: geocoded candidates plus `paid_ref` when Mapbox was called
/// (`None` on a cache hit).
///
/// Fields are private so callers cannot extract candidates without explicitly handling `paid_ref`
/// (`into_candidates` or `into_parts`).
#[must_use]
#[derive(Debug, Clone)]
pub struct LookedUp {
    candidates: Vec<Candidate>,
    paid_ref: Option<budget::PaidRef>,
}

impl LookedUp {
    pub fn into_parts(self) -> (Vec<Candidate>, Option<budget::PaidRef>) {
        (self.candidates, self.paid_ref)
    }

    pub fn into_candidates(self, paid: &mut impl Extend<budget::PaidRef>) -> Vec<Candidate> {
        paid.extend(self.paid_ref);
        self.candidates
    }

    pub fn paid_ref(&self) -> Option<budget::PaidRef> {
        self.paid_ref
    }
}

pub(crate) async fn lookup(
    handle: &LookupHandle,
    text: &str,
    spend: &Spend,
) -> Result<LookedUp, LookupFailed> {
    let q = normalize(text);
    if q.is_empty() {
        return Err(LookupFailed::EmptyQuery);
    }

    // Build the endpoint URL and cache key once; bad base_url surfaces here, not at send time.
    let (key, url) = handle.backend.build_request(&handle.base_url, &q)?;

    // Fast path: cache hit without taking any singleflight slot or DB transaction.
    if let Some(hit) = read_cached(handle, &key).await? {
        return Ok(hit);
    }

    // In-process singleflight: coalesce concurrent same-key misses while unrelated queries run
    // in parallel with zero database locks held across HTTP.
    let _guard = loop {
        match handle.acquire_turn(&key) {
            Turn::Lead(guard) => {
                // Re-check after winning the turn in case a prior leader just committed.
                if let Some(hit) = read_cached(handle, &key).await? {
                    return Ok(hit);
                }
                break guard;
            }
            Turn::Wait(wait) => {
                if spend.is_cancelled() {
                    return Err(LookupFailed::BudgetStopped(budget::Stopped::Cancelled));
                }
                let mut cancelled = std::pin::pin!(spend.cancelled());
                let mut wait = std::pin::pin!(wait);
                let woke_cancelled = std::future::poll_fn(|cx| {
                    if cancelled.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(true);
                    }
                    if wait.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(false);
                    }
                    Poll::Pending
                })
                .await;
                if woke_cancelled {
                    return Err(LookupFailed::BudgetStopped(budget::Stopped::Cancelled));
                }
                if let Some(hit) = read_cached(handle, &key).await? {
                    return Ok(hit);
                }
            }
        }
    };

    // Fail closed at $0 BEFORE spending money or calling HTTP if this database already holds
    // areas from a different provider. The same check runs again under `area_membership_order`
    // before committing so cross-process races cannot interleave providers either.
    check_single_provider(&handle.pool, handle.backend.provider_name(), None).await?;

    let client = handle
        .client
        .as_ref()
        .map_err(|e| LookupFailed::Configuration(e.clone()))?
        .clone();

    let (body, paid_ref) = if let Some(price) = handle.backend.price() {
        let result = spend
            .pay(price, move || async move {
                let response = client.get(url).send().await.map_err(|e| {
                    MeteredFailure::new(e.without_url().to_string(), FailCost::unknown())
                })?;

                let status = response.status();
                if !status.is_success() {
                    return Err(MeteredFailure::new(
                        format!("HTTP {}", status.as_u16()),
                        FailCost::unknown(),
                    ));
                }

                let body = response.text().await.map_err(|e| {
                    MeteredFailure::new(e.without_url().to_string(), FailCost::unknown())
                })?;

                Ok(MeteredReply::new(body, CallCost::at_price(price)))
            })
            .await;

        let billed = match result {
            Ok(b) => b,
            Err(budget::PayError::OutOfMoney(e)) => return Err(LookupFailed::OutOfBudget(e)),
            Err(budget::PayError::Stopped(s)) => return Err(LookupFailed::BudgetStopped(s)),
            Err(budget::PayError::Call { error, paid_ref }) => {
                return Err(LookupFailed::Http {
                    message: error.into_inner(),
                    paid_ref: Some(paid_ref),
                });
            }
        };
        (billed.value.into_inner(), Some(billed.paid_ref))
    } else {
        if spend.is_cancelled() {
            return Err(LookupFailed::BudgetStopped(budget::Stopped::Cancelled));
        }
        let fetch = async move {
            let response = client
                .get(url)
                .send()
                .await
                .map_err(|e| e.without_url().to_string())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            response
                .text()
                .await
                .map_err(|e| e.without_url().to_string())
        };
        let mut cancelled = std::pin::pin!(spend.cancelled());
        let mut fetch = std::pin::pin!(fetch);
        let body = std::future::poll_fn(|cx| {
            if cancelled.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(LookupFailed::BudgetStopped(budget::Stopped::Cancelled)));
            }
            match fetch.as_mut().poll(cx) {
                Poll::Ready(Ok(body)) => Poll::Ready(Ok(body)),
                Poll::Ready(Err(message)) => Poll::Ready(Err(LookupFailed::Http {
                    message,
                    paid_ref: None,
                })),
                Poll::Pending => Poll::Pending,
            }
        })
        .await?;
        (body, None)
    };

    // Parse before caching so we never store a body that cannot be decoded.
    let candidates = handle.backend.parse(&body).map_err(|error| LookupFailed::Parse {
        error,
        paid_ref,
    })?;

    // Short write transaction only after HTTP finishes: acquire `area_membership_order` first
    // (same order as `store::save` to eliminate `40P01` deadlocks) and tolerate cross-process
    // cache races via `ON CONFLICT (key) DO NOTHING`.
    let mut tx = handle
        .pool
        .begin()
        .await
        .map_err(|error| LookupFailed::Store {
            message: error.to_string(),
            paid_ref,
        })?;

    if !candidates.is_empty() {
        sqlx::query("SELECT 1 FROM places.area_membership_order WHERE only_row FOR UPDATE")
            .execute(&mut *tx)
            .await
            .map_err(|error| LookupFailed::Store {
                message: error.to_string(),
                paid_ref,
            })?;

        // Enforce single-canonical-provider per database under `area_membership_order` so
        // `resolve_area` never degrades into `AreaResolution::Ambiguous` from mixed provider rows.
        check_single_provider(&mut *tx, handle.backend.provider_name(), paid_ref).await?;

        let unchosen: Vec<_> = candidates.iter().map(|c| (c, None)).collect();
        store::write_candidate_areas(&mut tx, &unchosen)
            .await
            .map_err(|error| LookupFailed::Store {
                message: error.to_string(),
                paid_ref,
            })?;
    }

    sqlx::query(
        "INSERT INTO places.lookup_cache (key, body) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING",
    )
    .bind(&key)
    .bind(&body)
    .execute(&mut *tx)
    .await
    .map_err(|error| LookupFailed::Store {
        message: error.to_string(),
        paid_ref,
    })?;

    tx.commit()
        .await
        .map_err(|error| LookupFailed::Store {
            message: error.to_string(),
            paid_ref,
        })?;

    Ok(LookedUp {
        candidates,
        paid_ref,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use budget::fakes::FakeLedger;

    #[tokio::test]
    async fn parked_singleflight_waiter_wakes_immediately_on_spend_cancel() -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new(Mutex::new(WaitState {
            done: false,
            wakers: Vec::new(),
        }));
        let wait = WaitFuture {
            state: Arc::clone(&state),
        };
        let ledger = FakeLedger::open();
        let (spend, cancel) = ledger.paying().cancellable();

        let waiter = tokio::spawn(async move {
            let mut cancelled = std::pin::pin!(spend.cancelled());
            let mut wait = std::pin::pin!(wait);
            std::future::poll_fn(|cx| {
                if cancelled.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(true);
                }
                if wait.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(false);
                }
                Poll::Pending
            })
            .await
        });

        // Deterministically wait until the waiter has registered its waker on `WaitState`.
        loop {
            let registered = !state.lock().unwrap_or_else(|e| e.into_inner()).wakers.is_empty();
            if registered {
                break;
            }
            tokio::task::yield_now().await;
        }

        cancel.now();
        let woke_cancelled = waiter.await?;
        assert!(woke_cancelled, "parked WaitFuture must wake immediately on spend cancellation");
        Ok(())
    }
}
