//! Input validation with the zod semantics the Node server applied to each captured JSON Schema:
//! defaults fill missing keys, unknown keys are dropped unless the object is strict, and issues read like zod's.
use crate::js::{js_trim, utf16_len};
use fancy_regex::Regex;
use serde_json::{Map, Number, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const MAX_SAFE: f64 = 9007199254740991.0;

#[derive(Clone, Debug)]
enum Segment {
    Key(String),
    Index(usize),
}

struct Issues(Vec<(String, Vec<Segment>)>);

impl Issues {
    fn push(&mut self, path: &[Segment], message: String) {
        self.0.push((message, path.to_vec()));
    }
}

/// Checks zod ran through `.refine` that JSON Schema cannot show.
#[derive(Clone, Copy)]
pub enum Refine {
    None,
    /// send_message: text or attachment_paths, and an untrimmed room_title_hint.
    SendMessage,
    /// prepare_chat_attachment: the file name is not `.` or `..`.
    StagedFile,
}

/// Parse tool arguments. The error is the text the SDK put in its tool error result.
pub fn parse_owned(
    tool: &str,
    schema: &Value,
    args: Option<Value>,
    refine: Refine,
) -> Result<Value, String> {
    let empty = Value::Object(Map::new());
    let mut input = args
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut issues = Issues(Vec::new());
    let output = check(
        Some(&mut input),
        schema,
        &mut Vec::new(),
        &mut issues,
        refine,
    );
    if issues.0.is_empty()
        && let (Refine::SendMessage, Some(Value::Object(map))) = (refine, output.as_ref())
        && !map.contains_key("text")
        && !map.contains_key("attachment_paths")
    {
        issues.push(&[], "text or attachment_paths is required".into());
    }
    if issues.0.is_empty() {
        return Ok(output.unwrap_or(empty));
    }
    let text = issues
        .0
        .iter()
        .map(|(message, path)| {
            if path.is_empty() {
                message.clone()
            } else {
                format!("{message} at {}", dot_path(path))
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    Err(format!(
        "MCP error -32602: Input validation error: Invalid arguments for tool {tool}: {text}"
    ))
}

fn dot_path(path: &[Segment]) -> String {
    let mut out = String::new();
    for (index, segment) in path.iter().enumerate() {
        match segment {
            Segment::Key(key) if index == 0 => out.push_str(key),
            Segment::Key(key) => {
                out.push('.');
                out.push_str(key);
            }
            Segment::Index(i) if index == 0 => out.push_str(&i.to_string()),
            Segment::Index(i) => out.push_str(&format!("[{i}]")),
        }
    }
    out
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn primitive(value: &Value) -> String {
    match value {
        Value::String(s) => format!("\"{s}\""),
        other => other.to_string(),
    }
}

fn check(
    value: Option<&mut Value>,
    schema: &Value,
    path: &mut Vec<Segment>,
    issues: &mut Issues,
    refine: Refine,
) -> Option<Value> {
    if let Some(expected) = schema.get("const") {
        if value.as_deref() != Some(expected) {
            issues.push(
                path,
                format!("Invalid input: expected {}", primitive(expected)),
            );
            return None;
        }
        return value.map(Value::take);
    }
    if let Some(Value::Array(options)) = schema.get("enum") {
        if !value.as_deref().is_some_and(|v| options.contains(v)) {
            let joined = options.iter().map(primitive).collect::<Vec<_>>().join("|");
            issues.push(
                path,
                if options.len() == 1 {
                    format!("Invalid input: expected {joined}")
                } else {
                    format!("Invalid option: expected one of {joined}")
                },
            );
            return None;
        }
        return value.map(Value::take);
    }
    let kind = schema.get("type").and_then(Value::as_str).unwrap_or("");
    let expected = if kind == "integer" { "number" } else { kind };
    let actual = received(value.as_deref());
    let mismatch = |issues: &mut Issues, path: &[Segment]| {
        issues.push(
            path,
            format!("Invalid input: expected {expected}, received {}", actual),
        )
    };
    match (kind, value) {
        ("string", Some(Value::String(text))) => {
            let before = issues.0.len();
            let length = utf16_len(text);
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
                && (length as u64) < min
            {
                issues.push(
                    path,
                    format!("Too small: expected string to have >={min} characters"),
                );
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
                && (length as u64) > max
            {
                issues.push(
                    path,
                    format!("Too big: expected string to have <={max} characters"),
                );
            }
            if let Some(pattern) = schema.get("pattern").and_then(Value::as_str)
                && !matches(pattern, text)
            {
                let message = match schema.get("format").and_then(Value::as_str) {
                    Some("date") => "Invalid ISO date".to_string(),
                    Some("date-time") => "Invalid ISO datetime".to_string(),
                    _ => format!("Invalid string: must match pattern /{pattern}/"),
                };
                issues.push(path, message);
            }
            if issues.0.len() == before && refused(refine, path, text) {
                issues.push(path, "Invalid input".into());
            }
            Some(Value::String(std::mem::take(text)))
        }
        ("integer", Some(Value::Number(n))) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.fract() != 0.0 || f.abs() > MAX_SAFE {
                issues.push(path, "Invalid input: expected int, received number".into());
                return None;
            }
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                && f < min
            {
                issues.push(path, format!("Too small: expected number to be >={min}"));
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                && f > max
            {
                issues.push(path, format!("Too big: expected number to be <={max}"));
            }
            Some(Value::Number(Number::from(f as i64)))
        }
        ("boolean", Some(Value::Bool(b))) => Some(Value::Bool(*b)),
        ("array", Some(Value::Array(items))) => {
            let item_schema = schema.get("items").cloned().unwrap_or(Value::Null);
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter_mut().enumerate() {
                path.push(Segment::Index(index));
                if let Some(parsed) = check(Some(item), &item_schema, path, issues, refine) {
                    out.push(parsed);
                }
                path.pop();
            }
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                issues.push(
                    path,
                    format!("Too small: expected array to have >={min} items"),
                );
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                issues.push(
                    path,
                    format!("Too big: expected array to have <={max} items"),
                );
            }
            Some(Value::Array(out))
        }
        ("object", Some(Value::Object(input))) => {
            let empty = Map::new();
            let properties = schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let required: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut out = Map::new();
            for (key, property) in properties {
                let present = input.get_mut(key);
                if present.is_none() {
                    if let Some(default) = property.get("default") {
                        out.insert(key.clone(), default.clone());
                        continue;
                    }
                    if !required.contains(&key.as_str()) {
                        continue;
                    }
                }
                path.push(Segment::Key(key.clone()));
                if let Some(parsed) = check(present, property, path, issues, refine) {
                    out.insert(key.clone(), parsed);
                }
                path.pop();
            }
            if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                let unknown: Vec<String> = input
                    .keys()
                    .filter(|k| !properties.contains_key(*k))
                    .map(|k| format!("\"{k}\""))
                    .collect();
                if !unknown.is_empty() {
                    issues.push(
                        path,
                        format!(
                            "Unrecognized key{}: {}",
                            if unknown.len() > 1 { "s" } else { "" },
                            unknown.join(", ")
                        ),
                    );
                }
            }
            Some(Value::Object(out))
        }
        _ => {
            mismatch(issues, path);
            None
        }
    }
}

fn refused(refine: Refine, path: &[Segment], text: &str) -> bool {
    let key = match path {
        [Segment::Key(key)] => key.as_str(),
        _ => return false,
    };
    match (refine, key) {
        (Refine::SendMessage, "room_title_hint") => js_trim(text) != text,
        (Refine::StagedFile, "filename") => text == "." || text == "..",
        _ => false,
    }
}

/// Test a JavaScript pattern from the captured schema. `\d` is ASCII in JavaScript, Unicode in Rust.
pub fn matches(pattern: &str, text: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !cache.contains_key(pattern) {
        let regex = Regex::new(&translate(pattern)).expect("captured schema patterns compile");
        cache.insert(pattern.to_string(), regex);
    }
    cache[pattern].is_match(text).unwrap_or(false)
}

fn translate(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars().peekable();
    let mut class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('d') => out.push_str(if class { "0-9" } else { "[0-9]" }),
                Some('u') => {
                    let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                    out.push_str(&format!("\\x{{{hex}}}"));
                }
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push_str("\\\\"),
            },
            '[' if !class => {
                class = true;
                out.push(c);
            }
            ']' if class => {
                class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use serde_json::json;

    fn parse(
        tool: &str,
        schema: &Value,
        args: Option<&Value>,
        refine: Refine,
    ) -> Result<Value, String> {
        parse_owned(tool, schema, args.cloned(), refine)
    }
    fn schema(name: &str) -> Value {
        Catalog::new(true).find(name).unwrap().definition["inputSchema"].clone()
    }

    #[test]
    fn defaults_fill_and_unknown_keys_drop() {
        let parsed = parse(
            "list_chat_messages",
            &schema("list_chat_messages"),
            Some(&json!({"room_id": "1:2", "extra": 1})),
            Refine::None,
        )
        .unwrap();
        assert_eq!(parsed, json!({"limit": 50, "room_id": "1:2"}));
        let parsed = parse(
            "list_chat_messages",
            &schema("list_chat_messages"),
            Some(&json!({"room_id": "r", "limit": 3.0})),
            Refine::None,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            r#"{"limit":3,"room_id":"r"}"#
        );
    }

    #[test]
    fn issues_read_like_zod() {
        let error = parse(
            "send_message",
            &schema("send_message"),
            Some(&json!({"room_id": "x", "user_authorized": false})),
            Refine::SendMessage,
        )
        .unwrap_err();
        assert_eq!(
            error,
            "MCP error -32602: Input validation error: Invalid arguments for tool send_message: Invalid input: expected string, received undefined at request_id\nInvalid string: must match pattern /^\\d+:\\d+$/ at room_id\nInvalid input: expected true at user_authorized"
        );
        let base = json!({"request_id": "abcdefgh", "room_id": "1:0", "user_authorized": true});
        assert!(
            parse(
                "send_message",
                &schema("send_message"),
                Some(&base),
                Refine::SendMessage
            )
            .unwrap_err()
            .ends_with(": text or attachment_paths is required")
        );
        let mut hinted = base.clone();
        hinted["text"] = json!("hi");
        hinted["room_title_hint"] = json!("   ");
        assert!(
            parse(
                "send_message",
                &schema("send_message"),
                Some(&hinted),
                Refine::SendMessage
            )
            .unwrap_err()
            .ends_with(": Invalid input at room_title_hint")
        );
        hinted["room_title_hint"] = json!("24");
        assert!(
            parse(
                "send_message",
                &schema("send_message"),
                Some(&hinted),
                Refine::SendMessage
            )
            .is_ok()
        );
        let mut files = base.clone();
        files["attachment_paths"] = json!(["relative.png"]);
        assert!(
            parse(
                "send_message",
                &schema("send_message"),
                Some(&files),
                Refine::SendMessage
            )
            .unwrap_err()
            .ends_with("must match pattern /^\\// at attachment_paths[0]")
        );
        files["attachment_paths"] = json!(vec!["/tmp/a"; 11]);
        assert!(
            parse(
                "send_message",
                &schema("send_message"),
                Some(&files),
                Refine::SendMessage
            )
            .unwrap_err()
            .ends_with("Too big: expected array to have <=10 items at attachment_paths")
        );
    }

    #[test]
    fn formats_and_strict_objects() {
        let messages = schema("list_chat_messages");
        assert!(
            parse(
                "t",
                &messages,
                Some(&json!({"room_id": "r", "since": "2024-02-29"})),
                Refine::None
            )
            .is_ok()
        );
        assert!(
            parse(
                "t",
                &messages,
                Some(&json!({"room_id": "r", "since": "2023-02-29"})),
                Refine::None
            )
            .unwrap_err()
            .ends_with("Invalid ISO date at since")
        );
        assert!(
            parse(
                "t",
                &messages,
                Some(&json!({"room_id": "r", "since": "２０２４-01-01"})),
                Refine::None
            )
            .is_err()
        );
        let staging = schema("prepare_chat_attachment");
        let file = json!({"filename": "..", "content_base64": "AAAA", "sha256": "0".repeat(64)});
        assert!(
            parse("t", &staging, Some(&file), Refine::StagedFile)
                .unwrap_err()
                .ends_with("Invalid input at filename")
        );
        let file = json!({"filename": "a\u{1}", "content_base64": "AAAA", "sha256": "0".repeat(64), "x": 1});
        let error = parse("t", &staging, Some(&file), Refine::StagedFile).unwrap_err();
        assert!(
            error.contains("at filename") && error.ends_with("Unrecognized key: \"x\""),
            "{error}"
        );
        let hint = schema("send_message")["properties"]["room_title_hint"]["pattern"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            matches(&hint, "방 이름 😀")
                && !matches(&hint, "a\u{2028}b")
                && !matches(&hint, "a\u{85}")
        );
        let recent = schema("list_recent_events");
        assert!(
            parse(
                "t",
                &recent,
                Some(&json!({"since": "2026-01-01T00:00:00+09:00"})),
                Refine::None
            )
            .is_ok()
        );
        assert!(
            parse(
                "t",
                &recent,
                Some(&json!({"since": "2026-01-01"})),
                Refine::None
            )
            .unwrap_err()
            .ends_with("Invalid ISO datetime at since")
        );
    }
}
