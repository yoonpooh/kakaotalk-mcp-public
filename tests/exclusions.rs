//! Ports of kakaotalk-mcp tests/event-exclusions.mjs, tests/local-exclusions.mjs and tests/event-cursor-migration.mjs.
mod common;

use std::cell::RefCell;
use std::fs;
use std::path::Path;

use anyhow::Result;
use common::*;
use kakaotalk_mcp::read_local_exclusions;
use rusqlite::params;
use serde_json::{Value, json};

const EXCLUDED: [&str; 4] = ["101:201", "102:202", "103:203", "104:204"];
const LEGACY_ID: &str = "sub_3cfb6440511858820d323689734028411d4ea883d5144fe9c81dcce6e9d5e48f";

struct Worker {
    cursor: String,
    messages: Vec<Value>,
    change_during_read: bool,
}

fn make(id: u32, room: &str, sender: &str) -> Value {
    json!({"message_id": format!("{id}:1"), "room_id": room, "sender_id": sender, "text": "synthetic"})
}

fn run_with<'a>(
    worker: &'a RefCell<Worker>,
    dir: &'a Path,
) -> impl FnMut(&str, Value) -> Result<Value> + 'a {
    move |name, args| {
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": "1"}}),
            "kakao_poll_events" => {
                let w = worker.borrow();
                let polled = args
                    .get("cursor")
                    .and_then(Value::as_str)
                    .is_some_and(|c| !c.is_empty());
                json!({"account_id": "1", "cursor": w.cursor, "messages": if polled { w.messages.clone() } else { vec![] }})
            }
            _ => {
                if name == "kakao_read_messages" && worker.borrow().change_during_read {
                    save(dir);
                    worker.borrow_mut().change_during_read = false;
                }
                json!({"messages": []})
            }
        })
    }
}

fn save(dir: &Path) {
    fs::write(
        dir.join("event-exclusions.json"),
        json!({"exclude_room_ids": EXCLUDED}).to_string(),
    )
    .unwrap();
}

fn sent_by(hook: &Hook, sub: &str, field: &str) -> Vec<String> {
    hook.sent()
        .iter()
        .filter(|(id, _)| id == sub)
        .map(|(_, e)| e["data"][field].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn subscription_exclusions_keep_legacy_ids_and_filter_before_and_after_queueing() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let worker = RefCell::new(Worker {
        cursor: "100".into(),
        messages: vec![],
        change_during_read: false,
    });
    let mut run = run_with(&worker, dir.path());
    // Start with the exact legacy schema and a real legacy subscription ID.
    let db = db(dir.path());
    db.execute_batch("CREATE TABLE subscriptions (id TEXT PRIMARY KEY, account TEXT, room TEXT, own INTEGER, callback_url TEXT, secret TEXT, expires INTEGER, baseline TEXT)").unwrap();
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 86_400_000;
    db.execute(
        "INSERT INTO subscriptions VALUES(?,?,?,?,?,?,?,?)",
        params![
            LEGACY_ID,
            "1",
            None::<String>,
            0,
            URL,
            secret(),
            expires,
            "100"
        ],
    )
    .unwrap();
    let mut service = hook.open(dir.path());
    assert_eq!(
        text(
            &db,
            "SELECT excluded_rooms FROM subscriptions WHERE id=?",
            [LEGACY_ID]
        )
        .unwrap(),
        "[]"
    );
    let params = request("message.created", json!({}));
    assert_eq!(
        id(&service
            .rpc("events/subscribe", params.clone(), &mut run)
            .unwrap()),
        LEGACY_ID
    );
    let mut bare = params.clone();
    bare.as_object_mut().unwrap().remove("arguments");
    assert_eq!(
        id(&service.rpc("events/subscribe", bare, &mut run).unwrap()),
        LEGACY_ID
    );
    assert_eq!(
        id(&service
            .rpc(
                "events/subscribe",
                request("message.created", json!({"exclude_room_ids": []})),
                &mut run
            )
            .unwrap()),
        LEGACY_ID
    );
    for list in [
        json!([123]),
        json!(["invalid"]),
        json!(["101"]),
        json!(vec!["10:0"; 1001]),
    ] {
        assert!(
            service
                .rpc(
                    "events/subscribe",
                    request("message.created", json!({"exclude_room_ids": list})),
                    &mut run
                )
                .is_err()
        );
    }
    let filtered = request("message.created", json!({"exclude_room_ids": EXCLUDED}));
    let sub = id(&service
        .rpc("events/subscribe", filtered.clone(), &mut run)
        .unwrap());
    assert_ne!(sub, LEGACY_ID);
    let mut reordered: Vec<&str> = EXCLUDED.iter().rev().copied().collect();
    reordered.push(EXCLUDED[0]);
    assert_eq!(
        id(&service
            .rpc(
                "events/subscribe",
                request("message.created", json!({"exclude_room_ids": reordered})),
                &mut run
            )
            .unwrap()),
        sub
    );
    assert_eq!(count(&db, "SELECT count(*) FROM subscriptions", []), 2);

    {
        let mut w = worker.borrow_mut();
        w.messages = EXCLUDED
            .iter()
            .enumerate()
            .map(|(i, r)| make(101 + i as u32, r, "2"))
            .collect();
        w.messages
            .extend([make(105, "10:0", "2"), make(106, "10:0", "1")]);
        w.cursor = "106".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(hook.count(LEGACY_ID), 5, "other subscription preserved");
    assert_eq!(sent_by(&hook, &sub, "room_id"), ["10:0"]);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM deliveries WHERE subscription_id=?",
            [&sub]
        ),
        1,
        "exclusions never queued"
    );
    // An old/retry job must also be suppressed before posting.
    db.execute(
        "INSERT INTO deliveries(id,subscription_id,account,payload,next) VALUES(?,?,?,?,?)",
        params![
            "retry",
            sub,
            "1",
            json!({"data": make(107, EXCLUDED[0], "2")}).to_string(),
            0
        ],
    )
    .unwrap();
    worker.borrow_mut().messages.clear();
    service.tick(&mut run).unwrap();
    assert_eq!(
        count(&db, "SELECT count(*) FROM deliveries WHERE id='retry'", []),
        0
    );

    // Restart keeps the list; room inclusion intersects, exclusion wins; own inclusion still works.
    drop(service);
    let mut service = hook.open(dir.path());
    let own = id(&service
        .rpc(
            "events/subscribe",
            request(
                "message.created",
                json!({"exclude_room_ids": EXCLUDED, "room_id": "10:0", "include_own": true}),
            ),
            &mut run,
        )
        .unwrap());
    let overlap = id(&service
        .rpc(
            "events/subscribe",
            request(
                "message.created",
                json!({"exclude_room_ids": EXCLUDED, "room_id": EXCLUDED[0], "include_own": true}),
            ),
            &mut run,
        )
        .unwrap());
    hook.clear();
    {
        let mut w = worker.borrow_mut();
        w.messages = vec![
            make(107, "10:0", "1"),
            make(108, "11:0", "2"),
            make(109, EXCLUDED[0], "1"),
            make(110, "10:0", "2"),
        ];
        w.cursor = "110".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(sent_by(&hook, &own, "message_id"), ["107:1", "110:1"]);
    assert_eq!(hook.count(&overlap), 0);
    assert_eq!(sent_by(&hook, &sub, "message_id"), ["108:1", "110:1"]);
    let before = hook.sent().len();
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), before);
    let reversed: Vec<&str> = EXCLUDED.iter().rev().copied().collect();
    service
        .rpc(
            "events/unsubscribe",
            request("message.created", json!({"exclude_room_ids": reversed})),
            &mut run,
        )
        .unwrap();
    assert_eq!(
        count(&db, "SELECT count(*) FROM subscriptions WHERE id=?", [&sub]),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM subscriptions WHERE id=?",
            [LEGACY_ID]
        ),
        1
    );
}

#[test]
fn local_exclusions_apply_before_queueing_on_retry_and_during_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let worker = RefCell::new(Worker {
        cursor: "100".into(),
        messages: vec![],
        change_during_read: false,
    });
    let mut run = run_with(&worker, dir.path());
    assert!(read_local_exclusions(dir.path()).unwrap().is_empty());
    save(dir.path());
    assert_eq!(read_local_exclusions(dir.path()).unwrap(), EXCLUDED);
    let mut service = hook.open(dir.path());
    let one = id(&service
        .rpc(
            "events/subscribe",
            request("message.created", json!({"include_own": true})),
            &mut run,
        )
        .unwrap());
    let two = id(&service
        .rpc(
            "events/subscribe",
            request("message.created", json!({"room_id": "10:0"})),
            &mut run,
        )
        .unwrap());
    let db = db(dir.path());
    let snapshot = |db: &rusqlite::Connection| -> Vec<(String, Option<String>, i64, String)> {
        db.prepare("SELECT id,room,own,excluded_rooms FROM subscriptions ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = snapshot(&db);
    {
        let mut w = worker.borrow_mut();
        w.messages = EXCLUDED
            .iter()
            .enumerate()
            .map(|(i, r)| make(101 + i as u32, r, "2"))
            .collect();
        w.messages.extend([
            make(105, "10:0", "2"),
            make(106, "10:0", "1"),
            make(107, "11:0", "2"),
        ]);
        w.cursor = "107".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(sent_by(&hook, &one, "room_id"), ["10:0", "10:0", "11:0"]);
    assert_eq!(hook.count(&two), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM deliveries", []), 4);
    // Previously queued retry jobs are dropped without invoking the webhook.
    for (i, room) in EXCLUDED.iter().enumerate() {
        db.execute("INSERT INTO deliveries(id,subscription_id,account,payload,attempts,next) VALUES(?,?,?,?,?,?)", params![format!("retry{i}"), one, "1", json!({"data": make(108 + i as u32, room, "2")}).to_string(), 2, 0]).unwrap();
    }
    let sent = hook.sent().len();
    worker.borrow_mut().messages.clear();
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), sent);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM deliveries WHERE id LIKE 'retry%'",
            []
        ),
        0
    );
    assert_eq!(snapshot(&db), before);

    drop(service);
    let mut service = hook.open(dir.path());
    {
        let mut w = worker.borrow_mut();
        w.messages = vec![make(112, EXCLUDED[0], "2"), make(113, "10:0", "2")];
        w.cursor = "113".into();
    }
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), sent + 2);
    // Atomic config changes take effect even during a single delivery attempt.
    fs::write(
        dir.path().join("event-exclusions.json"),
        r#"{"exclude_room_ids":[]}"#,
    )
    .unwrap();
    {
        let mut w = worker.borrow_mut();
        w.messages = vec![make(114, EXCLUDED[0], "2")];
        w.cursor = "114".into();
        w.change_during_read = true;
    }
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), sent + 2);
    // Invalid config cannot silently turn off exclusions or advance the cursor.
    fs::write(dir.path().join("event-exclusions.json"), "{invalid").unwrap();
    {
        let mut w = worker.borrow_mut();
        w.messages = vec![make(115, EXCLUDED[0], "2")];
        w.cursor = "115".into();
    }
    let error = service.tick(&mut run).unwrap_err();
    assert!(error.to_string().contains("Invalid local"), "{error}");
    assert_eq!(text(&db, "SELECT cursor FROM state", []).unwrap(), "114");
    save(dir.path());
    service.tick(&mut run).unwrap();
    assert_eq!(hook.sent().len(), sent + 2);
    for bad in [
        r#"{"exclude_room_ids":["1"]}"#,
        r#"{"exclude_room_ids":[],"x":1}"#,
        r#"{}"#,
        "[]",
    ] {
        fs::write(dir.path().join("event-exclusions.json"), bad).unwrap();
        assert!(read_local_exclusions(dir.path()).is_err(), "{bad}");
    }
}

#[test]
fn legacy_cursor_migration_keeps_progress_and_queued_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::default();
    let db = db(dir.path());
    let data = |log: u32| json!({"message_id": format!("{log}:0"), "room_id": "10:0", "sender_id": "2", "text": "synthetic"});
    let payload = |log: u32| {
        json!({"eventId": format!("existing-{log}"), "name": "message.created", "data": data(log)})
            .to_string()
    };
    db.execute_batch("CREATE TABLE state(id INTEGER PRIMARY KEY,account TEXT,cursor TEXT);
        INSERT INTO state VALUES(1,'1','125');
        CREATE TABLE subscriptions(id TEXT PRIMARY KEY,account TEXT,room TEXT,own INTEGER,callback_url TEXT,secret TEXT,expires INTEGER,baseline TEXT);
        CREATE TABLE deliveries(id TEXT PRIMARY KEY,subscription_id TEXT,account TEXT,payload TEXT,attempts INTEGER DEFAULT 0,next INTEGER,delivered INTEGER DEFAULT 0);").unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.execute(
        "INSERT INTO subscriptions VALUES(?,?,?,?,?,?,?,?)",
        params![
            "legacy",
            "1",
            "10:0",
            0,
            URL,
            secret(),
            now + 86_400_000,
            "100"
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO deliveries VALUES(?,?,?,?,?,?,?)",
        params!["existing-101", "legacy", "1", payload(101), 1, now, 1],
    )
    .unwrap();
    db.execute(
        "INSERT INTO deliveries VALUES(?,?,?,?,?,?,?)",
        params!["existing-124", "legacy", "1", payload(124), 2, 0, 0],
    )
    .unwrap();
    let scans = RefCell::new(Vec::<Value>::new());
    let mut run = |name: &str, args: Value| -> Result<Value> {
        Ok(match name {
            "kakao_status" => json!({"account": {"userId": "1"}}),
            "kakao_read_messages" => json!({"messages": []}),
            "kakao_poll_events" => {
                scans.borrow_mut().push(args["cursor"].clone());
                let behind = args["cursor"].as_str().unwrap().parse::<u32>().unwrap() < 126;
                json!({"account_id": "1", "cursor": "126", "messages": if behind { vec![data(126)] } else { vec![] }})
            }
            _ => anyhow::bail!("Unexpected operation"),
        })
    };
    let mut service = hook.open(dir.path());
    let row: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = db
        .query_row(
            "SELECT scan_cursor,baseline,generation,folder FROM subscriptions WHERE id='legacy'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (Some("125".into()), Some("100".into()), None, None),
        "legacy progress comes from account cursor, never baseline"
    );
    assert_eq!(
        count(
            &db,
            "SELECT attempts FROM deliveries WHERE id='existing-124'",
            []
        ),
        2
    );
    service.tick(&mut run).unwrap();
    assert_eq!(*scans.borrow(), [json!("125")]);
    let sent: Vec<String> = hook
        .sent()
        .iter()
        .map(|(_, e)| e["data"]["message_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["124:0", "126:0"]);
    assert_eq!(
        text(
            &db,
            "SELECT scan_cursor FROM subscriptions WHERE id='legacy'",
            []
        )
        .unwrap(),
        "126"
    );
    drop(service);
    let mut service = hook.open(dir.path());
    service.tick(&mut run).unwrap();
    assert_eq!(*scans.borrow(), [json!("125"), json!("126")]);
    assert_eq!(
        hook.sent().len(),
        2,
        "migration and restart do not replay history or queued delivery"
    );
}
