use std::collections::VecDeque;

use serde::{de, Deserialize, Deserializer, Serialize};

/// How stream capture terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureEnd {
    Eof,
    ReadFailed,
    DrainDeadline,
}

/// Bounded head-plus-tail byte capture of a diagnostic byte stream (process output, HTTP body, etc.).
///
/// Intentionally does **not** implement `Serialize`, `Debug`, `Display`, or `disclosure::Disclosed`:
/// raw diagnostic output stays strictly on the local host and cannot accidentally leak into wire
/// DTOs, logs, or exported payloads.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedStream {
    head: Vec<u8>,
    tail: Vec<u8>,
    observed_bytes: u64,
    omitted_bytes: u64,
    end: CaptureEnd,
    transformed: bool,
}

impl CapturedStream {
    /// Leading captured bytes (up to `head_limit`).
    #[must_use]
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// Trailing captured bytes after `head` (up to `tail_limit`, zero overlap with `head`).
    #[must_use]
    pub fn tail(&self) -> &[u8] {
        &self.tail
    }

    /// Total bytes observed before EOF or drain cutoff.
    #[must_use]
    pub const fn observed_bytes(&self) -> u64 {
        self.observed_bytes
    }

    /// Bytes dropped between `head` and `tail` (0 when the entire stream fit in memory).
    #[must_use]
    pub const fn omitted_bytes(&self) -> u64 {
        self.omitted_bytes
    }

    /// How capture ended.
    #[must_use]
    pub const fn end(&self) -> CaptureEnd {
        self.end
    }

    /// True when any bytes were omitted between `head` and `tail`.
    #[must_use]
    pub const fn was_truncated(&self) -> bool {
        self.omitted_bytes > 0
    }

    /// True when retained bytes have been transformed (e.g. redacted) after capture.
    #[must_use]
    pub const fn was_transformed(&self) -> bool {
        self.transformed
    }

    /// Return the exact, unmodified stream bytes **only** when zero bytes were omitted, capture
    /// reached [`CaptureEnd::Eof`], and retained bytes have not been transformed via
    /// [`Self::map_bytes_preserving_meta`].
    ///
    /// Protocol parsers (JSON, RPC frames, structured stdout) MUST use this method instead of
    /// [`Self::local_lossy_preview`], ensuring truncation, transformation, or read/drain errors
    /// can never silently corrupt or masquerade as malformed protocol output.
    #[must_use]
    pub fn complete_bytes(&self) -> Option<Vec<u8>> {
        if self.transformed || self.omitted_bytes > 0 || !matches!(self.end, CaptureEnd::Eof) {
            return None;
        }
        let mut exact = Vec::with_capacity(self.head.len().saturating_add(self.tail.len()));
        exact.extend_from_slice(&self.head);
        exact.extend_from_slice(&self.tail);
        Some(exact)
    }

    /// Transform retained bytes (for example, scrubbing secrets) while preserving original
    /// `observed_bytes`, `omitted_bytes`, and `end` metadata.
    ///
    /// Marks the resulting stream as transformed (`was_transformed() == true`), so
    /// [`Self::complete_bytes`] returns `None` afterward. When `omitted_bytes == 0`, transforms
    /// the contiguous `head + tail` bytes together so a token or multi-byte UTF-8 sequence
    /// straddling `head_limit` is handled intact.
    #[must_use]
    pub fn map_bytes_preserving_meta(&self, mut transform: impl FnMut(&[u8]) -> Vec<u8>) -> Self {
        if self.omitted_bytes == 0 {
            let mut joined = Vec::with_capacity(self.head.len().saturating_add(self.tail.len()));
            joined.extend_from_slice(&self.head);
            joined.extend_from_slice(&self.tail);
            return Self {
                head: transform(&joined),
                tail: Vec::new(),
                observed_bytes: self.observed_bytes,
                omitted_bytes: 0,
                end: self.end,
                transformed: true,
            };
        }
        Self {
            head: transform(&self.head),
            tail: transform(&self.tail),
            observed_bytes: self.observed_bytes,
            omitted_bytes: self.omitted_bytes,
            end: self.end,
            transformed: true,
        }
    }

    /// Render a lossy local-only UTF-8 diagnostic preview with an explicit truncation marker if
    /// bytes were omitted.
    ///
    /// When `omitted_bytes == 0`, concatenates `head + tail` before decoding so multi-byte UTF-8
    /// characters straddling `head_limit` are never split into replacement characters.
    /// Never use this output for structured protocol parsing — use [`Self::complete_bytes`].
    #[must_use]
    pub fn local_lossy_preview(&self) -> String {
        if self.omitted_bytes == 0 {
            if self.tail.is_empty() {
                return String::from_utf8_lossy(&self.head).into_owned();
            }
            let mut joined = Vec::with_capacity(self.head.len().saturating_add(self.tail.len()));
            joined.extend_from_slice(&self.head);
            joined.extend_from_slice(&self.tail);
            return String::from_utf8_lossy(&joined).into_owned();
        }
        let mut out = String::from_utf8_lossy(&self.head).into_owned();
        out.push_str(&format!("\n[... {} bytes omitted ...]\n", self.omitted_bytes));
        if !self.tail.is_empty() {
            out.push_str(&String::from_utf8_lossy(&self.tail));
        }
        out
    }
}

/// Pure incremental head-plus-tail byte accumulator.
///
/// Below `head_limit + tail_limit`, preserves every byte with zero overlap. Above that cap, keeps
/// the first `head_limit` bytes and the last `tail_limit` bytes while counting `omitted_bytes`.
pub struct Capture {
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    observed_bytes: u64,
    omitted_bytes: u64,
}

impl Capture {
    /// Default capture retention budget: 16 KiB head + 112 KiB tail = 128 KiB retained bytes per stream.
    pub const DEFAULT_HEAD_LIMIT: usize = 16 * 1024;
    pub const DEFAULT_TAIL_LIMIT: usize = 112 * 1024;

    /// Create a new capture with explicit retained byte caps.
    #[must_use]
    pub fn new(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head_limit,
            tail_limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            observed_bytes: 0,
            omitted_bytes: 0,
        }
    }

    /// Create a capture with the default 16 KiB head + 112 KiB tail retained-bytes budget.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(Self::DEFAULT_HEAD_LIMIT, Self::DEFAULT_TAIL_LIMIT)
    }

    /// Push the next observed chunk of bytes.
    pub fn push(&mut self, mut chunk: &[u8]) {
        self.observed_bytes = self.observed_bytes.saturating_add(chunk.len() as u64);
        if self.head.len() < self.head_limit {
            let take = (self.head_limit - self.head.len()).min(chunk.len());
            if let Some((to_head, rest)) = chunk.split_at_checked(take) {
                self.head.extend_from_slice(to_head);
                chunk = rest;
            }
        }
        if chunk.is_empty() {
            return;
        }
        if self.tail_limit == 0 {
            self.omitted_bytes = self.omitted_bytes.saturating_add(chunk.len() as u64);
            return;
        }
        if chunk.len() >= self.tail_limit {
            let drop_from_tail = self.tail.len() as u64;
            let drop_from_chunk = (chunk.len() - self.tail_limit) as u64;
            self.omitted_bytes = self
                .omitted_bytes
                .saturating_add(drop_from_tail)
                .saturating_add(drop_from_chunk);
            self.tail.clear();
            let start = chunk.len() - self.tail_limit;
            if let Some(keep) = chunk.get(start..) {
                self.tail.extend(keep.iter().copied());
            }
            return;
        }
        let needed = self
            .tail
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(self.tail_limit);
        if needed > 0 {
            let _ = self.tail.drain(..needed);
            self.omitted_bytes = self.omitted_bytes.saturating_add(needed as u64);
        }
        self.tail.extend(chunk.iter().copied());
    }

    /// Finalize into an immutable [`CapturedStream`].
    #[must_use]
    pub fn finish(self, end: CaptureEnd) -> CapturedStream {
        CapturedStream {
            head: self.head,
            tail: self.tail.into_iter().collect(),
            observed_bytes: self.observed_bytes,
            omitted_bytes: self.omitted_bytes,
            end,
            transformed: false,
        }
    }
}

/// Opaque local-host identifier pointing to stored [`Evidence`].
///
/// Safe to include in an operator wire view because possessing the ID grants no access without
/// separate local host authorization. Leading dots and `..` are forbidden so joining an
/// [`EvidenceRef`] to a local directory cannot traverse paths.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct EvidenceRef(String);

impl EvidenceRef {
    /// Construct a validated opaque reference (`[A-Za-z0-9][A-Za-z0-9_.-]{0,63}`, no `..`).
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let s = raw.into();
        let trimmed = s.trim();
        let first = trimmed.bytes().next()?;
        if !first.is_ascii_alphanumeric()
            || trimmed.len() > 64
            || trimmed.contains("..")
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return None;
        }
        Some(Self(trimmed.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for EvidenceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| de::Error::custom("invalid evidence reference"))
    }
}

/// Transport-specific local-only diagnostic payload captured for a failed attempt.
///
/// Intentionally implements **neither** `Serialize`, `Debug`, `Display`, nor `disclosure::Disclosed`.
pub enum EvidencePayload {
    /// Child process streams and exit metadata.
    Process {
        stdout: CapturedStream,
        stderr: CapturedStream,
        exit_code: Option<i32>,
        os_error: Option<i32>,
    },
    /// HTTP, RPC, or network response payload.
    Response {
        status_code: Option<u16>,
        body: CapturedStream,
    },
    /// Single bounded diagnostic stream for other transports.
    Stream { stream: CapturedStream },
}

/// Strictly local-only diagnostic evidence bundle captured for an attempt.
///
/// Intentionally implements **neither** `Serialize`, `Debug`, `Display`, nor
/// `disclosure::Disclosed`. It cannot be exported via `disclosure::Exportable::authorize`
/// or accidentally formatted into external surfaces.
pub struct Evidence {
    reference: EvidenceRef,
    payload: EvidencePayload,
    hint_id: Option<&'static str>,
}

impl Evidence {
    #[must_use]
    pub fn new(
        reference: EvidenceRef,
        payload: EvidencePayload,
        hint_id: Option<&'static str>,
    ) -> Self {
        Self {
            reference,
            payload,
            hint_id,
        }
    }

    /// Construct process-execution diagnostic evidence (`stdout`, `stderr`, exit status, OS errno).
    #[must_use]
    pub fn process(
        reference: EvidenceRef,
        stdout: CapturedStream,
        stderr: CapturedStream,
        exit_code: Option<i32>,
        os_error: Option<i32>,
        hint_id: Option<&'static str>,
    ) -> Self {
        Self::new(
            reference,
            EvidencePayload::Process {
                stdout,
                stderr,
                exit_code,
                os_error,
            },
            hint_id,
        )
    }

    /// Construct HTTP/RPC response diagnostic evidence.
    #[must_use]
    pub fn response(
        reference: EvidenceRef,
        status_code: Option<u16>,
        body: CapturedStream,
        hint_id: Option<&'static str>,
    ) -> Self {
        Self::new(
            reference,
            EvidencePayload::Response { status_code, body },
            hint_id,
        )
    }

    /// Construct generic single-stream diagnostic evidence.
    #[must_use]
    pub fn stream(
        reference: EvidenceRef,
        stream: CapturedStream,
        hint_id: Option<&'static str>,
    ) -> Self {
        Self::new(reference, EvidencePayload::Stream { stream }, hint_id)
    }

    #[must_use]
    pub fn reference(&self) -> &EvidenceRef {
        &self.reference
    }

    #[must_use]
    pub fn payload(&self) -> &EvidencePayload {
        &self.payload
    }

    #[must_use]
    pub const fn hint_id(&self) -> Option<&'static str> {
        self.hint_id
    }
}
