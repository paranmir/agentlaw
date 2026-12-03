//! Validator for the exact JSON Schema keywords used by the bundled input contract.
use crate::{DomainError, Result, INPUT_SCHEMA};
use serde::{
    de::{MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};
use std::fmt;

const ENTITY_ID_PATTERN: &str =
    "^(?:[0-9A-Fa-f]{8,32}|[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})$";

pub fn is_identity_prefix(value: &str) -> bool {
    (8..=32).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn is_entity_identity(value: &str) -> bool {
    is_identity_prefix(value)
        || (value.len() == 36
            && value.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                14 => byte == b'4',
                19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
                _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
            }))
}

pub fn identity_input_error(code: &str, path: &str, provided: &Value) -> DomainError {
    identity_error(code).with_details(serde_json::json!([{"path":path,"provided_value":provided}]))
}

pub fn identity_error(code: &str) -> DomainError {
    let (message, action) = match code {
        "not_found" => (
            "The requested identity was not found.",
            "Look up an existing ID of the requested kind and submit it.",
        ),
        "ambiguous" => (
            "The identity prefix matches multiple identities.",
            "Submit a longer prefix or the full canonical UUID.",
        ),
        _ => (
            "The identity input is invalid or duplicates an earlier identity.",
            "Use a canonical lowercase UUIDv4 or an 8–32 digit hex prefix. Supply each identity only once in a unique list.",
        ),
    };
    DomainError::new(code, message).with_next_action(action)
}

struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Unique, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| Unique(Value::Number(n)))
                    .ok_or_else(|| E::custom("invalid number"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_string<E: serde::de::Error>(
                self,
                v: String,
            ) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut v = Vec::new();
                while let Some(x) = a.next_element::<Unique>()? {
                    v.push(x.0)
                }
                Ok(Unique(Value::Array(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut m = Map::new();
                while let Some((k, v)) = a.next_entry::<String, Unique>()? {
                    if m.insert(k, v.0).is_some() {
                        return Err(serde::de::Error::custom("duplicate object key"));
                    }
                }
                Ok(Unique(Value::Object(m)))
            }
        }
        d.deserialize_any(V)
    }
}
pub fn decode_unique(json: &str) -> Result<Value> {
    serde_json::from_str::<Unique>(json)
        .map(|x| x.0)
        .map_err(|_| {
            DomainError::new(
                "invalid_input",
                "Invalid JSON, duplicate object key, or invalid Unicode.",
            )
        })
}
pub fn validate_input(value: &Value) -> Result<()> {
    let schema: Value = serde_json::from_str(INPUT_SCHEMA).expect("bundled schema");
    ensure_supported(&schema)?;
    if accepts(&schema, value, &schema) {
        Ok(())
    } else {
        Err(input_field_error(value, &schema).unwrap_or_else(|| DomainError::new(
            "invalid_input",
            "Input does not match an Agentlaw action schema. Check required, forbidden, and dependent fields.",
        )))
    }
}

pub(crate) fn public_input_field_error(value: &Value) -> Option<DomainError> {
    let schema = serde_json::from_str(INPUT_SCHEMA).expect("bundled schema");
    input_field_error(value, &schema)
}

fn input_field_error(value: &Value, schema: &Value) -> Option<DomainError> {
    fn visit(schema: &Value, value: &Value, root: &Value, path: &str) -> Option<DomainError> {
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            return visit(
                root.pointer(reference.strip_prefix('#')?)?,
                value,
                root,
                path,
            );
        }
        if let Some(action) = schema.pointer("/properties/action/const") {
            if value.get("action") != Some(action) {
                return None;
            }
        }
        if schema.get("pattern").and_then(Value::as_str) == Some(ENTITY_ID_PATTERN)
            && !value.as_str().is_some_and(is_entity_identity)
        {
            return Some(identity_input_error("invalid_input", path, value));
        }
        if let Some(fields) = schema.get("properties").and_then(Value::as_object) {
            for (name, field) in fields {
                let child_path = format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"));
                if let Some(child) = value.get(name) {
                    if let Some(error) = visit(field, child, root, &child_path) {
                        return Some(error);
                    }
                } else if name == "evidence"
                    && schema["required"]
                        .as_array()
                        .is_some_and(|required| required.iter().any(|field| field == "evidence"))
                {
                    return Some(
                        DomainError::new("invalid_input", "Evidence is required.")
                            .with_next_action(
                                "Provide evidence in the required field and resubmit.",
                            )
                            .with_details(
                                serde_json::json!([{"path":child_path,"constraint":"required"}]),
                            ),
                    );
                }
            }
        }
        if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
            for (index, item) in values.iter().enumerate() {
                if let Some(error) = visit(items, item, root, &format!("{path}/{index}")) {
                    return Some(error);
                }
                if schema["uniqueItems"] == true
                    && items["$ref"] == "#/$defs/entityIdentityInput"
                    && values[..index].contains(item)
                {
                    return Some(identity_input_error(
                        "invalid_input",
                        &format!("{path}/{index}"),
                        item,
                    ));
                }
            }
        }
        schema["oneOf"]
            .as_array()?
            .iter()
            .find_map(|branch| visit(branch, value, root, path))
    }
    visit(schema, value, schema, "")
}
fn pattern_matches(pattern: &str, text: &str) -> Option<bool> {
    if pattern == ENTITY_ID_PATTERN {
        return Some(is_entity_identity(text));
    }
    let class = pattern.strip_prefix('[')?.strip_suffix(']')?;
    let negated = class.starts_with('^');
    let mut chars = class.strip_prefix('^').unwrap_or(class).chars().peekable();
    let mut ranges = Vec::new();
    fn character(chars: &mut impl Iterator<Item = char>) -> Option<char> {
        match chars.next()? {
            '\\' => match chars.next()? {
                'r' => Some('\r'),
                'n' => Some('\n'),
                'u' => {
                    let mut code = 0;
                    for _ in 0..4 {
                        code = code * 16 + chars.next()?.to_digit(16)?;
                    }
                    char::from_u32(code)
                }
                _ => None,
            },
            ch if !matches!(ch, '[' | ']' | '-') => Some(ch),
            _ => None,
        }
    }
    while chars.peek().is_some() {
        let start = character(&mut chars)?;
        let end = if chars.next_if_eq(&'-').is_some() {
            character(&mut chars)?
        } else {
            start
        };
        if end < start {
            return None;
        }
        ranges.push(start..=end);
    }
    Some(
        text.chars()
            .any(|ch| ranges.iter().any(|r| r.contains(&ch)) != negated),
    )
}

fn ensure_supported(s: &Value) -> Result<()> {
    let supported = [
        "$schema",
        "title",
        "description",
        "$comment",
        "type",
        "oneOf",
        "$defs",
        "$ref",
        "properties",
        "required",
        "additionalProperties",
        "allOf",
        "if",
        "then",
        "else",
        "not",
        "anyOf",
        "const",
        "enum",
        "minLength",
        "items",
        "minItems",
        "uniqueItems",
        "dependentRequired",
        "minimum",
        "minProperties",
        "pattern",
    ];
    let obj = s
        .as_object()
        .ok_or_else(|| DomainError::new("schema_unsupported", "Expected object schema."))?;
    for (k, v) in obj {
        if !supported.contains(&k.as_str()) {
            return Err(DomainError::new(
                "schema_unsupported",
                format!("Unsupported schema keyword: {k}"),
            ));
        }
        match k.as_str() {
            "pattern" if v.as_str().and_then(|p| pattern_matches(p, "")).is_none() => {
                return Err(DomainError::new(
                    "schema_unsupported",
                    "Unsupported string pattern in input schema.",
                ));
            }
            "$defs" | "properties" => {
                for child in v
                    .as_object()
                    .ok_or_else(|| DomainError::new("schema_unsupported", "Invalid schema map."))?
                    .values()
                {
                    ensure_supported(child)?
                }
            }
            "oneOf" | "allOf" | "anyOf" => {
                for child in v.as_array().ok_or_else(|| {
                    DomainError::new("schema_unsupported", "Invalid schema alternatives.")
                })? {
                    ensure_supported(child)?
                }
            }
            "if" | "then" | "else" | "not" | "items" => ensure_supported(v)?,
            _ => {}
        }
    }
    Ok(())
}
fn accepts(s: &Value, v: &Value, root: &Value) -> bool {
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        return root
            .pointer(r.trim_start_matches('#'))
            .is_some_and(|s| accepts(s, v, root));
    }
    if let Some(t) = s.get("type").and_then(Value::as_str) {
        if !match t {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "boolean" => v.is_boolean(),
            "integer" => v.as_i64().is_some() || v.as_u64().is_some(),
            _ => false,
        } {
            return false;
        }
    }
    if s.get("const").is_some_and(|x| x != v) {
        return false;
    }
    if s.get("enum")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.contains(v))
    {
        return false;
    }
    if let Some(a) = s.get("allOf").and_then(Value::as_array) {
        if !a.iter().all(|x| accepts(x, v, root)) {
            return false;
        }
    }
    if let Some(a) = s.get("anyOf").and_then(Value::as_array) {
        if !a.iter().any(|x| accepts(x, v, root)) {
            return false;
        }
    }
    if let Some(a) = s.get("oneOf").and_then(Value::as_array) {
        if a.iter().filter(|x| accepts(x, v, root)).count() != 1 {
            return false;
        }
    }
    if s.get("not").is_some_and(|x| accepts(x, v, root)) {
        return false;
    }
    if let Some(i) = s.get("if") {
        let branch = if accepts(i, v, root) {
            s.get("then")
        } else {
            s.get("else")
        };
        if branch.is_some_and(|x| !accepts(x, v, root)) {
            return false;
        }
    }
    if let Some(o) = v.as_object() {
        if s.get("minProperties")
            .and_then(Value::as_u64)
            .is_some_and(|n| (o.len() as u64) < n)
        {
            return false;
        }
        if let Some(a) = s.get("required").and_then(Value::as_array) {
            if a.iter().any(|k| !o.contains_key(k.as_str().unwrap())) {
                return false;
            }
        }
        let p = s.get("properties").and_then(Value::as_object);
        for (k, x) in o {
            if let Some(schema) = p.and_then(|p| p.get(k)) {
                if !accepts(schema, x, root) {
                    return false;
                }
            } else if s.get("additionalProperties") == Some(&Value::Bool(false)) {
                return false;
            }
        }
        if let Some(deps) = s.get("dependentRequired").and_then(Value::as_object) {
            for (k, required) in deps {
                if o.contains_key(k)
                    && required
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| !o.contains_key(r.as_str().unwrap()))
                {
                    return false;
                }
            }
        }
    }
    if let Some(a) = v.as_array() {
        if s.get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|n| (a.len() as u64) < n)
        {
            return false;
        }
        if s.get("uniqueItems") == Some(&Value::Bool(true))
            && (0..a.len()).any(|i| a[i + 1..].contains(&a[i]))
        {
            return false;
        }
        if let Some(item) = s.get("items") {
            if !a.iter().all(|x| accepts(item, x, root)) {
                return false;
            }
        }
    }
    if let Some(t) = v.as_str() {
        if s.get("pattern")
            .and_then(Value::as_str)
            .is_some_and(|p| pattern_matches(p, t) != Some(true))
        {
            return false;
        }
        if s.get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|n| (t.chars().count() as u64) < n)
        {
            return false;
        }
    }
    if let Some(n) = s.get("minimum").and_then(Value::as_f64) {
        if v.as_f64().is_some_and(|x| x < n) {
            return false;
        }
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_design_examples() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../docs/design/contracts/agentlaw-input.examples.json"
        ))
        .unwrap();
        for e in fixtures["examples"].as_array().unwrap() {
            assert_eq!(
                validate_input(&e["input"]).is_ok(),
                e["valid"].as_bool().unwrap(),
                "{}",
                e["id"]
            );
        }
    }
    #[test]
    fn tool_schema_is_explicit_and_runtime_still_enforces_action_rules() {
        let public = crate::tool_input_schema();
        fn check_shape(schema: &Value) {
            for key in schema.as_object().unwrap().keys() {
                assert!(
                    [
                        "type",
                        "properties",
                        "items",
                        "enum",
                        "required",
                        "minimum",
                        "additionalProperties",
                        "description",
                        "title"
                    ]
                    .contains(&key.as_str()),
                    "not a public tool keyword: {key}"
                );
            }
            assert!(
                schema["type"].is_string(),
                "every field needs an explicit type"
            );
            if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
                for child in properties.values() {
                    check_shape(child);
                }
            }
            if let Some(items) = schema.get("items") {
                check_shape(items);
            }
        }
        check_shape(&public);
        let internal: Value = serde_json::from_str(INPUT_SCHEMA).unwrap();
        // Every action field remains callable through the public descriptor.
        for variant in internal["oneOf"].as_array().unwrap() {
            let branch = internal
                .pointer(variant["$ref"].as_str().unwrap().trim_start_matches('#'))
                .unwrap();
            for name in branch["properties"].as_object().unwrap().keys() {
                if name == "action" {
                    continue;
                }
                let action = branch["properties"]["action"]["const"].as_str().unwrap();
                assert!(
                    public["properties"][action]["properties"]
                        .get(name)
                        .is_some(),
                    "missing field: {name}"
                );
            }
        }
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../docs/design/contracts/agentlaw-input.examples.json"
        ))
        .unwrap();
        for example in fixtures["examples"].as_array().unwrap() {
            let action = example["input"]["action"].as_str().unwrap();
            let mut fields = example["input"].as_object().unwrap().clone();
            fields.remove("action");
            let grouped = serde_json::json!({"action":action, action:fields});
            assert_eq!(
                crate::parse_request(&grouped.to_string()).is_ok(),
                example["valid"] == true,
                "{}",
                example["id"]
            );
            if example["valid"] == true {
                assert!(accepts(&public, &grouped, &public), "{}", example["id"]);
                assert!(crate::parse_request(&grouped.to_string()).is_ok());
            }
        }
        for id in ["recall-project-follow-up", "recall-full-task-before-evolve"] {
            let example = fixtures["examples"]
                .as_array()
                .unwrap()
                .iter()
                .find(|example| example["id"] == id)
                .unwrap();
            assert_eq!(example["valid"], true, "FR-10.4: {id}");
        }
        for (id, expected) in [
            ("rule-metadata-only", true),
            ("missing-create-body", false),
            ("missing-consolidate-body", false),
            ("null-evolve-body", false),
            ("empty-evolve-body", false),
        ] {
            let example = fixtures["examples"]
                .as_array()
                .unwrap()
                .iter()
                .find(|example| example["id"] == id)
                .unwrap();
            assert_eq!(example["valid"], expected, "FR-08.6: {id}");
        }
        // Public shape is descriptive, not a replacement for cross-field validation.
        let invalid = serde_json::json!({"action":"connect_project_memory",
            "connect_project_memory":{"project_path":"C:/work/project","intent":"connect"}});
        assert!(accepts(&public, &invalid, &public));
        assert!(crate::parse_request(&invalid.to_string()).is_err());
        let wrong_type = serde_json::json!({"action":"recall","recall":{"recall_for":42}});
        assert!(!accepts(&public, &wrong_type, &public));
        assert!(crate::parse_request(&wrong_type.to_string()).is_err());
        assert_eq!(public["properties"]["action"]["type"], "string");
        assert_eq!(
            public["properties"]["recall"]["properties"]["recall_for"]["type"],
            "string"
        );
        assert!(
            public["properties"]["remember_this"]["properties"]["memories"]["items"]["properties"]
                ["what_to_remember"]["description"]
                .is_string()
        );
    }
    #[test]
    fn duplicate_keys_rejected() {
        assert!(
            crate::parse_request(r#"{"action":"recall","recall_for":"a","recall_for":"b"}"#)
                .is_err()
        );
    }
    #[test]
    fn fractional_integer_rejected() {
        assert!(crate::parse_request(
            r#"{"action":"history","memory_id":"x","context_layers":1.0}"#
        )
        .is_err());
    }
}
