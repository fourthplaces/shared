#![cfg(feature = "axum")]

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, Request, StatusCode, Uri},
    routing::get,
    Router,
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use live_view::{
    axum::{deliver, error_status, wants_stream},
    ordered_list, Binding, Cursor, Frame, HmacSigner, Host, LiveViewError, ReadError, Snapshot,
    Splice, Wakeup,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tower::ServiceExt;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    id: String,
    text: String,
}

#[derive(Clone)]
struct AppState {
    host: Host,
    rows: Arc<Mutex<Option<Vec<Row>>>>,
    wakes: broadcast::Sender<()>,
}

async fn view_handler(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> axum::response::Response {
    let since = uri.query().and_then(|q| {
        q.split('&')
            .find_map(|pair| pair.strip_prefix("since="))
            .map(|s| Cursor(s.to_string()))
    });
    let rows_for_read = state.rows.clone();
    let wakes_for_topics = state.wakes.clone();
    let view = state.host.define(
        Binding {
            reader: "test-reader".into(),
            authority_scope: "test-scope".into(),
            representation: "test/rows/v1".into(),
        },
        move |_q: ()| {
            let rows = rows_for_read.clone();
            Box::pin(async move {
                let guard = rows.lock().unwrap_or_else(|e| e.into_inner());
                guard.clone().ok_or(ReadError::Revoked)
            })
        },
        move |_q: &()| {
            let rx = wakes_for_topics.subscribe();
            Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
                match rx.recv().await {
                    Ok(()) => Some((Wakeup::Changed, rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => Some((Wakeup::CatchUp, rx)),
                    Err(broadcast::error::RecvError::Closed) => None,
                }
            }))
        },
        Some(Arc::new(ordered_list(|r: &Row| r.id.clone()))),
    );
    deliver(view, (), since, &headers).await
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/live/rows", get(view_handler))
        .with_state(state)
}

#[test]
fn header_negotiation_and_error_status_mapping() {
    let mut h = HeaderMap::new();
    assert!(!wants_stream(&h));
    h.insert(header::ACCEPT, "application/json".parse().unwrap());
    assert!(!wants_stream(&h));
    h.insert(
        header::ACCEPT,
        "text/event-stream; q=1, application/json; q=0.5"
            .parse()
            .unwrap(),
    );
    assert!(wants_stream(&h));
    h.insert(
        header::ACCEPT,
        "application/json, text/event-stream;q=0".parse().unwrap(),
    );
    assert!(!wants_stream(&h));

    assert_eq!(error_status(LiveViewError::NotFound), StatusCode::NOT_FOUND);
    assert_eq!(
        error_status(LiveViewError::Unauthenticated),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(error_status(LiveViewError::Refused), StatusCode::FORBIDDEN);
    assert_eq!(
        error_status(LiveViewError::Transport),
        StatusCode::BAD_GATEWAY
    );
}

#[tokio::test]
async fn delivers_json_snapshot_sse_patches_unchanged_resume_and_revoke() {
    let (wakes, _) = broadcast::channel(16);
    let state = AppState {
        host: Host::new(HmacSigner::new(&[7u8; 32])),
        rows: Arc::new(Mutex::new(Some(vec![Row {
            id: "r1".into(),
            text: "first".into(),
        }]))),
        wakes,
    };

    // 1. JSON snapshot read sets Cache-Control: no-store and returns signed Snapshot
    let resp = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/live/rows")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let snap: Snapshot<Vec<Row>> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(snap.value.len(), 1);
    assert_eq!(snap.value[0].id, "r1");

    // 2. SSE resume with ?since=<cursor> emits Unchanged, then ordered_list Patch, then Revoke
    let resp = app(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/live/rows?since={}", snap.cursor.0))
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let mut body = resp.into_body().into_data_stream();

    let first_chunk = body.next().await.unwrap().unwrap();
    let first_text = std::str::from_utf8(&first_chunk).unwrap();
    let first_json = first_text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .unwrap()
        .trim();
    let frame1: Frame<Vec<Row>, Vec<Splice<Row>>> = serde_json::from_str(first_json).unwrap();
    assert_eq!(
        frame1,
        Frame::Unchanged {
            cursor: snap.cursor.clone()
        }
    );

    // Mutate state & notify -> Patch frame
    {
        let mut guard = state.rows.lock().unwrap();
        guard.as_mut().unwrap().push(Row {
            id: "r2".into(),
            text: "second".into(),
        });
    }
    let _ = state.wakes.send(());

    let second_chunk = body.next().await.unwrap().unwrap();
    let second_text = std::str::from_utf8(&second_chunk).unwrap();
    let second_json = second_text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .unwrap()
        .trim();
    let frame2: Frame<Vec<Row>, Vec<Splice<Row>>> = serde_json::from_str(second_json).unwrap();
    match frame2 {
        Frame::Patch {
            base,
            cursor,
            patch,
            truncated,
        } => {
            assert_eq!(base, snap.cursor);
            assert_ne!(cursor, snap.cursor);
            assert!(!truncated);
            assert_eq!(patch.len(), 1);
            assert_eq!(patch[0].index, 1);
            assert_eq!(patch[0].delete_count, 0);
            assert_eq!(patch[0].insert[0].id, "r2");
        }
        other => panic!("expected Patch frame, got {other:?}"),
    }

    // Revoke -> emits Frame::Revoke then closes stream cleanly
    {
        let mut guard = state.rows.lock().unwrap();
        *guard = None;
    }
    let _ = state.wakes.send(());

    let third_chunk = body.next().await.unwrap().unwrap();
    let third_text = std::str::from_utf8(&third_chunk).unwrap();
    let third_json = third_text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .unwrap()
        .trim();
    let frame3: Frame<Vec<Row>, Vec<Splice<Row>>> = serde_json::from_str(third_json).unwrap();
    assert_eq!(frame3, Frame::Revoke);
    assert!(body.next().await.is_none());

    // 3. Subsequent JSON read after revoke returns 404 NotFound
    let revoked_resp = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/live/rows")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked_resp.status(), StatusCode::NOT_FOUND);

    // 4. Fresh SSE connect (no `since`) after revoke returns 404 NotFound BEFORE opening SSE
    //    (prevents 200 OK empty stream -> infinite client retry loop!).
    let revoked_sse_fresh = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/live/rows")
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked_sse_fresh.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        revoked_sse_fresh
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // 5. Reconnecting SSE client carrying `?since=<old_cursor>` after revoke receives `Frame::Revoke`
    //    so it immediately clears stale revoked bytes from memory!
    let revoked_sse_resume = app(state)
        .oneshot(
            Request::builder()
                .uri(format!("/live/rows?since={}", snap.cursor.0))
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked_sse_resume.status(), StatusCode::OK);
    let mut resume_body = revoked_sse_resume.into_body().into_data_stream();
    let resume_chunk = resume_body.next().await.unwrap().unwrap();
    let resume_text = std::str::from_utf8(&resume_chunk).unwrap();
    let resume_json = resume_text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .unwrap()
        .trim();
    let resume_frame: Frame<Vec<Row>, Vec<Splice<Row>>> =
        serde_json::from_str(resume_json).unwrap();
    assert_eq!(resume_frame, Frame::Revoke);
    assert!(resume_body.next().await.is_none());
}

#[tokio::test]
async fn sse_handles_multiple_accept_headers_midstream_refusal_and_first_frame_serialization_error() {
    use live_view::axum::{sse_response, wants_stream};

    // Multiple Accept header lines (RFC 9110 §5.2): second line requests SSE.
    let mut headers = axum::http::HeaderMap::new();
    headers.append(header::ACCEPT, "application/json;q=0".parse().unwrap());
    headers.append(header::ACCEPT, "text/event-stream".parse().unwrap());
    assert!(wants_stream(&headers));

    // Mid-stream Refused error after Replace emits Frame::Revoke and closes cleanly.
    let frames: live_view::Frames<u32, live_view::Never> = Box::pin(futures_util::stream::iter([
        Ok(Frame::Replace {
            cursor: Cursor("c1".into()),
            value: 1,
            truncated: false,
        }),
        Err(LiveViewError::Refused),
    ]));
    let resp = sse_response(frames).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();
    let mut received: Vec<Frame<u32, live_view::Never>> = Vec::new();
    while let Some(chunk) = body.next().await {
        let bytes = chunk.unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        for line in text.lines() {
            if let Some(json) = line.strip_prefix("data:") {
                received.push(serde_json::from_str(json.trim()).unwrap());
            }
        }
    }
    assert_eq!(
        received,
        vec![
            Frame::Replace {
                cursor: Cursor("c1".into()),
                value: 1,
                truncated: false,
            },
            Frame::Revoke,
        ]
    );

    // Unserializable first frame returns 500 instead of committing an empty 200 OK stream.
    let mut bad_map = std::collections::BTreeMap::new();
    bad_map.insert((1u8, 2u8), "x");
    let bad_frames: live_view::Frames<std::collections::BTreeMap<(u8, u8), &'static str>, live_view::Never> =
        Box::pin(futures_util::stream::iter([Ok(Frame::Replace {
            cursor: Cursor("c1".into()),
            value: bad_map,
            truncated: false,
        })]));
    let bad_resp = sse_response(bad_frames).await;
    assert_eq!(bad_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
