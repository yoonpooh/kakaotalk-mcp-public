//! Continues a store the Node service wrote. Run through scripts/compat_node.sh, which prepares
//! KT_EVENTS_COMPAT_DIR with synthetic data from kakaotalk-mcp edcc693 and checks the handoff back.
mod common;

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use anyhow::{Result, bail};
use common::*;
use serde_json::{Value, json};

#[test]
#[ignore = "needs a store prepared by scripts/compat_node.sh"]
fn continues_a_store_written_by_node() {
    let dir = PathBuf::from(std::env::var("KT_EVENTS_COMPAT_DIR").unwrap());
    let node: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("node.json")).unwrap()).unwrap();
    let start = node["now"].as_i64().unwrap();
    let hook = Hook::with_clock(start + 300_000 + 6000);
    let rows: Vec<Value> = node["messages"].as_array().unwrap().clone();
    let polls = RefCell::new(Vec::<Value>::new());
    let mut run = |name: &str, args: Value| -> Result<Value> {
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": "1"}}),
            "kakao_read_messages" => json!({"messages": []}),
            "kakao_list_chats" => json!({"chats": [{"room_id": "10:0"}], "next_offset": null}),
            "kakao_poll_events" => {
                polls.borrow_mut().push(args["cursor"].clone());
                json!({"account_id": "1", "cursor": "103", "has_more": false, "messages": if args.get("cursor").is_some() { rows.clone() } else { vec![] }})
            }
            _ => bail!("Unexpected operation"),
        })
    };
    let mut service = hook.open(&dir);
    let db = db(&dir);
    let generation = |id: &str| text(&db, "SELECT generation FROM subscriptions WHERE id=?", [id]);
    let before: Vec<Option<String>> = ["created", "batch"]
        .iter()
        .map(|k| generation(node["ids"][k].as_str().unwrap()))
        .collect();
    let created = service
        .rpc(
            "events/subscribe",
            request("message.created", json!({"room_id": "10:0"})),
            &mut run,
        )
        .unwrap();
    let batch = service
        .rpc(
            "events/subscribe",
            request("message.batch", json!({"folder_id": "a"})),
            &mut run,
        )
        .unwrap();
    assert_eq!(
        created["id"], node["ids"]["created"],
        "same subscription ID as Node"
    );
    assert_eq!(batch["id"], node["ids"]["batch"]);
    let after: Vec<Option<String>> = ["created", "batch"]
        .iter()
        .map(|k| generation(node["ids"][k].as_str().unwrap()))
        .collect();
    assert_eq!(before, after, "renewal keeps the Node lifetime");
    let recent = service.recent(json!({}), &mut run).unwrap();
    let ids: Vec<&Value> = recent["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["eventId"])
        .collect();
    assert_eq!(
        ids,
        node["delivered"]
            .as_array()
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        "Node deliveries are readable history"
    );
    service.tick(&mut run).unwrap();
    let sent = hook.sent();
    let names: Vec<(&str, &str)> = sent
        .iter()
        .map(|(_, e)| (e["name"].as_str().unwrap(), e["eventId"].as_str().unwrap()))
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(
        names[0],
        ("message.created", node["pending"].as_str().unwrap()),
        "Node retry keeps its identity"
    );
    assert_eq!(names[1].0, "message.batch");
    assert_eq!(
        sent[1].1["data"]["message_ids"],
        json!(["101:0", "102:0"]),
        "Node buffer sealed"
    );
    assert!(
        polls.borrow().iter().any(|cursor| cursor == "103"),
        "scan resumes from the Node cursor"
    );
    fs::write(dir.join("rust.json"), json!({"sent": sent.iter().map(|(_, e)| e["eventId"].clone()).collect::<Vec<_>>(), "now": start + 306_000}).to_string()).unwrap();
}
