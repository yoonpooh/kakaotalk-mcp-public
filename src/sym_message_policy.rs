//! Port of `src/sym-message-policy.mjs`: SYM short-chatter suppression and batch audience.

use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::{Value, json};

use crate::event_js as js;

static SHORT_REPLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:넵+|네+|넹+|넴+|예|웅+|응+|확인|확인했습니다|확인했어요|확인요|알겠습니다|알겠어요|알겠어|감사합니다|감사해요|감사|고맙습니다|고마워요?|쌩큐|땡큐|thanks?|thx|ok(?:ay)?|ㅇㅋ+|ㅇㅇ+|오케이|ㄱㅅ+|[ㅋㅎ]+|ㅠ+|ㅜ+|안녕하세요|좋아요|좋습니다|굿)[!.~]*$",
    )
    .expect("short reply pattern")
});
static EMOJI_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\p{Extended_Pictographic}|\p{Regional_Indicator}|\p{Emoji_Modifier}|\x{FE0F}|\x{200D}|[0-9#*]\x{FE0F}?\x{20E3})+$")
        .expect("emoji pattern")
});
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("tag pattern"));
static NBSP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)&nbsp;").expect("nbsp pattern"));
static AI_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\[AI발신\](?:\r?\n|$)").expect("AI pattern"));

/// `text.replace(/<[^>]*>/g, '')`.
pub(crate) fn strip_tags(text: &str) -> String {
    TAG.replace_all(text, "").into_owned()
}

/// `/^\[AI발신\](?:\r?\n|$)/i.test(text.slice(0, 1000).replace(/<[^>]*>/g, ''))`.
pub(crate) fn ai_text(text: &str) -> bool {
    AI_PREFIX
        .is_match(&strip_tags(js::utf16_prefix(text, 1000)))
        .unwrap_or(false)
}

fn matches(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

fn includes(list: &Value, owner: &str) -> bool {
    list.as_array()
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(owner)))
}

fn source(message: &Value) -> Option<&Value> {
    message.get("source").filter(|source| !source.is_null())
}

fn short_chatter(owner: &str, source: Option<&Value>) -> bool {
    let Some(source) = source else { return false };
    let (Some(body), Some(mentions), Some(attachments)) = (
        source.get("body").and_then(Value::as_str),
        source.get("mentions").filter(|v| v.is_array()),
        source.get("attachments").and_then(Value::as_array),
    ) else {
        return false;
    };
    if !js::truthy(source.get("sender_id")) {
        return false;
    }
    if !attachments.is_empty()
        || includes(mentions, owner)
        || body.contains(['?', '？', '❓', '❔'])
    {
        return false;
    }
    let text: String = NBSP
        .replace_all(&strip_tags(body), " ")
        .chars()
        .filter(|c| !js::is_space(*c))
        .collect();
    text.chars().count() <= 5 && (matches(&SHORT_REPLY, &text) || matches(&EMOJI_ONLY, &text))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchPolicy {
    pub suppress: bool,
    pub has_owner_mention: bool,
}

/// `messageBatchPolicy(owner, messages)`; each message is `{source: {sender_id, body, mentions, attachments}}`.
pub fn message_batch_policy(owner: &str, messages: &[Value]) -> BatchPolicy {
    let others: Vec<&Value> = messages
        .iter()
        .filter(|message| {
            source(message)
                .and_then(|s| s.get("sender_id"))
                .and_then(Value::as_str)
                != Some(owner)
        })
        .collect();
    let own_only = !messages.is_empty() && others.is_empty();
    let suppress = own_only
        || !others.is_empty()
            && others
                .iter()
                .all(|message| short_chatter(owner, source(message)));
    let has_owner_mention = messages.iter().any(|message| {
        source(message)
            .and_then(|s| s.get("mentions"))
            .is_some_and(|m| includes(m, owner))
    });
    BatchPolicy {
        suppress,
        has_owner_mention,
    }
}

/// `messageBatchAudience(owner, messages, payload)`.
pub fn message_batch_audience(owner: &str, messages: &[Value], payload: &Value) -> Value {
    let Some(ids) = payload
        .get("message_ids")
        .and_then(Value::as_array)
        .filter(|ids| !ids.is_empty())
    else {
        return json!({});
    };
    let at = |index: usize| messages.get(index).and_then(source);
    let from_me: Vec<bool> = (0..ids.len())
        .map(|index| {
            match at(index)
                .and_then(|s| s.get("sender_id"))
                .filter(|v| js::truthy(Some(v)))
            {
                Some(sender) => sender.as_str() == Some(owner),
                None => {
                    payload.get("from_me").and_then(|v| v.get(index)) == Some(&Value::Bool(true))
                }
            }
        })
        .collect();
    let from_ai: Vec<bool> = (0..ids.len())
        .map(|index| {
            match payload
                .get("from_ai")
                .and_then(|v| v.get(index))
                .and_then(Value::as_bool)
            {
                Some(flag) => flag,
                None => ai_text(
                    at(index)
                        .and_then(|s| s.get("body"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
            }
        })
        .collect();
    let count = |flags: &[bool], wanted: bool| flags.iter().filter(|flag| **flag == wanted).count();
    json!({
        "from_me": from_me,
        "from_ai": from_ai,
        "from_me_count": count(&from_me, true),
        "others_count": count(&from_me, false),
        "from_ai_count": count(&from_ai, true),
    })
}
