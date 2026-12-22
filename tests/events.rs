//! Port of kakaotalk-mcp tests/events.mjs.
mod common;

use std::cell::RefCell;

use anyhow::Result;
use common::*;
use serde_json::{Value, json};

struct Worker {
    account: String,
    cursor: String,
    messages: Vec<Value>,
}

impl Worker {
    fn call(&self, name: &str, args: &Value) -> Result<Value> {
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": self.account}}),
            "kakao_poll_events" => {
                let polled = args
                    .get("cursor")
                    .is_some_and(|c| c.as_str().is_some_and(|c| !c.is_empty()));
                json!({"account_id": self.account, "cursor": self.cursor, "messages": if polled { self.messages.clone() } else { vec![] }})
            }
            _ => json!({"messages": []}),
        })
    }
}

#[test]
fn filters_baseline_dedupe_delivery_account_isolation_and_callback_validation() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let mut service = hook.open(dir.path());
    let worker = RefCell::new(Worker {
        account: "1".into(),
        cursor: "100".into(),
        messages: vec![],
    });
    let mut run = |name: &str, args: Value| worker.borrow().call(name, &args);
    let params = request("message.created", json!({"room_id": "10:0"}));

    let sub = service
        .rpc("events/subscribe", params.clone(), &mut run)
        .unwrap();
    assert!(id(&sub).starts_with("sub_"));
    // Same ID the Node service derives for this account, filter and URL.
    assert_eq!(
        id(&sub),
        "sub_35d11e1d0e7f5628c9644968bf8c820a25ef4f6b245d40ea66b7eb6ece1e43d4"
    );
    {
        let mut w = worker.borrow_mut();
        w.messages = vec![
            json!({"message_id": "101:1", "room_id": "10:0", "sender_id": "2", "text": "synthetic", "sent_at": "2026-12-21T00:00:00.000Z"}),
            json!({"message_id": "102:1", "room_id": "10:0", "sender_id": "1", "text": "own"}),
            json!({"message_id": "103:1", "room_id": "11:0", "sender_id": "2", "text": "other room"}),
            json!({"message_id": "99:1", "room_id": "10:0", "sender_id": "2", "text": "old"}),
        ];
        w.cursor = "103".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 1);
    assert_eq!(hook.sent()[0].1["data"]["text"], "synthetic");
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 1);
    let recent = service.recent(json!({}), &mut run).unwrap();
    assert_eq!(recent["events"].as_array().unwrap().len(), 1);
    assert!(!recent.to_string().contains("whsec_"));

    worker.borrow_mut().account = "2".into();
    assert_eq!(
        service.recent(json!({}), &mut run).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 1);
    let mut local = params.clone();
    local["delivery"]["url"] = json!("http://localhost/");
    assert!(service.rpc("events/subscribe", local, &mut run).is_err());
}

#[test]
fn recent_pages_with_cursor_and_rejects_foreign_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::with_clock(1_800_000_000_000);
    let mut service = hook.open(dir.path());
    let worker = RefCell::new(Worker {
        account: "1".into(),
        cursor: "100".into(),
        messages: vec![],
    });
    let mut run = |name: &str, args: Value| worker.borrow().call(name, &args);
    service
        .rpc(
            "events/subscribe",
            request("message.created", json!({})),
            &mut run,
        )
        .unwrap();
    {
        let mut w = worker.borrow_mut();
        w.messages = (101..106).map(|i| json!({"message_id": format!("{i}:0"), "room_id": "10:0", "sender_id": "2", "text": "synthetic"})).collect();
        w.cursor = "105".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 5);
    // Every delivery shares one timestamp, so pages order by id inside it.
    let first = service.recent(json!({"limit": 2}), &mut run).unwrap();
    assert_eq!(first["has_more"], true);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    assert!(cursor.starts_with(&format!(
        "1.{}.{}.",
        1_800_000_000_000_i64 - 86_400_000,
        1_800_000_000_000_i64
    )));
    let mut seen: Vec<String> = first["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["eventId"].as_str().unwrap().to_owned())
        .collect();
    let mut next = Some(cursor);
    while let Some(before) = next {
        let page = service
            .recent(json!({"limit": 2, "before": before}), &mut run)
            .unwrap();
        seen.extend(
            page["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["eventId"].as_str().unwrap().to_owned()),
        );
        next = page["next_cursor"].as_str().map(str::to_owned);
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.reverse();
    assert_eq!(seen, sorted);
    assert_eq!(seen.len(), 5);
    let page = service.recent(json!({"limit": 2}), &mut run).unwrap();
    let before = page["next_cursor"].as_str().unwrap();
    assert!(
        service
            .recent(
                json!({"before": before, "since": "2020-01-01T00:00:00Z"}),
                &mut run
            )
            .is_err()
    );
    worker.borrow_mut().account = "2".into();
    assert!(service.recent(json!({"before": before}), &mut run).is_err());
    for bad in [
        json!({"limit": 0}),
        json!({"limit": 101}),
        json!({"limit": 1.5}),
        json!({"since": "yesterday"}),
        json!({"before": "x"}),
    ] {
        assert!(service.recent(bad, &mut run).is_err());
    }
}

#[test]
fn list_and_unknown_methods() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let mut service = hook.open(dir.path());
    let worker = RefCell::new(Worker {
        account: "1".into(),
        cursor: "100".into(),
        messages: vec![],
    });
    let mut run = |name: &str, args: Value| worker.borrow().call(name, &args);
    let list = service.rpc("events/list", json!({}), &mut run).unwrap();
    let names: Vec<&str> = list["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["message.created", "message.batch"]);
    assert!(list["events"][0]["inputSchema"]["properties"]["exclude_room_ids"].is_object());
    assert!(list["events"][0]["inputSchema"]["properties"]["folder_id"].is_object());
    assert_eq!(
        list["events"][1]["payloadSchema"]["properties"]["quiet_ms"]["const"],
        300_000
    );
    assert!(service.rpc("events/other", json!({}), &mut run).is_err());
    assert_eq!(
        kakaotalk_mcp::recent_input_schema()["properties"]["limit"]["maximum"],
        100
    );
}
