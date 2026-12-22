//! Port of `src/message-batch.mjs`: quiet-period batch payloads.

use serde_json::{Value, json};

use crate::sym_message_policy;

pub const QUIET_MS: i64 = 300_000;

/// `isAI(message)`: an `[AI발신]` first line in the first 1000 UTF-16 units, tags removed.
pub fn is_ai(message: &Value) -> bool {
    sym_message_policy::ai_text(message.get("text").and_then(Value::as_str).unwrap_or(""))
}

/// `publicMessage(message)`: drops the worker-only `type_code` and `batch_context`.
pub fn public_message(message: &Value) -> Value {
    let mut message = message.clone();
    if let Some(fields) = message.as_object_mut() {
        fields.remove("type_code");
        fields.remove("batch_context");
    }
    message
}

fn sender_is(message: &Value, owner: &str) -> bool {
    message.get("sender_id").and_then(Value::as_str) == Some(owner)
}

/// `batchData(owner, buffer)`: `None` when the batch is empty or suppressed by SYM policy.
pub fn batch_data(owner: &str, buffer: &[Value]) -> Option<Value> {
    let messages: Vec<&Value> = buffer
        .iter()
        .filter(|m| !(sender_is(m, owner) && is_ai(m)))
        .collect();
    let sources: Vec<Value> = messages
        .iter()
        .map(|m| {
            let plain = m.get("batch_context").and_then(|c| c.get("plain_text"))
                == Some(&Value::Bool(true));
            let known = if plain { json!([]) } else { Value::Null };
            let mut source = serde_json::Map::new();
            for (key, value) in [("sender_id", m.get("sender_id")), ("body", m.get("text"))] {
                if let Some(value) = value {
                    source.insert(key.into(), value.clone());
                }
            }
            source.insert("mentions".into(), known.clone());
            source.insert("attachments".into(), known);
            json!({ "source": source })
        })
        .collect();
    if messages.is_empty() || sym_message_policy::message_batch_policy(owner, &sources).suppress {
        return None;
    }
    let from_me: Vec<bool> = messages.iter().map(|m| sender_is(m, owner)).collect();
    let from_ai: Vec<bool> = messages.iter().map(|m| is_ai(m)).collect();
    let count = |flags: &[bool], wanted: bool| flags.iter().filter(|flag| **flag == wanted).count();
    let last = messages[messages.len() - 1];
    let room_name = match last.get("room_name") {
        None | Some(Value::Null) => json!(""),
        Some(name) => name.clone(),
    };
    let mut data = json!({
        "room_name": room_name,
        "message_ids": messages.iter().map(|m| m.get("message_id").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>(),
        "messages": messages.iter().map(|m| public_message(m)).collect::<Vec<_>>(),
        "from_me": from_me,
        "from_ai": from_ai,
        "from_me_count": count(&from_me, true),
        "others_count": count(&from_me, false),
        "from_ai_count": count(&from_ai, true),
        "count": messages.len(),
        "quiet_ms": QUIET_MS,
    });
    // JSON.stringify omits an undefined room_id.
    if let Some(room) = messages[0].get("room_id") {
        data["room_id"] = room.clone();
    }
    Some(data)
}
