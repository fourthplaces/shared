//! The schemas ai-client sends and hashes. A caller's `JsonSchema` types are turned into the strict dialect the
//! vendors accept, and every schema sent to a writing model is wrapped answer-or-declined (design 2.2 item 11).

use schemars::generate::SchemaSettings;
use schemars::JsonSchema;
use serde_json::{json, Map, Value};

fn generate<T: JsonSchema>(deserializing: bool) -> Value {
    let settings = SchemaSettings::draft2020_12().with(|s| {
        // Input identities and declared tool arguments retain their established shape. Output schemas
        // use shared definitions in `sent`, where expansion made nested choices too large to compile.
        s.inline_subschemas = true;
        s.meta_schema = None;
    });
    let settings = if deserializing { settings.for_deserialize() } else { settings.for_serialize() };
    settings.into_generator().into_root_schema_for::<T>().to_value()
}

/// What a type looks like as the caller writes it: the input of a prompt or a check. Hashed, never sent.
pub(crate) fn of_input<T: JsonSchema>() -> Value {
    generate::<T>(false)
}

/// The schema a writing model is held to: `O` in the strict dialect, inside the answer-or-declined wrapper.
/// A model that cannot or will not answer says so in the `declined` arm, because P3 saw a refusal come back
/// INSIDE a strict answer field with the vendor's own `refusal` field empty.
///
/// Strict mode refuses `oneOf` anywhere, and ALSO a root that is not `type: object` (so a root `anyOf` of the two arms
/// is a 400 too, measured on Luna 2026-10-07). The root is therefore one object holding both arms, each nullable, and
/// `anyOf` appears only below it. `anyOf` cannot say "exactly one arm", so the exclusivity is enforced by our decode
/// (`read_wrapper` in json.rs), not by the schema.
pub(crate) fn sent<O: JsonSchema>() -> Value {
    // Generate O as a child, so recursive references point to its definition rather than to our wrapper.
    // Shared definitions prevent repeated nested choices from multiplying the vendor grammar.
    let mut generator = SchemaSettings::draft2020_12().for_deserialize().into_generator();
    let answer = generator.subschema_for::<O>();
    let definitions = generator.take_definitions(true);
    let mut wrapped = json!({
        "$defs": definitions,
        "type": "object",
        "properties": {
            "answer": { "anyOf": [answer, { "type": "null" }] },
            "declined": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": { "reason": { "type": "string" } },
                        "required": ["reason"],
                        "additionalProperties": false
                    },
                    { "type": "null" }
                ]
            }
        },
        "required": ["answer", "declined"],
        "additionalProperties": false
    });
    strictify(&mut wrapped);
    wrapped
}

/// Keywords whose value is one subschema.
const SUBSCHEMA: [&str; 7] = ["items", "additionalProperties", "not", "if", "then", "else", "contains"]; // standard: JSON Schema 2020-12, Core section 10 (applicator vocabulary)
/// Keywords whose value is a list of subschemas.
const SUBSCHEMA_LIST: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"]; // standard: JSON Schema 2020-12, Core section 10 (applicator vocabulary)
/// Keywords whose value maps names to subschemas. Draft 2020-12 spells it `$defs`; schemars is asked for that draft.
const SUBSCHEMA_MAP: [&str; 1] = ["$defs"]; // standard: JSON Schema 2020-12, Core section 8.2.4 ($defs)

/// Every field required, no extra fields, an optional enum as `anyOf`, and every `oneOf` as `anyOf`. Walks only the
/// places a subschema can sit, so a field that happens to be called `properties` or `type` is not mistaken for a keyword.
fn strictify(schema: &mut Value) {
    let Value::Object(map) = schema else { return };
    nullable_enum_as_any_of(map);
    one_of_as_any_of(map);

    let names: Option<Vec<Value>> = match map.get_mut("properties") {
        Some(Value::Object(props)) => {
            for sub in props.values_mut() {
                strictify(sub);
            }
            Some(props.keys().map(|k| Value::String(k.clone())).collect())
        }
        _ => None,
    };
    if let Some(names) = names {
        map.insert("required".to_owned(), Value::Array(names));
        map.insert("additionalProperties".to_owned(), Value::Bool(false));
    }

    for key in SUBSCHEMA {
        if let Some(sub) = map.get_mut(key) {
            strictify(sub);
        }
    }
    for key in SUBSCHEMA_LIST {
        if let Some(Value::Array(subs)) = map.get_mut(key) {
            for sub in subs {
                strictify(sub);
            }
        }
    }
    for key in SUBSCHEMA_MAP {
        if let Some(Value::Object(subs)) = map.get_mut(key) {
            for sub in subs.values_mut() {
                strictify(sub);
            }
        }
    }
}

/// `Option<Enum>` is `{"anyOf":[{"enum":[..]},{"type":"null"}]}`, NEVER `{"type":["string","null"],"enum":[..]}`:
/// Anthropic's strict dialect rejects the second with an opaque 400, and that one mistake sent all 41 judge calls
/// of a speed-branch round to the fallback.
fn nullable_enum_as_any_of(map: &mut Map<String, Value>) {
    let Some(Value::Array(types)) = map.get("type") else { return };
    let Some(Value::Array(values)) = map.get("enum") else { return };
    let null = Value::String("null".to_owned());
    if !types.contains(&null) {
        return;
    }
    let types: Vec<Value> = types.iter().filter(|t| **t != null).cloned().collect();
    let values: Vec<Value> = values.iter().filter(|v| !v.is_null()).cloned().collect();

    let mut base = Map::new();
    match <[Value; 1]>::try_from(types) {
        Ok([only]) => {
            base.insert("type".to_owned(), only);
        }
        Err(many) => {
            base.insert("type".to_owned(), Value::Array(many));
        }
    }
    base.insert("enum".to_owned(), Value::Array(values));

    // Words about the field stay on the outside, where they describe the whole optional value.
    let mut outer = Map::new();
    for key in ["title", "description"] {
        if let Some(v) = map.remove(key) {
            outer.insert(key.to_owned(), v);
        }
    }
    outer.insert("anyOf".to_owned(), json!([Value::Object(base), { "type": "null" }]));
    *map = outer;
}

/// Strict mode refuses `oneOf` anywhere in the schema, and serde's adjacently-tagged enums come out of schemars as
/// `oneOf`. Their arms are already told apart by the tag, and the decode into the caller's type enforces the choice,
/// so the looser `anyOf` loses nothing a caller can observe.
fn one_of_as_any_of(map: &mut Map<String, Value>) {
    if map.contains_key("anyOf") {
        // Renaming would overwrite the existing arm list. Left as is, the vendor's 400 names it loudly.
        return;
    }
    if let Some(arms) = map.remove("oneOf") {
        map.insert("anyOf".to_owned(), arms);
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Tool arguments: a schema declared by a Rust type or written at run time. The vendor is sent a COPY in its dialect; what the model wrote is
// checked against what was DECLARED. The two walkers below are inverses: `sent_for_tool` makes every optional property nullable (strict mode forces
// every property required, so the model writes `null` for one it omits), and `strip_omitted_optionals` takes those nulls back out before the
// declared schema is asked, so the thing acted on is the thing validated.
// ---------------------------------------------------------------------------------------------------------------------------------

/// Words for the person who wrote a schema, saying what ai-client cannot send or cannot check. Never the model's, never a vendor's.
#[derive(Debug)]
pub(crate) struct Refused(pub(crate) String);

/// The places a subschema can sit in `map`, as mutable references. Only these are walked, so a property that happens to be called `type` or `const`, or
/// a `default` value that looks like a schema, is not mistaken for one.
fn children(map: &mut Map<String, Value>) -> Vec<&mut Value> {
    let mut out = Vec::new();
    for (key, value) in map.iter_mut() {
        let key = key.as_str();
        if key == "properties" || SUBSCHEMA_MAP.contains(&key) || key == "definitions" { // standard: JSON Schema 2020-12, Core section 10.3.2.1 (`properties`) and 8.2.4 (`$defs`); draft-07 spells the second `definitions`
            if let Value::Object(subs) = value {
                out.extend(subs.values_mut());
            }
        } else if SUBSCHEMA.contains(&key) {
            out.push(value);
        } else if SUBSCHEMA_LIST.contains(&key) {
            if let Value::Array(subs) = value {
                out.extend(subs.iter_mut());
            }
        }
    }
    out
}

/// Every local `$ref` replaced by what it points at, and the definitions it pointed into dropped. Tool argument validation and optional-null
/// normalization share this finite, expanded form; output generation has no such normalization and keeps references in `sent`.
/// A reference that leaves the document or refers back to itself cannot be expanded to this form and is refused.
pub(crate) fn inline_refs(root: &Value) -> Result<Value, Refused> {
    let mut copy = root.clone();
    inline(root, &mut copy, &mut Vec::new())?;
    if let Value::Object(map) = &mut copy {
        map.remove("$defs");
        map.remove("definitions");
    }
    Ok(copy)
}

fn inline(root: &Value, node: &mut Value, stack: &mut Vec<String>) -> Result<(), Refused> {
    let Value::Object(map) = node else { return Ok(()) };
    for child in children(map) {
        inline(root, child, stack)?;
    }
    let Some(reference) = map.get("$ref").and_then(Value::as_str).map(str::to_owned) else { return Ok(()) };
    let Some(pointer) = reference.strip_prefix('#') else {
        return Err(Refused(format!("`$ref` {reference:?} leaves the document; only references into the same schema (`#/..`) can be followed")));
    };
    if stack.contains(&reference) {
        return Err(Refused(format!("`$ref` {reference:?} refers back to itself")));
    }
    let Some(target) = root.pointer(pointer) else {
        return Err(Refused(format!("`$ref` {reference:?} points at nothing in the schema")));
    };
    let mut resolved = target.clone();
    stack.push(reference);
    inline(root, &mut resolved, stack)?;
    stack.pop();
    // Keywords written beside `$ref` (a description, 2020-12 allows them) win over the target's.
    map.remove("$ref");
    match resolved {
        Value::Object(mut merged) => {
            merged.extend(std::mem::take(map));
            *node = Value::Object(merged);
        }
        other => *node = other,
    }
    Ok(())
}

/// The copy of a tool's arguments schema that is sent to the vendor. `inlined` is the declared schema with its local `$ref`s inlined. Rules, each one a
/// measured refusal or a rule of the strict dialect (`strictify`):
/// - every optional property becomes `anyOf [it, null]`, because strict mode makes the model write every property;
/// - a `const` or `enum` with no `type` is sent with the `type` its values have. Luna refused genui's `render` with HTTP 400 "schema must have a 'type' key"
///   at `{ "component": { "const": "Disclosure" } }` and accepted it with `"type": "string"` beside every `const` and `enum` (probe 2, 2026-10-20, one draw).
///   A Rust type never needs this (schemars writes the `type`), so only a schema written at run time can;
/// - the root is one object: strict mode refuses any other root, and a tool with no arguments is an empty object, not a missing one.
pub(crate) fn sent_for_tool(inlined: &Value) -> Result<Value, Refused> {
    let mut copy = inlined.clone();
    let is_object = copy.get("type").and_then(Value::as_str) == Some("object");
    let Value::Object(root) = &mut copy else {
        return Err(Refused("the arguments schema must be a JSON object".to_owned()));
    };
    if !is_object {
        return Err(Refused("the arguments must be one JSON object: the vendor's strict mode refuses any other root".to_owned()));
    }
    // A tool with no arguments is `{"type":"object"}`; strict mode wants its properties and `additionalProperties: false` written out.
    if !root.contains_key("properties") {
        root.insert("properties".to_owned(), json!({}));
    }
    wrap_optionals(&mut copy);
    type_bare_values(&mut copy);
    strictify(&mut copy);
    Ok(copy)
}

fn wrap_optionals(node: &mut Value) {
    let Value::Object(map) = node else { return };
    let required: Vec<String> = map.get("required").and_then(Value::as_array).map_or_else(Vec::new, |names| names.iter().filter_map(Value::as_str).map(str::to_owned).collect());
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for (name, sub) in props.iter_mut() {
            if !required.contains(name) && !admits_null(sub) {
                let inner = std::mem::take(sub);
                *sub = json!({ "anyOf": [inner, { "type": "null" }] });
            }
        }
    }
    for child in children(map) {
        wrap_optionals(child);
    }
}

/// Does `null` fit this schema? Read as JSON Schema reads it: a schema that says nothing about type accepts every value, `null` included.
fn admits_null(node: &Value) -> bool {
    match node {
        Value::Bool(allowed) => *allowed,
        Value::Object(map) => {
            if let Some(kind) = map.get("type") {
                let names_null = match kind {
                    Value::String(name) => name == "null", // standard: JSON Schema 2020-12, Validation section 6.1.1 (`type`)
                    Value::Array(names) => names.iter().any(|name| name == "null"), // standard: JSON Schema 2020-12, Validation section 6.1.1 (`type`)
                    _ => false,
                };
                if !names_null {
                    return false;
                }
            }
            if map.get("const").is_some_and(|fixed| !fixed.is_null()) {
                return false;
            }
            if let Some(Value::Array(options)) = map.get("enum") {
                if !options.iter().any(Value::is_null) {
                    return false;
                }
            }
            for keyword in ["anyOf", "oneOf"] {
                if let Some(Value::Array(arms)) = map.get(keyword) {
                    if !arms.iter().any(admits_null) {
                        return false;
                    }
                }
            }
            if let Some(Value::Array(arms)) = map.get("allOf") {
                if !arms.iter().all(admits_null) {
                    return false;
                }
            }
            !map.get("not").is_some_and(admits_null)
        }
        _ => false,
    }
}

fn type_bare_values(node: &mut Value) {
    let Value::Object(map) = node else { return };
    if !map.contains_key("type") {
        let derived = match (map.get("const"), map.get("enum")) {
            (Some(fixed), _) => type_of(std::slice::from_ref(fixed)),
            (None, Some(Value::Array(options))) => type_of(options),
            _ => None,
        };
        if let Some(kind) = derived {
            map.insert("type".to_owned(), kind);
        }
    }
    for child in children(map) {
        type_bare_values(child);
    }
}

/// The JSON Schema `type` for a list of values: one name when they agree, a list of names when they do not. An integer is `integer` and any other number
/// is `number`. Only the string case has been measured at a vendor; the rest is JSON Schema's own reading.
fn type_of(values: &[Value]) -> Option<Value> {
    let mut names: Vec<&'static str> = Vec::new();
    for value in values {
        let name = match value {
            Value::String(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Null => "null",
            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            Value::Number(_) => "number",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    match names.as_slice() {
        [] => None,
        [only] => Some(json!(only)),
        many => Some(json!(many)),
    }
}

/// The schemas a node stands for beside itself: each arm of `allOf`, `anyOf` and `oneOf`, to any depth. A value can match any one of them, so a walk
/// that follows a value through a schema follows all of them.
fn alternatives<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(node);
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(arms) = node.get(keyword).and_then(Value::as_array) {
            for arm in arms {
                alternatives(arm, out);
            }
        }
    }
}

/// Takes out the `null`s a model wrote for properties it meant to omit, walking the schema as declared (`inlined`: no `$ref` left). A `null` stays where the
/// declared schema itself admits one, or where the property is required: stripping those would change what the model said. Where several arms of an
/// `anyOf` declare the same name, the null is stripped only if EVERY arm that declares it makes it omittable, so an ambiguous one is left for the
/// check to judge. Without this, a strict-mode reply for a schema with an optional string reaches `execute` as `null` where the schema says string.
pub(crate) fn strip_omitted_optionals(inlined: &Value, value: &mut Value) {
    let mut nodes = Vec::new();
    alternatives(inlined, &mut nodes);
    strip(&nodes, value);
}

fn strip(nodes: &[&Value], value: &mut Value) {
    match value {
        Value::Object(fields) => {
            let keys: Vec<String> = fields.keys().cloned().collect();
            for key in keys {
                let declared: Vec<(&Value, &Value)> = nodes.iter().filter_map(|node| node.get("properties").and_then(|props| props.get(&key)).map(|child| (*node, child))).collect();
                if declared.is_empty() {
                    // A name no arm declares: `additionalProperties`, when it is a schema, describes it.
                    let mut extra = Vec::new();
                    for node in nodes {
                        if let Some(schema) = node.get("additionalProperties").filter(|schema| schema.is_object()) {
                            alternatives(schema, &mut extra);
                        }
                    }
                    if let Some(field) = fields.get_mut(&key) {
                        if !extra.is_empty() {
                            strip(&extra, field);
                        }
                    }
                    continue;
                }
                let omitted = fields.get(&key).is_some_and(Value::is_null)
                    && declared.iter().all(|(node, child)| !is_required(node, &key) && !admits_null(child));
                if omitted {
                    fields.remove(&key);
                    continue;
                }
                let mut below = Vec::new();
                for (_, child) in &declared {
                    alternatives(child, &mut below);
                }
                if let Some(field) = fields.get_mut(&key) {
                    strip(&below, field);
                }
            }
        }
        Value::Array(items) => {
            for (at, item) in items.iter_mut().enumerate() {
                let mut below = Vec::new();
                for node in nodes {
                    let prefixed = node.get("prefixItems").and_then(Value::as_array).and_then(|arms| arms.get(at));
                    if let Some(schema) = prefixed.or_else(|| node.get("items").filter(|schema| schema.is_object())) {
                        alternatives(schema, &mut below);
                    }
                }
                if !below.is_empty() {
                    strip(&below, item);
                }
            }
        }
        _ => {}
    }
}

fn is_required(node: &Value, name: &str) -> bool {
    node.get("required").and_then(Value::as_array).is_some_and(|names| names.iter().any(|candidate| candidate.as_str() == Some(name)))
}

/// The schema of a Rust type as a tool's arguments, in the shape the model is held to when it writes them: what a caller's `Deserialize` accepts.
pub(crate) fn declared_arguments<T: JsonSchema>() -> Value {
    generate::<T>(true)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;

    #[derive(serde::Deserialize, JsonSchema)]
    #[allow(dead_code, reason = "read through its schema only")]
    struct Listed {
        #[schemars(length(max = 2))]
        items: Vec<Word>,
    }

    #[derive(serde::Deserialize, JsonSchema)]
    #[allow(dead_code, reason = "read through its schema only")]
    struct Word {
        #[schemars(length(min = 1))]
        text: String,
    }

    /// A caller states a list's length and a string's minimum in its type so a constrained reply cannot break them; strictifying and
    /// wrapping must carry those keywords to the vendor unchanged.
    #[test]
    fn the_strict_wrapped_schema_keeps_length_keywords() {
        // Constraints belong to the referenced type now; their physical inline location is not the contract.
        let check = jsonschema::validator_for(&sent::<Listed>()).unwrap();
        assert!(check.is_valid(&json!({"answer":{"items":[{"text":"a"},{"text":"b"}]},"declined":null})));
        assert!(!check.is_valid(&json!({"answer":{"items":[{"text":"a"},{"text":"b"},{"text":"c"}]},"declined":null})));
        assert!(!check.is_valid(&json!({"answer":{"items":[{"text":""}]},"declined":null})));
    }

    #[test]
    fn repeated_output_types_share_one_definition() {
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "read through its schema only")]
        struct Pair { first: Word, second: Word }
        let schema = sent::<Pair>();
        let definitions = schema["$defs"].as_object().unwrap();
        let pair = definitions.values().find(|d| d["properties"].get("first").is_some()).unwrap();
        let first = pair["properties"]["first"]["$ref"].as_str().unwrap();
        assert_eq!(pair["properties"]["second"]["$ref"], first);
        assert_eq!(schema.pointer(first.strip_prefix('#').unwrap()).unwrap()["properties"]["text"]["minLength"], 1);
        assert!(jsonschema::validator_for(&schema).unwrap().is_valid(&json!({"answer":{"first":{"text":"a"},"second":{"text":"b"}},"declined":null})));
    }

    #[test]
    fn recursive_content_points_to_itself_and_not_the_answer_envelope() {
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "read through its schema only")]
        struct Answer { text: String, children: Vec<Answer> }
        let check = jsonschema::validator_for(&sent::<Answer>()).unwrap();
        assert!(check.is_valid(&json!({"answer":{"text":"parent","children":[{"text":"child","children":[]}]},"declined":null})));
        assert!(!check.is_valid(&json!({"answer":{"text":"parent","children":[{"answer":null,"declined":{"reason":"wrong root"}}]},"declined":null})));
        assert!(!check.is_valid(&json!({"answer":{"text":"parent","children":[{"children":[]}]},"declined":null})));
    }

    #[test]
    fn mutual_recursion_and_definition_names_do_not_collide_with_the_envelope() {
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "read through its schema only")]
        struct Wrapped { next: Vec<Answer> }
        #[derive(JsonSchema)]
        #[allow(dead_code, reason = "read through its schema only")]
        struct Answer { back: Vec<Wrapped> }
        let check = jsonschema::validator_for(&sent::<Wrapped>()).unwrap();
        assert!(check.is_valid(&json!({"answer":{"next":[{"back":[{"next":[]}]}]},"declined":null})));
        assert!(!check.is_valid(&json!({"answer":{"next":[{"next":[]}]},"declined":null})));
        assert!(check.is_valid(&json!({"answer":null,"declined":{"reason":"cannot answer"}})));
        assert!(!check.is_valid(&json!({"answer":null})));
    }

    /// The page's refuter F4 and the Luna rule, at the walker: probe 1's `render` had `const` and `enum` with no `type`.
    #[test]
    fn a_const_or_enum_with_no_type_is_sent_with_the_type_its_values_have() {
        let declared = json!({
            "type": "object",
            "properties": {
                "component": { "const": "Disclosure" },
                "level": { "enum": ["h1", "h2"] },
                "count": { "enum": [1, 2] },
                "mixed": { "enum": ["a", 1, null] },
                "typed": { "type": "string", "const": "x" },
            },
            "required": ["component", "level", "count", "mixed", "typed"],
        });
        let sent = sent_for_tool(&inline_refs(&declared).unwrap()).unwrap();
        let at = |name: &str| sent.pointer(&format!("/properties/{name}")).cloned().unwrap();
        assert_eq!(at("component"), json!({ "const": "Disclosure", "type": "string" }));
        assert_eq!(at("level")["type"], json!("string"));
        assert_eq!(at("count")["type"], json!("integer"));
        // A list that holds null gets the type of every value, and the existing optional-enum rule then moves the null into its own arm (Anthropic's dialect
        // refuses `type` with null beside an `enum`).
        assert_eq!(at("mixed"), json!({ "anyOf": [{ "type": ["string", "integer"], "enum": ["a", 1] }, { "type": "null" }] }));
        assert_eq!(at("typed"), json!({ "type": "string", "const": "x" }), "a type that is written is left alone");
    }

    #[test]
    fn an_optional_property_is_sent_nullable_and_a_required_one_is_not() {
        let declared = json!({ "type": "object", "properties": { "a": { "type": "string" }, "b": { "type": "string" }, "c": { "type": ["string", "null"] } }, "required": ["a"] });
        let sent = sent_for_tool(&inline_refs(&declared).unwrap()).unwrap();
        assert_eq!(sent.pointer("/properties/a").unwrap(), &json!({ "type": "string" }));
        assert_eq!(sent.pointer("/properties/b").unwrap(), &json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] }));
        assert_eq!(sent.pointer("/properties/c").unwrap(), &json!({ "type": ["string", "null"] }), "a property that admits null is not wrapped again");
        assert_eq!(sent.get("required"), Some(&json!(["a", "b", "c"])), "strict mode: every property required");
        assert_eq!(sent.get("additionalProperties"), Some(&json!(false)));
    }

    #[test]
    fn a_strict_reply_is_stripped_back_to_what_the_declared_schema_says_and_the_check_holds_after() {
        let declared = json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "note": { "type": ["string", "null"] },
                "parts": { "type": "array", "items": { "anyOf": [
                    { "type": "object", "properties": { "kind": { "const": "a" }, "label": { "type": "string" } }, "required": ["kind"] },
                    { "type": "object", "properties": { "kind": { "const": "b" } }, "required": ["kind"] },
                ] } },
            },
            "required": ["parts"],
        });
        let mut reply = json!({ "title": null, "note": null, "parts": [{ "kind": "a", "label": null }, { "kind": "b" }] });
        strip_omitted_optionals(&inline_refs(&declared).unwrap(), &mut reply);
        assert_eq!(reply, json!({ "note": null, "parts": [{ "kind": "a" }, { "kind": "b" }] }), "an omitted optional goes, a null the schema admits stays, at every depth");
        let mut required = json!({ "parts": null });
        strip_omitted_optionals(&inline_refs(&declared).unwrap(), &mut required);
        assert_eq!(required, json!({ "parts": null }), "a required property's null is the model's own word and is left for the check");
    }

    #[test]
    fn a_ref_is_inlined_and_one_that_leaves_the_document_or_loops_is_refused() {
        let declared = json!({ "type": "object", "properties": { "who": { "$ref": "#/$defs/Who" } }, "required": ["who"], "$defs": { "Who": { "type": "string", "minLength": 1 } } });
        let inlined = inline_refs(&declared).unwrap();
        assert_eq!(inlined.pointer("/properties/who").unwrap(), &json!({ "type": "string", "minLength": 1 }));
        assert!(inlined.get("$defs").is_none());
        assert!(inline_refs(&json!({ "properties": { "x": { "$ref": "https://example.com/s.json" } } })).is_err());
        assert!(inline_refs(&json!({ "properties": { "x": { "$ref": "#/$defs/A" } }, "$defs": { "A": { "properties": { "y": { "$ref": "#/$defs/A" } } } } })).is_err());
        assert!(inline_refs(&json!({ "properties": { "x": { "$ref": "#/$defs/Missing" } } })).is_err());
        assert!(sent_for_tool(&json!({ "type": "array" })).is_err(), "strict mode needs an object at the root");
    }
}
