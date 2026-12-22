//! The seven common read tools shared with the Messages connector (port of chat-tools.mjs, KakaoTalk service).
use crate::js::{copy, nullish, obj, or, stringify, truthy};
use crate::worker::{Failure, Worker};
use base64::Engine;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

const SERVICE: &str = "kakaotalk";
const SCOPE: &str = "Only messages and attachments available to the connected Mac. Unsynced history may be missing.";
const READ_FAILED: &str = "Read failed (unsupported_filter means this service does not provide that filter). Check exact room/message/attachment IDs, availability, supported image format and size. No messages were sent or marked read.";

enum ChatError {
    Worker(Failure),
    Named(&'static str),
    /// Anything the JavaScript would have thrown as a TypeError on an unexpected reader reply.
    Malformed,
}

pub fn text_result(result: Value) -> Value {
    json!({"content": [{"type": "text", "text": stringify(&result)}], "structuredContent": result})
}

fn binding(name: &str, p: &Value) -> String {
    let field = |key: &str| or(p.get(key), Value::Null);
    stringify(&json!([
        SERVICE,
        name,
        field("room_id"),
        field("query"),
        field("folder_id"),
        field("unread_only"),
        field("since"),
        field("until")
    ]))
}

/// Node's base64url decoder: accepts both alphabets, skips other characters and stops at padding.
fn lenient_base64(text: &str) -> Vec<u8> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}

fn decode(name: &str, p: &Value) -> Result<Value, ChatError> {
    let Some(cursor) = p.get("cursor").and_then(Value::as_str) else {
        return Ok(json!(0));
    };
    let token: Value = serde_json::from_str(&String::from_utf8_lossy(&lenient_base64(cursor)))
        .map_err(|_| ChatError::Named("invalid_cursor"))?;
    let value = token.get("value");
    let valid_value = match value {
        Some(Value::Number(n)) => n
            .as_f64()
            .is_some_and(|f| f >= 0.0 && f.fract() == 0.0 && f <= 9007199254740991.0),
        Some(Value::String(s)) => !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    };
    if token.get("binding").and_then(Value::as_str) != Some(binding(name, p).as_str())
        || !valid_value
    {
        return Err(ChatError::Named("invalid_cursor"));
    }
    Ok(value.cloned().expect("checked above"))
}

fn encode(name: &str, p: &Value, value: Option<&Value>) -> Value {
    match nullish(value) {
        None => Value::Null,
        Some(value) => {
            let token = json!({"binding": binding(name, p), "value": value});
            Value::String(
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(stringify(&token)),
            )
        }
    }
}

/// `Number(value)` for a cursor value: an integer, or a digit string.
fn offset(value: &Value) -> Value {
    match value {
        Value::String(digits) => digits
            .parse::<u64>()
            .map(Value::from)
            .unwrap_or_else(|_| json!(digits.parse::<f64>().unwrap_or(f64::NAN))),
        other => crate::js::normalize_numbers(other.clone()),
    }
}

fn message(m: &Value) -> Result<Value, ChatError> {
    let m = m.as_object().ok_or(ChatError::Malformed)?;
    let mut out = Map::new();
    copy(&mut out, "message_id", m.get("message_id"));
    let room_ids = nullish(m.get("room_ids"))
        .cloned()
        .unwrap_or_else(|| json!([or(m.get("room_id"), Value::Null)]));
    out.insert("room_ids".into(), room_ids);
    out.insert("text".into(), or(m.get("text"), Value::Null));
    out.insert(
        "body_unavailable".into(),
        or(m.get("body_unavailable"), json!(false)),
    );
    out.insert("sent_at".into(), or(m.get("sent_at"), Value::Null));
    out.insert("is_from_me".into(), or(m.get("is_from_me"), json!(false)));
    out.insert("sender".into(), or(m.get("sender"), Value::Null));
    let attachment = nullish(m.get("attachment"));
    let attachments = if truthy(attachment.and_then(|a| a.get("download_available"))) {
        json!([{"attachment_id": "0", "name": or(attachment.and_then(|a| a.get("name")), Value::Null), "mime_type": null, "size_bytes": null}])
    } else {
        json!([])
    };
    out.insert("attachments".into(), attachments);
    let mut details = Map::new();
    copy(&mut details, "room_name", m.get("room_name"));
    copy(&mut details, "type", m.get("type"));
    copy(
        &mut details,
        "newer_than_last_seen",
        m.get("newer_than_last_seen"),
    );
    out.insert("details".into(), Value::Object(details));
    Ok(Value::Object(out))
}

fn messages(r: &Value) -> Result<Vec<Value>, ChatError> {
    r.get("messages")
        .and_then(Value::as_array)
        .ok_or(ChatError::Malformed)?
        .iter()
        .map(message)
        .collect()
}

async fn execute(
    worker: &Worker,
    name: &str,
    p: Value,
    cancel: Option<CancellationToken>,
) -> Result<Value, ChatError> {
    let run = |op: &'static str, args: Value| {
        let cancel = cancel.clone();
        async move {
            worker
                .run(op, args, cancel)
                .await
                .map_err(ChatError::Worker)
        }
    };
    match name {
        "list_message_attachments" => return run("kakao_list_attachments", p).await,
        "download_attachment" => {
            let r = run("kakao_get_attachment", p.clone()).await?;
            if r.is_null() {
                return Err(ChatError::Malformed);
            }
            let mut out = Map::new();
            for key in ["room_id", "message_id", "attachment_id"] {
                copy(&mut out, key, p.get(key));
            }
            for (key, source) in [
                ("path", "path"),
                ("filename", "filename"),
                ("mime_type", "mime_type"),
                ("size_bytes", "bytes"),
                ("sha256", "sha256"),
            ] {
                copy(&mut out, key, r.get(source));
            }
            out.insert("location".into(), json!("connected_mac"));
            return Ok(Value::Object(out));
        }
        "read_image" => {
            let r = run("kakao_read_image", p).await?;
            let Value::Object(mut metadata) = r else {
                return Err(ChatError::Malformed);
            };
            let image = metadata.shift_remove("image");
            let metadata = Value::Object(metadata);
            let mut picture = Map::new();
            picture.insert("type".into(), json!("image"));
            copy(&mut picture, "data", image.as_ref());
            copy(&mut picture, "mimeType", metadata.get("mime_type"));
            return Ok(
                json!({"content": [{"type": "text", "text": stringify(&metadata)}, picture], "structuredContent": metadata}),
            );
        }
        "get_chat_message" => {
            let mut args = p;
            args["limit"] = json!(1);
            let r = run("kakao_get_message", args).await?;
            let list = messages(&r)?;
            if list.len() != 1 {
                return Err(ChatError::Named("message_not_found"));
            }
            return Ok(json!({"message": list.into_iter().next(), "cache_scope": SCOPE}));
        }
        _ => {}
    }
    let value = decode(name, &p)?;
    let mut params = p.clone();
    let map = params
        .as_object_mut()
        .expect("parsed arguments are an object");
    map.shift_remove("cursor");
    map.insert("offset".into(), offset(&value));
    let op = match name {
        "list_chat_rooms" => "kakao_list_chats",
        "list_chat_messages" => "kakao_read_messages",
        _ => "kakao_search_messages",
    };
    let r = run(op, params).await?;
    if r.is_null() {
        return Err(ChatError::Malformed);
    }
    let next = r.get("next_offset");
    let has_more = nullish(next).is_some();
    let next_cursor = encode(name, &p, next);
    if name == "list_chat_rooms" {
        let chats = nullish(r.get("chats"))
            .or_else(|| r.get("rooms"))
            .and_then(Value::as_array)
            .ok_or(ChatError::Malformed)?;
        let rooms = chats
            .iter()
            .map(|c| {
                let c = c.as_object().ok_or(ChatError::Malformed)?;
                let mut room = Map::new();
                copy(&mut room, "room_id", c.get("room_id"));
                copy(&mut room, "name", c.get("name"));
                room.insert(
                    "last_message_at".into(),
                    nullish(c.get("last_message_at"))
                        .or_else(|| nullish(c.get("last_updated_at")))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                let mut details = Map::new();
                copy(&mut details, "name_source", c.get("name_source"));
                copy(&mut details, "unread_count", c.get("unread_count"));
                copy(&mut details, "member_count", c.get("member_count"));
                room.insert("details".into(), Value::Object(details));
                Ok(Value::Object(room))
            })
            .collect::<Result<Vec<_>, ChatError>>()?;
        return Ok(obj([
            ("rooms", Value::Array(rooms)),
            ("has_more", json!(has_more)),
            ("next_cursor", next_cursor),
            ("cache_scope", json!(SCOPE)),
        ]));
    }
    let list = messages(&r)?;
    let scanned = nullish(r.get("scanned"))
        .cloned()
        .unwrap_or_else(|| json!(list.len()));
    Ok(obj([
        ("messages", Value::Array(list)),
        ("has_more", json!(has_more)),
        ("next_cursor", next_cursor),
        ("cache_scope", json!(SCOPE)),
        ("scanned", scanned),
        (
            "unreadable_bodies",
            or(r.get("unreadable_bodies"), json!(0)),
        ),
    ]))
}

/// Run one common read tool with already validated arguments and return its CallToolResult.
pub async fn call(
    worker: &Worker,
    name: &str,
    args: Value,
    cancel: Option<CancellationToken>,
) -> Value {
    match execute(worker, name, args, cancel).await {
        Ok(result) if truthy(result.get("content")) => result,
        Ok(result) if result.is_null() => failed(ChatError::Malformed),
        Ok(result) => text_result(result),
        Err(error) => failed(error),
    }
}

fn failed(error: ChatError) -> Value {
    let (code, retryable) = match &error {
        ChatError::Worker(failure) => {
            let detail = failure.detail();
            (
                or(detail.get("code"), json!("attachment_or_read_failed")),
                or(detail.get("retryable"), json!(false)),
            )
        }
        ChatError::Named(code) => (json!(code), json!(false)),
        ChatError::Malformed => (json!("attachment_or_read_failed"), json!(false)),
    };
    let body = json!({"error": {"code": code, "retryable": retryable}, "message": READ_FAILED});
    let mut result = text_result(body);
    let map = result.as_object_mut().expect("object");
    let mut ordered = Map::new();
    ordered.insert("isError".into(), json!(true));
    ordered.append(map);
    Value::Object(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_match_the_node_encoding() {
        let p = json!({"limit": 2, "room_id": "room"});
        let cursor = encode("list_chat_messages", &p, Some(&json!(3)));
        // Buffer.from(JSON.stringify({binding, value:3})).toString('base64url') in Node.
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"binding":"[\"kakaotalk\",\"list_chat_messages\",\"room\",null,null,null,null,null]","value":3}"#);
        assert_eq!(cursor, json!(expected));
        let mut next = p.clone();
        next["cursor"] = cursor.clone();
        assert_eq!(decode("list_chat_messages", &next).ok(), Some(json!(3)));
        next["room_id"] = json!("other");
        assert!(matches!(
            decode("list_chat_messages", &next),
            Err(ChatError::Named("invalid_cursor"))
        ));
        let null_token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("null");
        assert!(matches!(
            decode(
                "list_chat_messages",
                &json!({"room_id": "room", "cursor": null_token})
            ),
            Err(ChatError::Named("invalid_cursor"))
        ));
        assert_eq!(
            encode("list_chat_messages", &p, Some(&Value::Null)),
            Value::Null
        );
    }

    #[test]
    fn messages_keep_the_public_shape() {
        let m = message(&json!({"message_id": "9", "room_id": "1:2", "text": null, "attachment": {"download_available": 1, "name": "a.png"},
            "room_name": "R", "type": 2})).ok().unwrap();
        assert_eq!(
            stringify(&m),
            r#"{"message_id":"9","room_ids":["1:2"],"text":null,"body_unavailable":false,"sent_at":null,"is_from_me":false,"sender":null,"attachments":[{"attachment_id":"0","name":"a.png","mime_type":null,"size_bytes":null}],"details":{"room_name":"R","type":2}}"#
        );
    }
}
