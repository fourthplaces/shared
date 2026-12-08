//! Tools: one trait whether Rust wrote the schema or a chat window sent it at run time. The model writes arguments; ai-client strips the nulls it wrote for
//! properties it omitted, checks what is left against the schema AS DECLARED, and only then decodes and runs. A call that fails any step is answered to the
//! model in our words and never reaches `execute`, so the thing acted on is the thing validated. rig's `DynamicTool` is a second shape with a `Value` in and
//! a callback over `Value`, and its check is partial on purpose (a remote `$ref` is accepted, `pattern` and `format` are ignored); this is one path for both.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use jsonschema::{Draft, Validator};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::answer::Trouble;
use crate::call::Boxed;
use crate::schema;
use crate::seal;
use crate::vendor::WireTool;

/// A function the model may call in a chat. A struct of the caller's, borrowing what it needs (a gate, a sink): `.tool(t)` takes it for the length of the call.
pub trait Tool: Send + Sync {
    /// A Rust type (its schema is read off it) or [`ValidArguments`] (a schema declared at run time). Sealed: those are the two.
    type Arguments: ToolArguments;
    /// What the model reads back. A refusal the model should read ("no room today") is a variant of this, never an `Err`: an `Err` is OUR side breaking.
    type Output: Serialize + Send;

    /// Read once, when the tool is added. A run-time name cannot be a const, so the name, the words for the model and the schema are one method.
    fn definition(&self) -> ToolDefinition<Self::Arguments>;

    /// `call_number` counts every tool call in the chat's history from 0 and is fixed once the call is stored: key anything the tool must do once by it (and by
    /// the agent and turn: it restarts in every history). After a crash `execute` can run again with the same number and MUST return what it returned the first
    /// time, because the reply that holds the call is already stored and the model will read this result next.
    fn execute(&self, arguments: Self::Arguments, call_number: usize) -> impl Future<Output = Result<Self::Output, ToolFailed>> + Send;
}

/// OUR side broke while a tool ran (a database down), or its answer was over the limit its definition set: the chat ends `ChatReason::ToolFailed`, and the model
/// is told nothing, because a model told "the tool failed" tries again and each try pays. The cause rides out as `source()`, so it cannot be dropped on the way.
#[derive(Debug)]
pub struct ToolFailed(Box<dyn Error + Send + Sync>);

impl ToolFailed {
    pub fn from_cause(cause: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        ToolFailed(cause.into())
    }

    /// Whose trouble this is, read off the cause's type. Only this crate can make an `OverOutputLimit`, so a caller's cause is `OurSetup` whatever its words say.
    pub(crate) fn trouble(&self) -> Trouble {
        if self.0.is::<OverOutputLimit>() {
            Trouble::OurLimit
        } else {
            Trouble::OurSetup
        }
    }
}

/// A tool answered more than its definition allows. Its own type and not words, because this is a size against our limit (`Trouble::OurLimit`) and every other
/// `ToolFailed` is something that broke (`Trouble::OurSetup`), and the caller is owed that difference: asking again for the same size will not help.
#[derive(Debug)]
pub(crate) struct OverOutputLimit {
    pub(crate) tool: String,
    pub(crate) actual: usize,
    pub(crate) limit: usize,
}

impl fmt::Display for OverOutputLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` answered {} bytes, more than its limit of {}", self.tool, self.actual, self.limit)
    }
}

impl Error for OverOutputLimit {}

/// Fixed words: the cause can carry an address or a row, and is read through `source()` by the caller that owns it.
impl fmt::Display for ToolFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a tool broke on our side")
    }
}

impl Error for ToolFailed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// A schema ai-client cannot send or cannot check: not a schema, an object root missing, a `$ref` that leaves the document or refers back to itself, a name or
/// words the vendor would refuse. The validator's own words, for the person who wrote it. Nobody matches on why, so it has no arms. It is an `Error` so
/// `ToolDefinition::from_schema(..)?` converts; the reason `Unanswered` is not one (money must not become "failed" by a `?`) does not apply to a schema refused
/// before any hold.
#[derive(Debug, Clone)]
pub struct SchemaRefused(String);

impl SchemaRefused {
    pub(crate) fn new(words: impl Into<String>) -> SchemaRefused {
        SchemaRefused(words.into())
    }
}

impl fmt::Display for SchemaRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for SchemaRefused {}

/// JSON that already passed its schema, with the nulls a model wrote for omitted optional properties taken out. No public constructor: `execute` is only ever
/// handed one that was checked against the schema declared at run time.
#[derive(Debug)]
pub struct ValidArguments(Value);

impl ValidArguments {
    pub fn as_json(&self) -> &Value {
        &self.0
    }
}

/// What a tool's arguments can be: any `DeserializeOwned + JsonSchema + Send` type, or `ValidArguments`. Sealed, so the three steps (strip, check, decode) are the
/// same for both.
pub trait ToolArguments: seal::Arguments + Send + Sized {
    /// The last step: what was checked becomes the type `execute` takes. A Rust type goes through serde; `ValidArguments` keeps it as it is.
    #[doc(hidden)]
    fn decode(checked: Value) -> Result<Self, String>;
}

impl<T: DeserializeOwned + JsonSchema + Send> seal::Arguments for T {}

impl<T: DeserializeOwned + JsonSchema + Send> ToolArguments for T {
    fn decode(checked: Value) -> Result<Self, String> {
        serde_json::from_value(checked).map_err(|why| format!("The arguments do not fit the type: {why}"))
    }
}

impl seal::Arguments for ValidArguments {}

impl ToolArguments for ValidArguments {
    fn decode(checked: Value) -> Result<Self, String> {
        Ok(ValidArguments(checked))
    }
}

/// A schema, compiled once: the copy sent to the vendor, and what the model's arguments are checked against. They differ on purpose: the vendor's strict mode
/// forces every property required, refuses `oneOf` and wants references inlined, so it gets a rewritten copy, while the check keeps the schema as declared,
/// where `oneOf` still means exactly one and the length and range keywords on a Rust type are enforced here and not only sent (the vendor drops them).
pub(crate) struct ToolSchema {
    /// The declared schema with its local `$ref`s inlined: what the nulls are stripped against.
    inlined: Value,
    /// The vendor's copy.
    sent: Value,
    /// Built from the declared schema, with the draft named, so a `$schema` inside the document cannot switch it: formats are then annotations only and `pattern` is checked.
    validator: Validator,
}

impl ToolSchema {
    fn build(declared: Value) -> Result<ToolSchema, SchemaRefused> {
        // The validator is built with the draft named, but a `$schema` inside the document wins over that (measured, 2026-10-20: a draft-07 document asserted its
        // `format`s under a validator built for 2020-12), so a document that names another draft would be checked by rules its author did not write for. It is refused,
        // and one that names 2020-12 is accepted.
        if let Some(named) = declared.get("$schema") {
            let this_draft = named.as_str().is_some_and(|uri| uri.trim_end_matches('#') == "https://json-schema.org/draft/2020-12/schema"); // standard: JSON Schema 2020-12, Core section 8.1.1 (`$schema`) and its meta-schema's identifier
            if !this_draft {
                return Err(SchemaRefused::new("`$schema` names a draft this check does not run: only JSON Schema 2020-12 is checked, so leave `$schema` out or name that one"));
            }
        }
        let mut inlined = schema::inline_refs(&declared).map_err(|refused| SchemaRefused::new(refused.0))?;
        // Metadata the vendor has no use for, and has never been shown to accept in a strict tool schema.
        if let Value::Object(root) = &mut inlined {
            root.remove("$schema");
        }
        let sent = schema::sent_for_tool(&inlined).map_err(|refused| SchemaRefused::new(refused.0))?;
        let validator = jsonschema::options()
            .with_draft(Draft::Draft202012)
            .build(&declared)
            .map_err(|why| SchemaRefused::new(format!("not a schema the validator can use: {why}")))?;
        Ok(ToolSchema { inlined, sent, validator })
    }

    /// The model's arguments, as text: parsed, stripped of the nulls it wrote for omitted optionals, and checked against the declared schema. `Err` is words for
    /// the model about what it wrote (never the caller's input).
    fn check(&self, text: &str) -> Result<Value, String> {
        let text = text.trim();
        // A tool with no arguments is called with an empty string by some models.
        let text = if text.is_empty() { "{}" } else { text };
        let mut value: Value = serde_json::from_str(text).map_err(|why| format!("The arguments are not valid JSON: {why}"))?;
        schema::strip_omitted_optionals(&self.inlined, &mut value);
        let faults: Vec<String> = self.validator.iter_errors(&value).take(3).map(|fault| format!("{fault} (at `{}`)", fault.instance_path())).collect();
        if faults.is_empty() {
            Ok(value)
        } else {
            Err(faults.join("; "))
        }
    }
}

/// One tool: its name, the words the model reads, and its schema. One value whether Rust wrote the schema or a chat window sent it, and cheap to clone (the
/// compiled schema is shared), so a tool that holds its definition can hand it back from `definition()`.
pub struct ToolDefinition<A> {
    name: String,
    description: String,
    /// `Err` only for a Rust type whose schema cannot be sent (an argument that is not an object): the chat then ends `OnOurSide`, free, before any hold.
    /// `from_schema` returns that fault at once instead.
    schema: Result<Arc<ToolSchema>, SchemaRefused>,
    output_limit: Option<usize>,
    arguments: PhantomData<fn() -> A>,
}

/// By hand: `#[derive(Clone)]` would demand `A: Clone`, and `A` is only a marker (`ValidArguments` is not `Clone`).
impl<A> Clone for ToolDefinition<A> {
    fn clone(&self) -> Self {
        ToolDefinition { name: self.name.clone(), description: self.description.clone(), schema: self.schema.clone(), output_limit: self.output_limit, arguments: PhantomData }
    }
}

impl<A> ToolDefinition<A> {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The most bytes the model may read back from one call. They are counted on the final text, which only the chat engine can see, because its tag escaping grows an
    /// answer after the tool has returned it. An answer over the limit ends the chat `ChatReason::ToolFailed`, which is `Trouble::OurLimit`, with nothing of it stored, so
    /// it is never cut. A tool with no limit is held only by the size of the whole request.
    pub fn with_output_limit(mut self, bytes: usize) -> Self {
        self.output_limit = Some(bytes);
        self
    }
}

/// What a vendor accepts as a function name (OpenAI's rule, which the others are laxer than), and words it will not refuse: refused here, free, and not as a
/// bare 400 after a hold.
fn check_words(name: &str, description: &str) -> Result<(), SchemaRefused> {
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || name.len() > 64 || !name.chars().all(fits) {
        return Err(SchemaRefused::new("a tool's name is 1 to 64 letters, digits, `_` or `-`"));
    }
    if description.trim().is_empty() {
        return Err(SchemaRefused::new("a tool needs words for the model: an empty description tells it nothing about when to call"));
    }
    Ok(())
}

impl<A: DeserializeOwned + JsonSchema> ToolDefinition<A> {
    /// The schema is read off the Rust type `A`: what its `Deserialize` accepts is what the model is held to.
    pub fn new(name: &'static str, description: &'static str) -> Self {
        let schema = check_words(name, description).and_then(|()| ToolSchema::build(schema::declared_arguments::<A>()).map(Arc::new));
        ToolDefinition { name: name.to_owned(), description: description.to_owned(), schema, output_limit: None, arguments: PhantomData }
    }
}

impl ToolDefinition<ValidArguments> {
    /// A schema declared at run time (the chat window's catalog). Refused here, free and early, when it cannot be both sent and checked. It is early only
    /// for the faults ai-client knows: a vendor rule that is not yet in the copy shows up as a bare 400 on the first request.
    pub fn from_schema(name: impl Into<String>, description: impl Into<String>, schema: Value) -> Result<Self, SchemaRefused> {
        let (name, description) = (name.into(), description.into());
        check_words(&name, &description)?;
        let schema = Arc::new(ToolSchema::build(schema)?);
        Ok(ToolDefinition { name, description, schema: Ok(schema), output_limit: None, arguments: PhantomData })
    }
}

/// A tool as the engine holds it: its types erased, so one list holds Rust-typed tools and run-time ones.
pub(crate) trait ErasedTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// The compiled schema, or why it cannot be used. The engine asks once, before any request, and passes the `Ok` back to `run`: a tool whose schema was
    /// refused has no way to be run.
    fn schema(&self) -> Result<Arc<ToolSchema>, SchemaRefused>;
    fn output_limit(&self) -> Option<usize>;
    /// `started` is called once the arguments have passed every check and the tool is about to run, so the observer hears `ToolStarted` only for a tool that ran.
    fn run<'s>(&'s self, schema: &'s ToolSchema, arguments: &'s str, call_number: usize, started: &'s (dyn Fn() + Sync)) -> Boxed<'s, Ran>;
}

/// What running a tool came to.
pub(crate) enum Ran {
    Output(Value),
    /// The arguments the model wrote were refused (not JSON, not the schema, not the type): words for the model. `execute` never ran.
    Refused(String),
    /// OUR side broke while it ran.
    Failed(ToolFailed),
}

/// A tool and the definition read off it once.
pub(crate) struct Wrapped<T: Tool> {
    tool: T,
    definition: ToolDefinition<T::Arguments>,
}

impl<T: Tool> Wrapped<T> {
    pub(crate) fn new(tool: T) -> Self {
        let definition = tool.definition();
        Wrapped { tool, definition }
    }
}

impl<T: Tool> ErasedTool for Wrapped<T> {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self) -> &str {
        &self.definition.description
    }

    fn schema(&self) -> Result<Arc<ToolSchema>, SchemaRefused> {
        self.definition.schema.clone()
    }

    fn output_limit(&self) -> Option<usize> {
        self.definition.output_limit
    }

    fn run<'s>(&'s self, schema: &'s ToolSchema, arguments: &'s str, call_number: usize, started: &'s (dyn Fn() + Sync)) -> Boxed<'s, Ran> {
        Box::pin(async move {
            let checked = match schema.check(arguments) {
                Ok(value) => value,
                Err(words) => return Ran::Refused(words),
            };
            let decoded = match <T::Arguments as ToolArguments>::decode(checked) {
                Ok(arguments) => arguments,
                Err(words) => return Ran::Refused(words),
            };
            started();
            match self.tool.execute(decoded, call_number).await {
                Err(failed) => Ran::Failed(failed),
                Ok(output) => match serde_json::to_value(output) {
                    Ok(value) => Ran::Output(value),
                    Err(cause) => Ran::Failed(ToolFailed::from_cause(cause)),
                },
            }
        })
    }
}

impl ToolSchema {
    /// The function the vendor is offered for this tool.
    pub(crate) fn offered(&self, name: &str, description: &str) -> WireTool {
        WireTool { name: name.to_owned(), description: description.to_owned(), parameters: self.sent.clone() }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests assert by panicking")]
    use super::*;
    use serde_json::json;

    fn schema_of(declared: Value) -> ToolSchema {
        ToolSchema::build(declared).unwrap()
    }

    /// The design's unrun item (section 9), run: `with_draft(Draft202012)` does NOT stop a `$schema` in the document from choosing the draft (design.md:112 said it
    /// would). Under 2020-12 a `format` is an annotation and a `pattern` is checked; draft-07 asserts formats, so the draft-07 document asserted its `format` under
    /// the validator built for 2020-12. A document that names another draft is therefore refused, and one that names 2020-12 is checked as 2020-12, `$schema` left
    /// out of what is sent.
    #[test]
    fn a_dollar_schema_in_the_document_cannot_switch_the_draft_so_another_draft_is_refused() {
        let properties = json!({ "mail": { "type": "string", "format": "email" }, "code": { "type": "string", "pattern": "^[a-z]+$" } });
        let draft_07 = json!({ "$schema": "http://json-schema.org/draft-07/schema#", "type": "object", "properties": properties, "required": ["mail", "code"] });
        assert!(ToolSchema::build(draft_07).is_err());
        let this = json!({ "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": properties, "required": ["mail", "code"] });
        let schema = schema_of(this);
        assert!(schema.check(r#"{"mail":"not an email","code":"abc"}"#).is_ok(), "under 2020-12 a format is an annotation");
        assert!(schema.check(r#"{"mail":"a@b.c","code":"ABC"}"#).is_err(), "a pattern is checked");
        assert!(schema.sent.get("$schema").is_none(), "the vendor is not sent the document's `$schema`");
    }

    #[test]
    fn what_the_model_wrote_is_refused_in_words_and_never_decoded() {
        let schema = schema_of(json!({ "type": "object", "properties": { "n": { "type": "integer", "maximum": 3 } }, "required": ["n"] }));
        assert!(schema.check("not json").unwrap_err().contains("not valid JSON"));
        assert!(schema.check(r#"{"n": 9}"#).unwrap_err().contains("`/n`"), "the words name where it broke");
        assert!(!schema.check("").unwrap_err().is_empty(), "an empty string is read as `{{}}`, which is missing a required property");
        assert_eq!(schema.check(r#"{"n": 2}"#).unwrap(), json!({ "n": 2 }));
    }

    #[test]
    fn a_tool_with_no_arguments_is_an_empty_object_and_a_name_the_vendor_would_refuse_is_refused_here() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Nothing {}
        let definition = ToolDefinition::<Nothing>::new("ping", "Ask whether it is up.");
        let schema = definition.schema.clone().unwrap();
        assert_eq!(schema.sent.pointer("/additionalProperties"), Some(&json!(false)));
        assert!(schema.check("").is_ok());
        assert!(ToolDefinition::from_schema("has space", "words", json!({ "type": "object" })).is_err());
        assert!(ToolDefinition::from_schema("ok", "  ", json!({ "type": "object" })).is_err());
        assert!(ToolDefinition::from_schema("ok", "words", json!({ "type": "array" })).is_err(), "strict mode needs an object at the root");
        assert!(ToolDefinition::from_schema("ok", "words", json!({ "type": "object", "properties": { "x": { "$ref": "https://example.com/x" } } })).is_err());
    }
}
