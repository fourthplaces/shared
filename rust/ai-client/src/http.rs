//! The HTTP clients the vendors share, and the failure facts every HTTP exchange has. A vendor keeps its own
//! private fault type (design 6); only what every exchange can suffer lives here.

use std::error::Error;
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};

use crate::vendor::BodyFailed;

/// A backstop only: every attempt has its own give-up (a model's measured bound, or the gateway's 120 s) inside the
/// paid closure. This is the ceiling above all of them, so a request that somehow outlives its give-up still ends.
const BACKSTOP: Duration = Duration::from_secs(130);
const CONNECT: Duration = Duration::from_secs(10);

/// `Client::new` is banned (every outside call has a timeout), so this builds one. Building can fail only when the
/// TLS stack cannot start; `AiClient::new` cannot fail, so that is a typed state every call reports, not a panic.
#[derive(Clone)]
pub(crate) enum Http {
    Ready(reqwest::Client),
    Broken,
}

impl Http {
    pub(crate) fn build() -> Http {
        match reqwest::Client::builder()
            .timeout(BACKSTOP)
            .connect_timeout(CONNECT)
            // An API endpoint that redirects is not the endpoint we meant, and the key must never follow it to
            // another host: a 3xx is reported as an unrecognised status instead.
            .redirect(reqwest::redirect::Policy::none())
            .build() {
            Ok(client) => Http::Ready(client),
            Err(_) => Http::Broken,
        }
    }

    /// The client an audio upload goes through. NO total timeout and NO read timeout: reqwest arms its read timeout
    /// while it waits for response headers, and a streamed upload gets none until its last byte, so any figure kills
    /// a large file mid-send; the attempt's own time limit is the bound. `pool_max_idle_per_host(0)`: a streamed body
    /// cannot be replayed, so a stale pooled connection must not be able to burn a paid attempt.
    pub(crate) fn build_upload() -> Http {
        match reqwest::Client::builder()
            .connect_timeout(CONNECT)
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .build() {
            Ok(client) => Http::Ready(client),
            Err(_) => Http::Broken,
        }
    }
}

/// The transcriber's HTTP, with the key already in its header: `Transcriber::ready` hands one back and `send` takes
/// it, so a transcriber that is not ready has no way to reach `send`.
#[derive(Clone)]
pub(crate) struct AuthedHttp {
    pub(crate) api: reqwest::Client,
    pub(crate) upload: reqwest::Client,
    pub(crate) auth: HeaderValue,
}

/// `Bearer <key>`, marked sensitive so no log line or debug print of the header shows the key. `None` when the key
/// cannot be a header value (a newline, a BOM): the caller reports "key refused" at the first call, before any hold.
pub(crate) fn bearer(key: &str) -> Option<HeaderValue> {
    match HeaderValue::from_str(&format!("Bearer {key}")) {
        Ok(mut value) => {
            value.set_sensitive(true);
            Some(value)
        }
        Err(_) => None,
    }
}

/// The key as given, with no scheme word: AssemblyAI takes it bare (the probe's calls did, and were accepted).
/// Sensitive and refused the same way as `bearer`.
pub(crate) fn bare(key: &str) -> Option<HeaderValue> {
    match HeaderValue::from_str(key) {
        Ok(mut value) => {
            value.set_sensitive(true);
            Some(value)
        }
        Err(_) => None,
    }
}

/// No answer came: the time limit or the connect timeout fired, or the connection broke. Not
/// `archive::Ending::Lost`, which means the process died.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NoReply {
    Hung,
    Dropped,
}

/// A transport error reduced to the one fact every vendor shares. Its text can carry the address and is dropped.
pub(crate) fn no_reply(e: &reqwest::Error) -> NoReply {
    if e.is_timeout() {
        NoReply::Hung
    } else {
        NoReply::Dropped
    }
}

/// What a read of a vendor's reply can suffer: nothing came, or the reply was over its cap. Our own body cannot break
/// here (these requests carry none of the caller's), so there is no arm for that.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TransferFailed {
    NoReply(NoReply),
    TooLarge,
}

/// The streamed upload alone adds the one arm only it can produce: the caller's own body ended in an error.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UploadFailed {
    Transfer(TransferFailed),
    BodyFailed,
}

/// One POST of bytes we built. A transport error is reduced to `NoReply`. The reply is read whole: its vendors
/// answer in kilobytes.
pub(crate) async fn post(client: &reqwest::Client, url: &str, auth: &HeaderValue, body: Vec<u8>) -> Result<(u16, Vec<u8>), NoReply> {
    post_headers(client, url, &[(AUTHORIZATION.as_str(), auth.clone())], body).await
}

/// One POST of JSON bytes with explicit headers (e.g. `x-api-key` + `anthropic-version`).
pub(crate) async fn post_headers(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, HeaderValue)],
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), NoReply> {
    let mut request = client.post(url).header(CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(*name, value.clone());
    }
    let response = match request.body(body).send().await {
        Ok(r) => r,
        Err(e) => return Err(no_reply(&e)),
    };
    let code = response.status().as_u16();
    match response.bytes().await {
        Ok(bytes) => Ok((code, bytes.to_vec())),
        Err(e) => Err(no_reply(&e)),
    }
}

/// Why a capped read stopped, before it is sorted for the one caller that asked.
enum Stopped {
    Over,
    Request(reqwest::Error),
}

/// Send, then read the reply at most `cap` bytes: a vendor that answers with more is never held in memory.
async fn read_capped(request: reqwest::RequestBuilder, cap: usize) -> Result<(u16, Vec<u8>), Stopped> {
    let mut response = request.send().await.map_err(Stopped::Request)?;
    let code = response.status().as_u16();
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(piece)) => {
                if body.len().saturating_add(piece.len()) > cap {
                    return Err(Stopped::Over);
                }
                body.extend_from_slice(&piece);
            }
            Ok(None) => return Ok((code, body)),
            Err(e) => return Err(Stopped::Request(e)),
        }
    }
}

/// A request with no body of the caller's (submit, poll, paragraphs), its reply capped.
pub(crate) async fn send_capped(request: reqwest::RequestBuilder, cap: usize) -> Result<(u16, Vec<u8>), TransferFailed> {
    read_capped(request, cap).await.map_err(|stopped| match stopped {
        Stopped::Over => TransferFailed::TooLarge,
        Stopped::Request(e) => TransferFailed::NoReply(no_reply(&e)),
    })
}

/// The streamed upload. A failure of the caller's own body is found on the request error's source chain and is never
/// a `NoReply`: the world would pay a retry for a fault in our store, which a retry cannot fix.
pub(crate) async fn send_upload(request: reqwest::RequestBuilder, cap: usize) -> Result<(u16, Vec<u8>), UploadFailed> {
    read_capped(request, cap).await.map_err(|stopped| match stopped {
        Stopped::Over => UploadFailed::Transfer(TransferFailed::TooLarge),
        Stopped::Request(e) if our_body_failed(&e) => UploadFailed::BodyFailed,
        Stopped::Request(e) => UploadFailed::Transfer(TransferFailed::NoReply(no_reply(&e))),
    })
}

fn our_body_failed(error: &reqwest::Error) -> bool {
    let mut cause = error.source();
    while let Some(inner) = cause {
        if inner.is::<BodyFailed>() {
            return true;
        }
        cause = inner.source();
    }
    false
}
