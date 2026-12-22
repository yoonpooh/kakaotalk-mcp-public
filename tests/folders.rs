//! Ports of kakaotalk-mcp tests/event-folders.mjs and tests/event-isolation.mjs.
mod common;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use anyhow::{Result, bail};
use common::*;
use serde_json::{Value, json};

struct FolderWorker {
    cursor: String,
    messages: Vec<Value>,
    folders: HashMap<String, Vec<String>>,
    fail: bool,
    remove_before_delivery: bool,
}

impl FolderWorker {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": "1"}}),
            "kakao_poll_events" => {
                let polled = args
                    .get("cursor")
                    .and_then(Value::as_str)
                    .is_some_and(|c| !c.is_empty());
                json!({"account_id": "1", "cursor": self.cursor, "messages": if polled { self.messages.clone() } else { vec![] }})
            }
            "kakao_read_messages" => {
                if self.remove_before_delivery {
                    self.folders.insert("company".into(), vec![]);
                    self.remove_before_delivery = false;
                }
                json!({"messages": []})
            }
            "kakao_list_chats" => {
                let folder = args["folder_id"].as_str().unwrap();
                let Some(ids) = self.folders.get(folder).filter(|_| !self.fail) else {
                    bail!("Folder unavailable")
                };
                let offset = args["offset"].as_u64().unwrap() as usize;
                let end = offset + 2;
                let chats: Vec<Value> = ids
                    .iter()
                    .skip(offset)
                    .take(2)
                    .map(|room| json!({"room_id": room}))
                    .collect();
                json!({"chats": chats, "next_offset": if end < ids.len() { json!(end) } else { Value::Null }})
            }
            _ => bail!("Unexpected worker operation"),
        })
    }
}

fn message(id: u32, room: &str, sender: &str) -> Value {
    json!({"message_id": format!("{id}:0"), "room_id": room, "sender_id": sender, "text": "synthetic"})
}

#[test]
fn folder_subscriptions_follow_dynamic_membership_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let worker = RefCell::new(FolderWorker {
        cursor: "100".into(),
        messages: vec![],
        folders: HashMap::from([
            (
                "company".into(),
                vec!["10:0".into(), "11:0".into(), "12:0".into()],
            ),
            ("empty".into(), vec![]),
        ]),
        fail: false,
        remove_before_delivery: false,
    });
    let mut run = |name: &str, args: Value| worker.borrow_mut().call(name, &args);
    let mut service = hook.open(dir.path());
    let db = db(dir.path());
    let params = request("message.created", json!({"folder_id": "company"}));
    macro_rules! poll {
        ($service:expr, [$($m:expr),*]) => {{
            let list: Vec<Value> = vec![$($m),*];
            {
                let mut w = worker.borrow_mut();
                let top = list.iter().map(|m| m["message_id"].as_str().unwrap().split(':').next().unwrap().parse::<u64>().unwrap()).max();
                w.cursor = top.map_or(w.cursor.clone(), |top| w.cursor.parse::<u64>().unwrap().max(top).to_string());
                w.messages = list;
            }
            $service.tick(&mut run).unwrap();
        }};
    }
    assert!(
        kakaotalk_mcp::event_definitions()[0]["inputSchema"]["properties"]["folder_id"].is_object()
    );
    for folder in [
        json!(""),
        Value::Null,
        json!(123),
        json!("x".repeat(201)),
        json!("x\0y"),
    ] {
        assert!(
            service
                .rpc(
                    "events/subscribe",
                    request("message.created", json!({"folder_id": folder})),
                    &mut run
                )
                .is_err()
        );
    }
    assert!(
        service
            .rpc(
                "events/subscribe",
                request("message.created", json!({"folder_id": "missing"})),
                &mut run
            )
            .is_err()
    );
    assert_eq!(hook.verifications.load(Ordering::SeqCst), 0);
    let sub = id(&service
        .rpc("events/subscribe", params.clone(), &mut run)
        .unwrap());
    poll!(
        service,
        [
            message(101, "10:0", "2"),
            message(102, "12:0", "2"),
            message(103, "99:0", "2"),
            message(104, "10:0", "1"),
            message(99, "10:0", "2")
        ]
    );
    assert_eq!(
        hook.sent().len(),
        2,
        "folder pagination, own/default and baseline filtering"
    );
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 2, "duplicate polls");
    let lifetime = |db: &rusqlite::Connection| -> (String, String) {
        db.query_row(
            "SELECT baseline,generation FROM subscriptions WHERE id=?",
            [&sub],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    let baseline = lifetime(&db);
    assert_eq!(
        id(&service
            .rpc("events/subscribe", params.clone(), &mut run)
            .unwrap()),
        sub
    );
    assert_eq!(lifetime(&db), baseline);
    worker
        .borrow_mut()
        .folders
        .insert("company".into(), vec!["20:0".into()]);
    poll!(
        service,
        [message(105, "10:0", "2"), message(106, "20:0", "2")]
    );
    assert_eq!(hook.sent().last().unwrap().1["data"]["room_id"], "20:0");
    assert_eq!(hook.sent().len(), 3, "added and removed rooms");
    let before = text(
        &db,
        "SELECT scan_cursor FROM subscriptions WHERE id=?",
        [&sub],
    );
    {
        let mut w = worker.borrow_mut();
        w.fail = true;
        w.messages = vec![message(107, "20:0", "2")];
        w.cursor = "107".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(
        text(
            &db,
            "SELECT scan_cursor FROM subscriptions WHERE id=?",
            [&sub]
        ),
        before
    );
    assert_eq!(
        hook.sent().len(),
        3,
        "failure never widens scope or advances cursor"
    );
    worker.borrow_mut().fail = false;
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 4, "recovery retains unread batch");
    worker.borrow_mut().folders.remove("company");
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), 4);
    worker.borrow_mut().folders.insert("company".into(), vec![]);
    poll!(service, [message(108, "20:0", "2")]);
    assert_eq!(hook.sent().len(), 4, "empty folder");
    {
        let mut w = worker.borrow_mut();
        w.folders.insert("company".into(), vec!["20:0".into()]);
        w.remove_before_delivery = true;
    }
    poll!(service, [message(109, "20:0", "2")]);
    assert_eq!(hook.sent().len(), 4, "membership rechecked after enqueue");
    worker
        .borrow_mut()
        .folders
        .insert("company".into(), vec!["20:0".into()]);
    hook.fail.store(true, Ordering::SeqCst);
    poll!(service, [message(110, "20:0", "2")]);
    assert_eq!(
        count(&db, "SELECT count(*) FROM deliveries WHERE delivered=0", []),
        1
    );
    drop(service);
    let mut service = hook.open(dir.path());
    worker.borrow_mut().folders.insert("company".into(), vec![]);
    hook.fail.store(false, Ordering::SeqCst);
    db.execute("UPDATE deliveries SET next=0 WHERE delivered=0", [])
        .unwrap();
    poll!(service, []);
    assert_eq!(
        hook.sent().len(),
        4,
        "persisted retry removed after room leaves folder"
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM deliveries WHERE delivered=0", []),
        0
    );
    worker
        .borrow_mut()
        .folders
        .insert("company".into(), vec!["20:0".into()]);
    service
        .rpc("events/unsubscribe", params.clone(), &mut run)
        .unwrap();
    let excluded = request(
        "message.created",
        json!({"folder_id": "company", "room_id": "20:0", "include_own": true, "exclude_room_ids": ["20:0"]}),
    );
    service
        .rpc("events/subscribe", excluded.clone(), &mut run)
        .unwrap();
    poll!(service, [message(111, "20:0", "1")]);
    assert_eq!(hook.sent().len(), 4, "exclusions take precedence");
    service
        .rpc("events/unsubscribe", excluded, &mut run)
        .unwrap();
    let scoped = request(
        "message.created",
        json!({"folder_id": "company", "room_id": "20:0", "include_own": true}),
    );
    service
        .rpc("events/subscribe", scoped.clone(), &mut run)
        .unwrap();
    poll!(
        service,
        [message(112, "20:0", "1"), message(113, "10:0", "2")]
    );
    assert_eq!(hook.sent().len(), 5, "own allowed and room intersection");
    service
        .rpc(
            "events/subscribe",
            request("message.created", json!({"folder_id": "empty"})),
            &mut run,
        )
        .unwrap();
    let company = text(
        &db,
        "SELECT id FROM subscriptions WHERE folder=?",
        ["company"],
    );
    assert_ne!(
        company,
        text(
            &db,
            "SELECT id FROM subscriptions WHERE folder=?",
            ["empty"]
        ),
        "folder identity separated"
    );
    service.rpc("events/unsubscribe", scoped, &mut run).unwrap();
    poll!(service, [message(114, "20:0", "2")]);
    assert_eq!(hook.sent().len(), 5, "unsubscribe exact scoped identity");
}

struct IsolationWorker {
    account: String,
    messages: Vec<(u64, Value)>,
    failed: HashSet<String>,
    after_poll_failure: bool,
    fail_at_delivery: bool,
    polls: Vec<String>,
}

impl IsolationWorker {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        let folders = HashMap::from([("a", "10:0"), ("b", "20:0")]);
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": self.account}}),
            "kakao_read_messages" => json!({"messages": []}),
            "kakao_list_chats" => {
                let folder = args["folder_id"].as_str().unwrap();
                if self.failed.contains(folder) || folder == "a" && self.after_poll_failure {
                    bail!("Folder unavailable");
                }
                json!({"chats": [{"room_id": folders[folder]}], "next_offset": null})
            }
            "kakao_poll_events" => {
                let Some(cursor) = args.get("cursor").and_then(Value::as_str) else {
                    let top = self.messages.last().map_or(100, |(log, _)| *log);
                    return Ok(
                        json!({"account_id": self.account, "cursor": top.to_string(), "messages": []}),
                    );
                };
                self.polls.push(cursor.to_owned());
                let from: u64 = cursor.parse()?;
                let page: Vec<&(u64, Value)> = self
                    .messages
                    .iter()
                    .filter(|(log, _)| *log > from)
                    .take(200)
                    .collect();
                if self.fail_at_delivery {
                    self.after_poll_failure = true;
                }
                let next = page
                    .last()
                    .map_or(cursor.to_owned(), |(log, _)| log.to_string());
                json!({"account_id": self.account, "cursor": next, "messages": page.iter().map(|(_, m)| m.clone()).collect::<Vec<_>>()})
            }
            _ => bail!("Unexpected operation"),
        })
    }

    fn add(&mut self, log: u64, room: &str) {
        self.messages.push((log, json!({"message_id": format!("{log}:0"), "room_id": room, "sender_id": "2", "text": "synthetic"})));
    }
}

#[test]
fn folder_failures_stall_only_their_subscription_and_recover_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let worker = RefCell::new(IsolationWorker {
        account: "1".into(),
        messages: vec![],
        failed: HashSet::new(),
        after_poll_failure: false,
        fail_at_delivery: false,
        polls: vec![],
    });
    let mut run = |name: &str, args: Value| worker.borrow_mut().call(name, &args);
    let params_a = request("message.created", json!({"folder_id": "a"}));
    let params_b = request("message.created", json!({"folder_id": "b"}));
    let params_c = request("message.created", json!({"room_id": "30:0"}));
    let mut service = hook.open(dir.path());
    let db = db(dir.path());
    let progress = |id: &str| {
        text(
            &db,
            "SELECT scan_cursor FROM subscriptions WHERE id=?",
            [id],
        )
        .unwrap()
    };
    let a = id(&service
        .rpc("events/subscribe", params_a.clone(), &mut run)
        .unwrap());
    let b = id(&service.rpc("events/subscribe", params_b, &mut run).unwrap());
    let c = id(&service.rpc("events/subscribe", params_c, &mut run).unwrap());
    worker.borrow_mut().failed.insert("a".into());
    for i in 101..=550 {
        worker
            .borrow_mut()
            .add(i, ["10:0", "20:0", "30:0"][((i - 101) % 3) as usize]);
    }
    for _ in 0..10 {
        service.tick(&mut run).unwrap();
    }
    assert_eq!(progress(&a), "100", "failed folder retains its own cursor");
    assert_eq!(progress(&b), "550");
    assert_eq!(progress(&c), "550");
    assert_eq!(
        (hook.count(&a), hook.count(&b), hook.count(&c)),
        (0, 150, 150)
    );
    assert!(
        hook.sent()
            .iter()
            .all(|(sub, e)| e["data"]["room_id"] == if *sub == b { "20:0" } else { "30:0" }),
        "no cross-company delivery"
    );
    let generation = text(&db, "SELECT generation FROM subscriptions WHERE id=?", [&a]);
    assert_eq!(
        id(&service
            .rpc("events/subscribe", params_a.clone(), &mut run)
            .unwrap()),
        a,
        "renewal allowed during folder outage"
    );
    assert_eq!(progress(&a), "100");
    assert_eq!(
        text(&db, "SELECT generation FROM subscriptions WHERE id=?", [&a]),
        generation
    );
    drop(service);
    let mut service = hook.open(dir.path());
    assert_eq!(progress(&a), "100", "restart preserves stalled cursor");
    {
        let mut w = worker.borrow_mut();
        w.failed.remove("a");
        w.polls.clear();
    }
    for _ in 0..10 {
        service.tick(&mut run).unwrap();
    }
    assert_eq!(progress(&a), "550");
    assert_eq!(
        hook.count(&a),
        150,
        "all cached backlog delivered after recovery"
    );
    assert_eq!(
        (hook.count(&b), hook.count(&c)),
        (150, 150),
        "healthy subscriptions do not replay"
    );
    assert!(
        ["100", "300", "500"]
            .iter()
            .all(|p| worker.borrow().polls.iter().any(|x| x == p)),
        "recovery crosses worker page limit"
    );
    for i in 551..=575 {
        worker.borrow_mut().add(i, "10:0");
    }
    worker.borrow_mut().add(576, "20:0");
    worker.borrow_mut().fail_at_delivery = true;
    service.tick(&mut run).unwrap();
    worker.borrow_mut().fail_at_delivery = false;
    assert_eq!(
        progress(&a),
        "576",
        "enqueue and cursor advance persist together"
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM deliveries WHERE subscription_id=? AND delivered=0",
            [&a]
        ),
        25
    );
    assert_eq!(
        count(
            &db,
            "SELECT sum(attempts) FROM deliveries WHERE subscription_id=? AND delivered=0",
            [&a]
        ),
        0,
        "folder lookup failure does not spend webhook attempts"
    );
    assert_eq!(
        hook.count(&b),
        151,
        "blocked queue larger than global old limit cannot starve healthy delivery"
    );
    for i in 0..10 {
        worker.borrow_mut().add(577 + i, "30:0");
        service.tick(&mut run).unwrap();
    }
    assert_eq!((hook.count(&c), hook.count(&a)), (160, 150));
    assert_eq!(
        count(
            &db,
            "SELECT sum(attempts) FROM deliveries WHERE subscription_id=? AND delivered=0",
            [&a]
        ),
        0,
        "repeated lookup failures preserve retry budget"
    );
    drop(service);
    let mut service = hook.open(dir.path());
    worker.borrow_mut().after_poll_failure = false;
    service.tick(&mut run).unwrap();
    service.tick(&mut run).unwrap();
    assert_eq!(
        hook.count(&a),
        175,
        "queued jobs survive restart and deliver after lookup recovery"
    );
    let unique: HashSet<String> = hook
        .sent()
        .iter()
        .map(|(sub, e)| format!("{sub}{}", e["eventId"]))
        .collect();
    assert_eq!(unique.len(), hook.sent().len(), "no duplicates");
    service
        .rpc("events/unsubscribe", params_a.clone(), &mut run)
        .unwrap();
    assert_eq!(
        id(&service.rpc("events/subscribe", params_a, &mut run).unwrap()),
        a
    );
    assert_eq!(
        progress(&a),
        "586",
        "new lifetime seeds from current cache rather than old failed position"
    );
    service.tick(&mut run).unwrap();
    assert_eq!(hook.count(&a), 175, "new lifetime does not replay history");
    worker.borrow_mut().account = "2".into();
    service.tick(&mut run).unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM subscriptions WHERE account='1'",
            []
        ),
        0,
        "account switch removes old subscriptions"
    );
}
