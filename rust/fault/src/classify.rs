use std::io;

use crate::code::{Basis, Code};
use crate::fault::{Fault, StatusDetail};

/// Classify an OS process-spawn [`io::Error`] into an authoritative [`Basis::Runtime`] [`Fault`]
/// plus optional [`StatusDetail::OsError`].
///
/// Uses only standard OS error kinds and portable errno values (`E2BIG` = 7 on Unix,
/// `ERROR_FILENAME_EXCED_RANGE` = 206 on Windows).
#[must_use]
pub fn classify_spawn_error(err: &io::Error) -> (Fault, Option<StatusDetail>) {
    let raw = err.raw_os_error();
    let status = raw.map(StatusDetail::OsError);
    let code = if err.kind() == io::ErrorKind::NotFound {
        Code::LaunchMissing
    } else if is_arg_list_too_long(raw) {
        Code::LaunchTooLarge
    } else {
        Code::LaunchFailed
    };
    (Fault::new(code, Basis::Runtime), status)
}

const fn is_arg_list_too_long(raw: Option<i32>) -> bool {
    #[cfg(unix)]
    {
        matches!(raw, Some(7))
    }
    #[cfg(windows)]
    {
        matches!(raw, Some(206))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = raw;
        false
    }
}

/// Parse an RFC 9110 `Retry-After` delta-seconds header value into milliseconds.
///
/// Caps at `u32::MAX` (~49.7 days). Returns `None` for empty strings, negative values, or
/// non-numeric strings (such as HTTP-date formats).
#[must_use]
pub fn parse_retry_after_ms(header_value: &str) -> Option<u32> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = trimmed.parse::<u64>().ok()?;
    let ms = secs.saturating_mul(1_000);
    Some(u32::try_from(ms).unwrap_or(u32::MAX))
}

/// Classify an HTTP status code into a structured [`Fault`].
///
/// Returns `None` for non-error statuses (`< 400`). Non-transient capability errors (`501 Not
/// Implemented`, `505 HTTP Version Not Supported`) are intentionally **not** classified as
/// backoff-retryable [`Code::Unavailable`]; unrecognized statuses degrade to
/// `Fault::new(Code::Unknown, Basis::Unclassified)`.
#[must_use]
pub const fn classify_http_status(status: u16, retry_after_ms: Option<u32>) -> Option<Fault> {
    if status < 400 {
        return None;
    }
    let (code, basis) = match status {
        401 => (Code::AuthRejected, Basis::StructuredProtocol),
        402 => (Code::PaymentRequired, Basis::StructuredProtocol),
        403 => (Code::AccessDenied, Basis::StructuredProtocol),
        408 => (Code::DeadlineExceeded, Basis::StructuredProtocol),
        413 => (Code::InputTooLarge, Basis::StructuredProtocol),
        429 => (Code::RateLimited, Basis::StructuredProtocol),
        400 | 422 => (Code::InputRejected, Basis::StructuredProtocol),
        // Permanent protocol/capability server responses must not trigger transient backoff retries.
        501 | 505 => (Code::Unknown, Basis::Unclassified),
        500..=599 => (Code::Unavailable, Basis::StructuredProtocol),
        _ => (Code::Unknown, Basis::Unclassified),
    };
    let mut f = Fault::new(code, basis);
    if matches!(code, Code::RateLimited | Code::Unavailable) {
        if let Some(ms) = retry_after_ms {
            f = f.with_retry_after_ms(ms);
        }
    }
    Some(f)
}
