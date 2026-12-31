//! Opt-in Axum HTTP/SSE egress fences (`feature = "http"`).
//!
//! Two complementary revocation fences:
//! 1. **First-body-poll fence** ([`fenced_body_stream`], [`fenced_json`], [`fenced_bytes_with_status`]):
//!    runs an async authorization check immediately before yielding buffered payload bytes on the
//!    wire, closing the handler-to-first-poll revocation window.
//! 2. **Continuous stream fence** ([`fenced_stream`]): wraps a multi-item stream (such as SSE)
//!    against a [`RevocationSignal`] so a mid-stream revocation terminates the stream before the
//!    next record is yielded.
//!
//! Note: bytes already handed to kernel/TCP buffers cannot be recalled; these fences guarantee
//! no *subsequent* buffered response or SSE record is emitted after revocation is observed.

use std::future::Future;

use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{future::Either, Stream, StreamExt as _};

use crate::identity::RevocationSignal;

/// How a buffered response fails closed when the first-body-poll fence rejects immediately before
/// any serialized payload bytes are yielded.
pub enum FirstPollDeny {
    /// Yield a replacement protocol error envelope (e.g. JSON error body) instead of the payload.
    ErrorBody(Bytes),
    /// Abort the HTTP stream with an I/O error before yielding a single byte of payload.
    AbortStream(&'static str),
}

fn json_headers(mut extra: HeaderMap) -> HeaderMap {
    extra.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    extra.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    extra
}

/// Single-chunk streaming `Body` that runs `fence()` once at first body poll before yielding
/// `payload`.
pub fn fenced_body_stream<F, Fut, E, Deny>(payload: Bytes, fence: F, on_deny: Deny) -> Body
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Send + 'static,
    Deny: FnOnce(E) -> FirstPollDeny + Send + 'static,
{
    Body::from_stream(futures_util::stream::once(async move {
        match fence().await {
            Ok(()) => Ok::<_, std::io::Error>(payload),
            Err(err) => match on_deny(err) {
                FirstPollDeny::ErrorBody(bytes) => Ok(bytes),
                FirstPollDeny::AbortStream(reason) => Err(std::io::Error::other(reason)),
            },
        }
    }))
}

/// First-body-poll fenced binary response with explicit status code and `Cache-Control: private, no-store`.
pub fn fenced_bytes_with_status<F, Fut, E, Deny>(
    status: StatusCode,
    payload: Bytes,
    mut headers: HeaderMap,
    fence: F,
    on_deny: Deny,
) -> Response
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Send + 'static,
    Deny: FnOnce(E) -> FirstPollDeny + Send + 'static,
{
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    let body = fenced_body_stream(payload, fence, on_deny);
    (status, headers, body).into_response()
}

/// First-body-poll fenced JSON response with an explicit HTTP status code.
pub fn fenced_json_with_status<F, Fut, E, Deny>(
    status: StatusCode,
    payload: Bytes,
    extra_headers: HeaderMap,
    fence: F,
    on_deny: Deny,
) -> Response
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Send + 'static,
    Deny: FnOnce(E) -> FirstPollDeny + Send + 'static,
{
    let headers = json_headers(extra_headers);
    let body = fenced_body_stream(payload, fence, on_deny);
    (status, headers, body).into_response()
}

/// First-body-poll fenced `200 OK` JSON response.
pub fn fenced_json<F, Fut, E, Deny>(
    payload: Bytes,
    extra_headers: HeaderMap,
    fence: F,
    on_deny: Deny,
) -> Response
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Send + 'static,
    Deny: FnOnce(E) -> FirstPollDeny + Send + 'static,
{
    fenced_json_with_status(StatusCode::OK, payload, extra_headers, fence, on_deny)
}

/// Wraps a multi-record stream (such as an SSE feed) so that it ends immediately whenever
/// `signal` flips to revoked—even if the underlying stream is currently idle waiting for the next
/// event.
pub fn fenced_stream<S>(
    stream: S,
    signal: RevocationSignal,
) -> impl Stream<Item = S::Item> + Send
where
    S: Stream + Send + 'static,
    S::Item: Send + 'static,
{
    futures_util::stream::unfold((Box::pin(stream), signal), |(mut inner, mut sig)| async move {
        if sig.is_revoked() {
            return None;
        }
        let next = {
            let next_item = inner.next();
            let revoked = sig.revoked();
            futures_util::pin_mut!(next_item, revoked);
            match futures_util::future::select(revoked, next_item).await {
                Either::Left(((), _)) => None,
                Either::Right((item, _)) => item,
            }
        };
        if sig.is_revoked() {
            return None;
        }
        next.map(|item| (item, (inner, sig)))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use crate::identity::RevocationSwitch;

    #[tokio::test]
    async fn fenced_json_defers_to_first_poll_and_blocks_on_deny() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = Arc::clone(&calls);
        let resp = fenced_json(
            Bytes::from_static(br#"{"secret":"never"}"#),
            HeaderMap::new(),
            move || {
                calls_in.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>("revoked") }
            },
            |why| FirstPollDeny::ErrorBody(Bytes::from(format!(r#"{{"error":"{why}"}}"#))),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let bytes = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(&bytes[..], br#"{"error":"revoked"}"#);
    }

    #[tokio::test]
    async fn fenced_stream_cuts_immediately_even_while_idle() {
        let switch = Arc::new(RevocationSwitch::new());
        let inner = futures_util::stream::pending::<u32>();
        let s = fenced_stream(inner, switch.signal());
        futures_util::pin_mut!(s);

        let sw = Arc::clone(&switch);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            sw.revoke();
        });

        let item = tokio::time::timeout(std::time::Duration::from_secs(1), s.next())
            .await
            .expect("revocation must wake idle stream immediately");
        assert_eq!(item, None);
    }

    #[tokio::test]
    async fn fenced_stream_cuts_immediately_on_grant_expiry_even_while_idle() {
        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let switch = RevocationSwitch::with_expiry(Some(now_ms.saturating_add(40)));
        let inner = futures_util::stream::pending::<u32>();
        let s = fenced_stream(inner, switch.signal());
        futures_util::pin_mut!(s);

        let item = tokio::time::timeout(std::time::Duration::from_secs(1), s.next())
            .await
            .expect("grant expiration must wake and terminate idle stream");
        assert_eq!(item, None);
        assert!(switch.is_revoked());
    }

    #[tokio::test]
    async fn fenced_stream_cuts_immediately_when_bound_device_revokes() {
        let grant_sw = RevocationSwitch::new();
        let device_sw = Arc::new(RevocationSwitch::new());
        let grant = grant_sw
            .mint_grant_bound_at(&device_sw, "grt_1", "Alice", 1_u8, 0)
            .unwrap();
        let inner = futures_util::stream::pending::<u32>();
        let s = fenced_stream(inner, grant.revocation_signal());
        futures_util::pin_mut!(s);

        let dev = Arc::clone(&device_sw);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            dev.revoke();
        });

        let item = tokio::time::timeout(std::time::Duration::from_secs(1), s.next())
            .await
            .expect("bound device revocation must wake and terminate idle stream");
        assert_eq!(item, None);
        assert!(grant.is_revoked());
    }
}
