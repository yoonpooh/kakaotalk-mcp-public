//! Port of kakaotalk-mcp tests/sym-message-policy.test.mjs, plus webhook rules checked against values
//! computed by the Node implementation at edcc693.
mod common;

use std::net::IpAddr;

use common::secret;
use kakaotalk_mcp::event_webhook::{
    WebhookSubscription, callback_url, post_webhook_with, public_address, signed_headers,
    signing_key,
};
use kakaotalk_mcp::sym_message_policy::{
    BatchPolicy, message_batch_audience, message_batch_policy,
};
use serde_json::{Value, json};

const OWNER: &str = "owner";

fn source(extra: Value, room_kind: Value) -> Value {
    let mut source = json!({"sender_id": "other", "mentions": []});
    for (key, value) in extra.as_object().unwrap() {
        source[key] = value.clone();
    }
    json!({"source": source, "room_kind": room_kind})
}

fn group(extra: Value) -> Value {
    source(extra, json!("group"))
}

fn policy(suppress: bool, has_owner_mention: bool) -> BatchPolicy {
    BatchPolicy {
        suppress,
        has_owner_mention,
    }
}

#[test]
fn room_kinds_share_one_policy_and_owner_mentions_remain_visible() {
    assert_eq!(
        message_batch_policy(OWNER, &[group(json!({}))]),
        policy(false, false)
    );
    assert_eq!(
        message_batch_policy(OWNER, &[source(json!({}), json!("direct"))]),
        policy(false, false)
    );
    assert_eq!(
        message_batch_policy(OWNER, &[group(json!({"mentions": [OWNER]}))]),
        policy(false, true)
    );
}

#[test]
fn missing_audience_fields_derive_from_sources() {
    let messages = [
        group(json!({"sender_id": OWNER, "body": "<p>[AI발신]\n처리 완료</p>"})),
        group(json!({"body": "업무 요청"})),
        json!({"source": null}),
    ];
    assert_eq!(
        message_batch_audience(OWNER, &messages, &json!({"message_ids": ["a", "b", "c"]})),
        json!({"from_me": [true, false, false], "from_ai": [true, false, false], "from_me_count": 1, "from_ai_count": 1, "others_count": 2})
    );
    assert_eq!(
        message_batch_audience(
            OWNER,
            &[],
            &json!({"message_ids": ["a", "b"], "from_me": [true, false], "from_ai": [true, false]})
        ),
        json!({"from_me": [true, false], "from_ai": [true, false], "from_me_count": 1, "from_ai_count": 1, "others_count": 1})
    );
    assert_eq!(
        message_batch_audience(OWNER, &[], &json!({"message_ids": []})),
        json!({})
    );
}

#[test]
fn only_owner_only_batches_drop_and_missing_metadata_passes() {
    assert!(message_batch_policy(OWNER, &[group(json!({"sender_id": OWNER}))]).suppress);
    assert!(
        !message_batch_policy(
            OWNER,
            &[group(json!({"sender_id": OWNER})), group(json!({}))]
        )
        .suppress
    );
    for messages in [
        vec![],
        vec![json!({"source": null})],
        vec![group(json!({"sender_id": null}))],
        vec![group(json!({"mentions": null}))],
        vec![source(json!({}), json!("direct"))],
        vec![source(json!({}), Value::Null)],
    ] {
        assert_eq!(
            message_batch_policy(OWNER, &messages),
            policy(false, false),
            "{messages:?}"
        );
    }
}

#[test]
fn short_chatter_is_judged_only_on_other_senders() {
    let message = |body: &str| group(json!({"body": body, "attachments": []}));
    for body in [
        "ㅋㅋ",
        "ㅎㅎ",
        "넵",
        "네",
        "확인",
        "감사합니다",
        "👍",
        "👍🏽",
        "네 !",
        "ㅇㅋ",
        "쌩큐",
        "ok",
        "OK~",
        "&nbsp;네!",
        "<b>넵</b>",
        "🇰🇷",
        "1️⃣",
    ] {
        assert!(
            message_batch_policy(OWNER, &[message(body)]).suppress,
            "{body}"
        );
        assert!(
            message_batch_policy(
                OWNER,
                &[
                    group(json!({"sender_id": OWNER, "body": "중요한 요청", "attachments": []})),
                    message(body)
                ]
            )
            .suppress,
            "{body}"
        );
    }
    for body in [
        "수정해줘",
        "확인부탁",
        "다시보내",
        "네?",
        "네？",
        "❓",
        "ㅋㅋㅋㅋㅋㅋ",
        "감사합니다!",
        "[AI발신]\n업무 처리 요청",
    ] {
        assert!(
            !message_batch_policy(OWNER, &[message(body)]).suppress,
            "{body}"
        );
    }
    for extra in [
        json!({"attachments": [{"name": "fixture.txt"}]}),
        json!({"mentions": [OWNER]}),
        json!({"body": null}),
        json!({"attachments": null}),
        json!({"mentions": null}),
    ] {
        let mut fields = json!({"body": "네", "attachments": []});
        for (key, value) in extra.as_object().unwrap() {
            fields[key] = value.clone();
        }
        assert!(!message_batch_policy(OWNER, &[group(fields)]).suppress);
    }
    assert!(
        message_batch_policy(
            OWNER,
            &[group(
                json!({"sender_id": OWNER, "body": "네?", "mentions": [OWNER], "attachments": [{}]})
            )]
        )
        .suppress
    );
}

fn subscription() -> WebhookSubscription {
    WebhookSubscription {
        id: "sub_x".into(),
        callback_url: "https://example.com/webhook".into(),
        secret: secret(),
        previous_secret: None,
        rotated_at: None,
    }
}

#[test]
fn signatures_match_node() {
    let headers = signed_headers(&subscription(), "evt", r#"{"a":1}"#, 1_800_000_000_123).unwrap();
    assert_eq!(
        headers,
        [
            ("Content-Type", "application/json"),
            ("webhook-id", "evt"),
            ("webhook-timestamp", "1800000000"),
            (
                "webhook-signature",
                "v1,hDBlsQRxXU73/PAprMsQTN31bgUd4G6L1dBJTpDrLww="
            ),
            ("X-MCP-Subscription-Id", "sub_x"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
    );
    let mut rotated = subscription();
    rotated.previous_secret = Some(format!(
        "whsec_{}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [2u8; 24])
    ));
    rotated.rotated_at = Some(1_800_000_000_000);
    let headers = signed_headers(&rotated, "evt", "{}", 1_800_000_000_123).unwrap();
    assert_eq!(
        headers[3].1,
        "v1,9cH0/xYk1bnZRA91EN9C3goTKuFQrrGz4QWO6C1Smt0= v1,jZRopQNewgni2bCIJO0CdXxqxyihUqLRmljvfsYgWgo="
    );
    let headers = signed_headers(&rotated, "evt", "{}", 1_800_000_300_000).unwrap();
    assert!(
        !headers[3].1.contains(' '),
        "previous secret expires after five minutes"
    );
}

#[test]
fn signing_keys_match_node() {
    let a = "AQEB";
    for (secret, length) in [
        (secret(), Some(32)),
        (
            format!("whsec_{}", "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="),
            None,
        ),
        (format!("whsec_{}AQ==", a.repeat(21)), Some(64)),
        (format!("whsec_{}AQE=", a.repeat(21)), None),
        ("whsec_AQ".into(), None),
        (format!("whsec_{}", a.repeat(8)), Some(24)),
        (format!("whsec_{}=", a.repeat(8)), Some(24)),
        (format!("whsec_{}AQE=", a.repeat(7)), None),
        (format!("whsec_{}AQF=", a.repeat(7)), None),
        (format!("whsec_{}===", a.repeat(8)), None),
        (format!("whsec_{}-_", a.repeat(8)), None),
        (format!("wh_{}", a.repeat(8)), None),
    ] {
        assert_eq!(
            signing_key(&secret).ok().map(|k| k.len()),
            length,
            "{secret}"
        );
    }
}

#[test]
fn callback_urls_match_node() {
    for (input, href) in [
        ("https://EXAMPLE.com:443/a?b#", "https://example.com/a?b#"),
        ("https://例え.jp/x", "https://xn--r8jz45g.jp/x"),
        ("https://example.com", "https://example.com/"),
        ("https://a.b.c./p q", "https://a.b.c./p%20q"),
    ] {
        assert_eq!(callback_url(input).unwrap(), href, "{input}");
    }
    for input in [
        "  https://example.com/\t#x",
        "http://example.com",
        "https://localhost",
        "https://a.localhost",
        "https://x.local",
        "https://1.2.3.4",
        "https://[2001:4860::1]",
        "https://u:p@example.com",
        "https://example.com:8443",
        "https://example.com/#frag",
        "https://0x7f.1",
        "https://1.2.3",
        "not a url",
    ] {
        assert!(callback_url(input).is_err(), "{input}");
    }
    assert!(callback_url(&format!("https://example.com/{}", "a".repeat(2048))).is_err());
}

#[test]
fn public_addresses_match_node() {
    for (address, public) in [
        ("8.8.8.8", true),
        ("10.1.1.1", false),
        ("100.64.1.1", false),
        ("100.128.0.1", true),
        ("172.32.0.1", true),
        ("192.0.2.5", false),
        ("2001:4860::8888", true),
        ("2001:db8::1", false),
        ("2002::1", false),
        ("3fff::1", false),
        ("fe80::1", false),
        ("::1", false),
        ("::ffff:8.8.8.8", false),
        ("2600::1", true),
        ("not-ip", false),
    ] {
        assert_eq!(public_address(address), public, "{address}");
    }
}

#[test]
fn delivery_refuses_private_dns_answers_before_connecting() {
    let event = json!({"eventId": "evt", "data": {}});
    for answers in [vec!["10.0.0.1"], vec!["93.184.216.34", "127.0.0.1"], vec![]] {
        let resolve = |_: &str| {
            Ok(answers
                .iter()
                .map(|a| a.parse::<IpAddr>().unwrap())
                .collect())
        };
        let error = post_webhook_with(&subscription(), &event, &resolve).unwrap_err();
        assert_eq!(error.to_string(), "Callback connection failed");
    }
    let resolve =
        |_: &str| -> std::io::Result<Vec<IpAddr>> { Err(std::io::Error::other("dns down")) };
    assert!(post_webhook_with(&subscription(), &event, &resolve).is_err());
    let big = json!({"eventId": "evt", "data": "x".repeat(262_145)});
    let never =
        |_: &str| -> std::io::Result<Vec<IpAddr>> { panic!("resolved an oversized payload") };
    assert_eq!(
        post_webhook_with(&subscription(), &big, &never)
            .unwrap_err()
            .to_string(),
        "Event payload too large"
    );
    let mut bad = subscription();
    bad.callback_url = "https://localhost/".into();
    assert!(post_webhook_with(&bad, &event, &never).is_err());
}
