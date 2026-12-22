//! JavaScript value semantics the Node server relied on: `??`, truthiness, number shape and JSON.stringify.
use serde_json::{Map, Number, Value};

const MAX_SAFE: f64 = 9007199254740991.0;

/// JSON.parse followed by JSON.stringify prints an integral double without a fraction.
pub fn normalize_numbers(value: Value) -> Value {
    match value {
        Value::Number(n) => Value::Number(normalize_number(n)),
        Value::Array(items) => Value::Array(items.into_iter().map(normalize_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, normalize_numbers(v)))
                .collect(),
        ),
        other => other,
    }
}

fn normalize_number(n: Number) -> Number {
    if n.is_f64()
        && let Some(f) = n.as_f64()
        && f.fract() == 0.0
        && f.abs() <= MAX_SAFE
    {
        return Number::from(f as i64);
    }
    n
}

/// `a ?? b`: a missing key and null both fall back.
pub fn nullish(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

pub fn or(value: Option<&Value>, fallback: Value) -> Value {
    nullish(value).cloned().unwrap_or(fallback)
}

pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// Copy `key` only when the source has it, as an object literal with an undefined value serializes without it.
pub fn copy(out: &mut Map<String, Value>, key: &str, source: Option<&Value>) {
    if let Some(value) = source {
        out.insert(key.to_string(), value.clone());
    }
}

pub fn stringify(value: &Value) -> String {
    serde_json::to_string(value).expect("JSON values always serialize")
}

/// JavaScript `string.length`: UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The characters String.prototype.trim removes.
pub fn js_trim(text: &str) -> &str {
    let space = |c: char| matches!(c, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}');
    text.trim_matches(space)
}

pub fn obj(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integral_doubles_print_like_javascript() {
        let parsed: Value = serde_json::from_str(r#"{"a":5.0,"b":[1.5,2.0],"c":1e300}"#).unwrap();
        assert_eq!(
            stringify(&normalize_numbers(parsed)),
            r#"{"a":5,"b":[1.5,2],"c":1e+300}"#
        );
    }

    #[test]
    fn truthiness_and_nullish_follow_javascript() {
        assert!(
            !truthy(Some(&json!(0)))
                && !truthy(Some(&json!("")))
                && !truthy(None)
                && truthy(Some(&json!([])))
        );
        assert_eq!(or(Some(&Value::Null), json!(1)), json!(1));
        assert_eq!(or(Some(&json!(false)), json!(1)), json!(false));
        assert_eq!(js_trim("\u{feff} a \n"), "a");
        assert_eq!(utf16_len("a😀"), 3);
    }
}
