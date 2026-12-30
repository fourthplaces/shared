//! `review-gate`: pure, domain-free multi-modal human-in-the-loop `ReviewGate` schema,
//! canonical SHA-256 digest binding, response validator, surface presentation classifier, and
//! hardened zero-dependency HTML renderer.
//!
//! Zero I/O, zero `tokio`, zero domain nouns, `#![forbid(unsafe_code)]`.

mod digest;
mod html;
mod notice;
mod types;
mod validate;

pub use digest::{canonical_digest, constant_time_str_eq};
pub use html::{
    escape_html, is_safe_media_uri, render_gate_html, render_gate_html_with_nonce,
    render_gates_inbox_html, render_safe_markdown, GateInboxRow,
};
pub use notice::{
    sanitize_notice_url, should_deliver, ChannelLocality, DeliveryVerdict, HumanNotice,
    NoticeAudience, NoticePolicy, NoticeUrgency,
};
pub use types::{
    GateResponse, InputField, InputOption, InputValue, ReviewArtifact, ReviewGate,
    ReviewGateError, SurfacePresentation,
};
pub use validate::{classify_presentation, validate_response, validate_response_at};
