//! Tunnel envelope bounds (port of envelope.mjs).
use crate::js::stringify;
use serde_json::{Map, Value, json};

/// The hosted tunnel accepts a serialized request or response envelope only below 10,485,760 bytes.
pub const ENVELOPE_LIMIT: usize = 10_485_760;
/// Hosted outer metadata and its serializer are not observable here; this reserve is an assumption, not a measurement.
pub const OUTER_RESERVE: usize = 262_144;
/// Largest decoded attachment the staging tool accepts, so a whole request fits the envelope.
#[allow(dead_code)]
pub const RAW_LIMIT: usize = 7 * 1024 * 1024;
pub const MAX_ID_BYTES: usize = 4096;
pub const MAX_META_BYTES: usize = 65_536;

/// Bytes after embedding a frame as a JSON string with HTML-safe escaping. This also bounds embedding it as a nested object.
pub fn modeled_bytes(text: &str) -> usize {
    let mut extra = 2;
    for c in text.chars() {
        extra += match c {
            '"' | '\\' => 1,
            '<' | '>' | '&' => 5,
            '\u{2028}' | '\u{2029}' => 3,
            _ => 0,
        };
    }
    text.len() + extra
}

pub fn within_budget(text: &str) -> bool {
    modeled_bytes(text) + OUTER_RESERVE < ENVELOPE_LIMIT
}

/// Bound what a reply can reflect before the request is handled.
pub fn bound_request(message: &Map<String, Value>) -> Option<Value> {
    let (Some(_), Some(id)) = (message.get("method"), message.get("id")) else {
        return None;
    };
    if id.as_str().is_some_and(|id| id.len() > MAX_ID_BYTES) {
        return Some(
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Request id exceeds the local size bound."}}),
        );
    }
    if let Some(meta) = message.get("params").and_then(|p| p.get("_meta"))
        && stringify(meta).len() > MAX_META_BYTES
    {
        return Some(
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600, "message": "Request metadata exceeds the local size bound."}}),
        );
    }
    None
}

/// Replace a final response that would not fit. Content is never truncated.
pub fn fit_response(message: Value, text: &str, effect: &str) -> Value {
    let Some(id) = message.get("id").cloned() else {
        return message;
    };
    if within_budget(&stringify(&message)) {
        return message;
    }
    let error =
        json!({"code": "too_large", "retryable": false, "stage": "response", "effect": effect});
    let result = message.get("result");
    let replacement = if result
        .and_then(|r| r.get("content"))
        .is_some_and(Value::is_array)
    {
        let mut body = Map::new();
        if let Some(kind) = result
            .and_then(|r| r.get("resultType"))
            .filter(|v| crate::js::truthy(Some(v)))
        {
            body.insert("resultType".into(), kind.clone());
        }
        body.insert("content".into(), json!([{"type": "text", "text": text}]));
        body.insert("structuredContent".into(), json!({"error": error}));
        body.insert("isError".into(), json!(true));
        json!({"jsonrpc": "2.0", "id": id, "result": body})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": text, "data": error}})
    };
    if within_budget(&stringify(&replacement)) {
        replacement
    } else {
        json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32603, "message": "Response exceeds the tunnel size budget."}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_results_become_structured_errors() {
        let big = "<".repeat(2_000_000);
        let message = json!({"result": {"resultType": "complete", "content": [{"type": "text", "text": big}]}, "jsonrpc": "2.0", "id": 7});
        let fitted = fit_response(message, "too big", "unknown");
        assert_eq!(
            fitted,
            json!({"jsonrpc": "2.0", "id": 7, "result": {"resultType": "complete", "content": [{"type": "text", "text": "too big"}],
            "structuredContent": {"error": {"code": "too_large", "retryable": false, "stage": "response", "effect": "unknown"}}, "isError": true}})
        );
        let small = json!({"result": {}, "jsonrpc": "2.0", "id": 1});
        assert_eq!(fit_response(small.clone(), "x", "none"), small);
        assert_eq!(modeled_bytes("a\"<\u{2028}"), 1 + 1 + 1 + 3 + 2 + 1 + 5 + 3);
    }

    #[test]
    fn requests_with_huge_ids_or_meta_are_refused() {
        let id = json!({"jsonrpc": "2.0", "id": "x".repeat(4097), "method": "ping"});
        assert_eq!(
            bound_request(id.as_object().unwrap()).unwrap()["id"],
            Value::Null
        );
        let meta = json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"_meta": {"a": "x".repeat(70000)}}});
        assert_eq!(
            bound_request(meta.as_object().unwrap()).unwrap()["error"]["code"],
            -32600
        );
        assert!(
            bound_request(
                json!({"jsonrpc": "2.0", "method": "notifications/x"})
                    .as_object()
                    .unwrap()
            )
            .is_none()
        );
    }
}
