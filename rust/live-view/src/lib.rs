#[cfg(feature = "axum")]
pub mod axum;
mod codecs;
mod host;
pub use codecs::*;
pub use host::*;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub String);

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot<S> {
    pub cursor: Cursor,
    pub value: S,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Value returned by a bounded LiveView reader alongside whether more rows existed beyond the cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounded<S> {
    pub value: S,
    pub truncated: bool,
}

impl<S> Bounded<S> {
    pub fn complete(value: S) -> Self {
        Self {
            value,
            truncated: false,
        }
    }
}

impl<T> Bounded<Vec<T>> {
    /// Truncates a `LIMIT N + 1` query result to at most `limit` items and sets `truncated`
    /// iff more than `limit` rows were fetched.
    pub fn from_limit(mut items: Vec<T>, limit: usize) -> Self {
        let truncated = items.len() > limit;
        if truncated {
            items.truncate(limit);
        }
        Self {
            value: items,
            truncated,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame<S, P = Never> {
    Replace {
        cursor: Cursor,
        value: S,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    Patch {
        base: Cursor,
        cursor: Cursor,
        patch: P,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    Unchanged {
        cursor: Cursor,
    },
    Revoke,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Never {}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveViewError {
    Transport,
    Unauthenticated,
    NotFound,
    Refused,
}
impl LiveViewError {
    pub fn retryable(self) -> bool {
        self == Self::Transport
    }
}
pub trait Codec<S, P>: Send + Sync {
    fn diff(&self, before: &S, after: &S) -> Option<P>;
    fn apply(&self, value: &S, patch: &P) -> Option<S>;
}
#[derive(Debug, PartialEq)]
pub enum Applied<S> {
    Ready(Snapshot<S>),
    Reset,
    Revoked,
}
pub fn reduce_frame<S, P>(
    current: Option<Snapshot<S>>,
    frame: Frame<S, P>,
    apply: impl FnOnce(&S, &P) -> Option<S>,
) -> Applied<S> {
    use Applied::*;
    match frame {
        Frame::Replace {
            value,
            cursor,
            truncated,
        } => Ready(Snapshot {
            value,
            cursor,
            truncated,
        }),
        Frame::Unchanged { cursor } => current.map_or(Reset, |s| {
            Ready(Snapshot {
                cursor,
                value: s.value,
                truncated: s.truncated,
            })
        }),
        Frame::Revoke => Revoked,
        Frame::Patch {
            cursor,
            base,
            patch,
            truncated,
        } => match current {
            Some(s) if s.cursor == cursor => Ready(s),
            Some(s) if s.cursor == base => apply(&s.value, &patch).map_or(Reset, |value| {
                Ready(Snapshot {
                    cursor,
                    value,
                    truncated,
                })
            }),
            _ => Reset,
        },
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Timeline<S, P> {
    pub base: S,
    pub patches: Vec<Option<P>>,
}
pub fn diff_timeline<S: Clone, P>(
    revisions: &[S],
    codec: &impl Codec<S, P>,
) -> Option<Timeline<S, P>> {
    Some(Timeline {
        base: revisions.first()?.clone(),
        patches: revisions
            .windows(2)
            .map(|w| codec.diff(&w[0], &w[1]))
            .collect(),
    })
}
pub fn at_step<S: Clone, P>(
    bundle: &Timeline<S, P>,
    step: usize,
    codec: &impl Codec<S, P>,
) -> Option<S> {
    bundle
        .patches
        .get(..step)?
        .iter()
        .flatten()
        .try_fold(bundle.base.clone(), |s, p| codec.apply(&s, p))
}
