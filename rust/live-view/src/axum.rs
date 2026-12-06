//! Optional Axum HTTP/SSE delivery adapter for [`crate::LiveView`].
//!
//! Content-negotiates on `Accept`:
//! - `Accept: application/json` (default) → JSON [`crate::Snapshot`] (`{ cursor, value }`)
//! - `Accept: text/event-stream` (+ optional `?since=<cursor>`) → SSE stream of JSON [`crate::Frame`]s
//!
//! Every response sets `Cache-Control: no-store`.

use crate::{Cursor, Frame, Frames, LiveView, LiveViewError};
use axum::{
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_util::StreamExt;
use serde::Serialize;
use std::convert::Infallible;

/// Returns `true` when `Accept` explicitly includes `text/event-stream` with a non-zero quality
/// weight (RFC 9110: `q=0` explicitly excludes a media type).
pub fn wants_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',').any(|part| {
                let mut segments = part.split(';');
                let media = segments.next().unwrap_or("").trim();
                if !media.eq_ignore_ascii_case("text/event-stream") {
                    return false;
                }
                for param in segments {
                    if let Some((k, val)) = param.split_once('=') {
                        if k.trim().eq_ignore_ascii_case("q") {
                            if let Ok(q) = val.trim().parse::<f32>() {
                                if q <= 0.0 {
                                    return false;
                                }
                            }
                        }
                    }
                }
                true
            })
        })
}

/// Canonical HTTP status mapping for [`LiveViewError`], matching `@fourthplaces/live-view/http`.
pub fn error_status(err: LiveViewError) -> StatusCode {
    match err {
        LiveViewError::NotFound => StatusCode::NOT_FOUND,
        LiveViewError::Unauthenticated => StatusCode::UNAUTHORIZED,
        LiveViewError::Refused => StatusCode::FORBIDDEN,
        LiveViewError::Transport => StatusCode::BAD_GATEWAY,
    }
}

/// Convert a [`LiveView`] frame stream into an SSE [`Response`] with `Cache-Control: no-store`.
///
/// Awaits the first frame before sending `200 OK text/event-stream` so immediate auth, refusal,
/// or not-found errors return their real HTTP status (`401`/`403`/`404`) instead of a silent empty
/// `200 OK` stream. Terminates cleanly after emitting [`Frame::Revoke`].
pub async fn sse_response<S, P>(mut frames: Frames<S, P>) -> Response
where
    S: Serialize + Send + 'static,
    P: Serialize + Send + 'static,
{
    let first = match frames.next().await {
        Some(Ok(first)) => first,
        Some(Err(err)) => {
            let mut response = error_status(err).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return response;
        }
        None => {
            let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return response;
        }
    };

    let combined: Frames<S, P> =
        Box::pin(futures_util::stream::once(std::future::ready(Ok(first))).chain(frames));

    let stream = futures_util::stream::unfold(Some(combined), |state| async move {
        let mut frames = state?;
        match frames.next().await? {
            Ok(frame) => {
                let is_revoke = matches!(frame, Frame::Revoke);
                let data = serde_json::to_string(&frame).ok()?;
                let ev = Ok::<Event, Infallible>(Event::default().data(data));
                let next_state = if is_revoke { None } else { Some(frames) };
                Some((ev, next_state))
            }
            Err(_) => None,
        }
    });

    let mut response = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Deliver a [`LiveView`] as either a JSON [`crate::Snapshot`] or an SSE [`Frame`] stream
/// based on the request's `Accept` header.
pub async fn deliver<Q, S, P>(
    view: impl LiveView<Q, S, P> + 'static,
    query: Q,
    since: Option<Cursor>,
    headers: &HeaderMap,
) -> Response
where
    Q: Send + 'static,
    S: Serialize + Send + 'static,
    P: Serialize + Send + 'static,
{
    if wants_stream(headers) {
        return sse_response(view.watch(query, since)).await;
    }

    let mut response = match view.read(query).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(err) => error_status(err).into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
