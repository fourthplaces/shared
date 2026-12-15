//! The seals. A public trait that callers must be able to name in a bound but must never implement or call through is
//! written as `pub trait X: seal::Y`, with `Y` here: the module is private, so nobody outside the crate can name `Y`,
//! and a trait they cannot name they cannot implement. What a sealed trait does is written once, here, in the crate.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::answer::{OurSide, Reason, Trouble};
use crate::layout;
use crate::picture::Picture;

/// What every job's ending says about itself, so `Unanswered<R>` writes `money_stopped` and `trouble` once and not once
/// per reason type. No catch-all in any impl: a new arm cannot compile until it says whose trouble it is.
pub trait Reasoned {
    fn trouble(&self) -> Trouble;

    /// True exactly when the budget said no, which is the one trouble that means "finish this unit of work", never "failed" and never "retry".
    fn money_stopped(&self) -> bool {
        matches!(self.trouble(), Trouble::Money)
    }
}

/// An input laid out for the model: an optional shared cacheable prefix, the user block's text,
/// and for a page the page attached to it.
pub struct Laid {
    pub cached_prefix: Option<String>,
    pub user: String,
    pub picture: Option<Picture>,
    /// The input as JSON, which the scripted vendor answers by (a function of the input, not of the layout it was shown in). `None` for a page.
    pub value: Option<Arc<Value>>,
}

/// How an input becomes a user block. Free, and before any hold: a page that is empty or over its size limit, and an input that cannot be
/// written as JSON, end the call here.
pub trait Asked {
    fn lay_out(&self) -> Result<Laid, Reason>;
}

impl<T: Serialize + JsonSchema + Sync> Asked for T {
    fn lay_out(&self) -> Result<Laid, Reason> {
        let Ok(value) = serde_json::to_value(self) else {
            return Err(Reason::OnOurSide(OurSide::INPUT_CANNOT_BE_WRITTEN));
        };
        Ok(Laid { cached_prefix: None, user: layout::user(&value), picture: None, value: Some(Arc::new(value)) })
    }
}

/// The five kinds of job (`json`, `decide`, `embed`, `transcribe`, `chat`) and nothing else, so a caller cannot invent a sixth to hang
/// a `.tool` or a `.validate` on.
pub trait Job {}

/// What a tool's arguments can be: a Rust type, or `ValidArguments`. The two have one impl each, in `tool.rs`, beside the three steps they share.
pub trait Arguments {}
