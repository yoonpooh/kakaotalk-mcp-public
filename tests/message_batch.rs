//! Port of kakaotalk-mcp tests/message-batch.mjs.
mod common;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::{Result, bail};
use common::*;
use kakaotalk_mcp::Events;
use kakaotalk_mcp::message_batch::{QUIET_MS, batch_data};
use serde_json::{Value, json};

fn message(log: u64, text: &str, sender: &str, room: &str, plain: bool) -> (u64, Value) {
    (
        log,
        json!({"message_id": format!("{log}:0"), "room_id": room, "room_name": "synthetic", "sender_id": sender, "text": text, "type_code": 1, "batch_context": {"plain_text": plain}}),
    )
}

fn work(log: u64) -> (u64, Value) {
    message(log, "업무 자료를 보내 주세요", "2", "10:0", true)
}

fn batch_request(args: Value) -> Value {
    request("message.batch", args)
}

fn folder_a() -> Value {
    batch_request(json!({"folder_id": "a"}))
}

struct Scenario<'a> {
    dir: &'a Path,
    hook: Hook,
    account: RefCell<String>,
    rows: RefCell<Vec<(u64, Value)>>,
    failed: RefCell<HashSet<String>>,
    replace_on_poll: Cell<bool>,
}

fn call(s: &Scenario, name: &str, args: &Value) -> Result<Value> {
    let account = s.account.borrow().clone();
    Ok(match name {
        "kakao_status" => json!({"account": {"userId": account}}),
        "kakao_read_messages" => json!({"messages": []}),
        "kakao_list_chats" => {
            let folder = args["folder_id"].as_str().unwrap();
            if s.failed.borrow().contains(folder) {
                bail!("Folder unavailable");
            }
            json!({"chats": [{"room_id": if folder == "a" { "10:0" } else { "20:0" }}], "next_offset": null})
        }
        "kakao_poll_events" => {
            let Some(cursor) = args.get("cursor").and_then(Value::as_str) else {
                let top = s.rows.borrow().last().map_or(100, |(log, _)| *log);
                return Ok(
                    json!({"account_id": account, "cursor": top.to_string(), "messages": []}),
                );
            };
            if s.replace_on_poll.replace(false) {
                // Another connection replaces the lifetime while this poll is in flight.
                let mut other = s.hook.open(s.dir);
                let mut inner = |name: &str, args: Value| call(s, name, &args);
                other.rpc("events/unsubscribe", folder_a(), &mut inner)?;
                other.rpc("events/subscribe", folder_a(), &mut inner)?;
            }
            let from: u64 = cursor.parse()?;
            let page: Vec<(u64, Value)> = s
                .rows
                .borrow()
                .iter()
                .filter(|(log, _)| *log > from)
                .take(200)
                .cloned()
                .collect();
            let next = page
                .last()
                .map_or(cursor.to_owned(), |(log, _)| log.to_string());
            json!({"account_id": account, "cursor": next, "has_more": page.len() == 200, "messages": page.into_iter().map(|(_, m)| m).collect::<Vec<_>>()})
        }
        _ => bail!("Unexpected operation"),
    })
}

fn scenario(
    test: impl FnOnce(&Scenario, &mut Events, &dyn Fn(&Scenario, &mut Events) -> Result<()>),
) {
    let dir = tempfile::tempdir().unwrap();
    let s = Scenario {
        dir: dir.path(),
        hook: Hook::with_clock(1_800_000_000_000),
        account: RefCell::new("1".into()),
        rows: RefCell::new(vec![]),
        failed: RefCell::new(HashSet::new()),
        replace_on_poll: Cell::new(false),
    };
    let mut service = s.hook.open(dir.path());
    let tick = |s: &Scenario, service: &mut Events| {
        service.tick(&mut |name: &str, args: Value| call(s, name, &args))
    };
    test(&s, &mut service, &tick);
}

fn rpc(s: &Scenario, service: &mut Events, method: &str, params: Value) -> Result<Value> {
    service.rpc(method, params, &mut |name: &str, args: Value| {
        call(s, name, &args)
    })
}

fn add(s: &Scenario, row: (u64, Value)) {
    s.rows.borrow_mut().push(row);
}

#[test]
fn batch_data_applies_sym_short_chatter_policy() {
    for text in [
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
    ] {
        assert_eq!(
            batch_data("1", &[message(101, text, "2", "10:0", true).1]),
            None,
            "{text}"
        );
        assert_eq!(
            batch_data(
                "1",
                &[
                    message(101, "본인 업무 설명", "1", "10:0", true).1,
                    message(102, text, "2", "10:0", true).1
                ]
            ),
            None,
            "{text}"
        );
    }
    for text in [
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
            batch_data("1", &[message(101, text, "2", "10:0", true).1]).is_some(),
            "{text}"
        );
    }
    assert!(
        batch_data("1", &[message(101, "네", "2", "10:0", false).1]).is_some(),
        "unknown metadata retained"
    );
    assert_eq!(
        batch_data("1", &[message(101, "본인 내용", "1", "10:0", true).1]),
        None
    );
    let cleaned = batch_data(
        "1",
        &[
            work(101).1,
            message(102, "[AI발신]\nprivate own AI", "1", "10:0", true).1,
            message(103, "[AI발신]\n다른 사람 내용", "2", "10:0", true).1,
        ],
    )
    .unwrap();
    assert_eq!(cleaned["message_ids"], json!(["101:0", "103:0"]));
    assert_eq!(cleaned["from_ai_count"], 1);
    assert!(!cleaned.to_string().contains("private own AI"));
    assert!(
        cleaned["messages"][0].get("type_code").is_none()
            && cleaned["messages"][0].get("batch_context").is_none()
    );
    assert_eq!(cleaned["quiet_ms"], QUIET_MS);
}

#[test]
fn rooms_and_companies_seal_independently_after_five_quiet_minutes() {
    scenario(|s, service, tick| {
        let immediate = id(&rpc(
            s,
            service,
            "events/subscribe",
            request("message.created", json!({"room_id": "10:0"})),
        )
        .unwrap());
        let a = id(&rpc(s, service, "events/subscribe", folder_a()).unwrap());
        let b = id(&rpc(
            s,
            service,
            "events/subscribe",
            batch_request(json!({"folder_id": "b"})),
        )
        .unwrap());
        assert!(
            rpc(
                s,
                service,
                "events/subscribe",
                batch_request(json!({"include_own": false}))
            )
            .is_err()
        );
        add(s, work(101));
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        assert_eq!(s.hook.sent()[0].0, immediate);
        s.hook.advance(120_000);
        add(s, message(102, "다른 업체 업무", "2", "20:0", true));
        tick(s, service).unwrap();
        s.hook.advance(179_999);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1, "nothing sends at 299999ms");
        s.hook.advance(1);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 2);
        assert_eq!(s.hook.sent()[1].0, a);
        s.hook.advance(119_999);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 2);
        s.hook.advance(1);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 3);
        assert_eq!(s.hook.sent()[2].0, b);
        assert!(
            s.hook.sent()[1..]
                .iter()
                .all(|(_, e)| e["name"] == "message.batch" && e["data"]["quiet_ms"] == QUIET_MS)
        );
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 3);
    });
}

#[test]
fn own_and_own_ai_messages_extend_the_timer_and_renewal_keeps_the_deadline() {
    scenario(|s, service, tick| {
        let sub = id(&rpc(s, service, "events/subscribe", folder_a()).unwrap());
        add(s, work(101));
        tick(s, service).unwrap();
        s.hook.advance(240_000);
        add(s, message(102, "본인 일반 답변", "1", "10:0", true));
        tick(s, service).unwrap();
        s.hook.advance(240_000);
        add(
            s,
            message(103, "[AI발신]\nprivate own AI", "1", "10:0", true),
        );
        tick(s, service).unwrap();
        let db = db(s.dir);
        let before = count(&db, "SELECT last_observed FROM message_batches", []);
        *service = s.hook.open(s.dir);
        rpc(s, service, "events/subscribe", folder_a()).unwrap();
        assert_eq!(
            count(&db, "SELECT last_observed FROM message_batches", []),
            before,
            "renewal keeps quiet deadline"
        );
        s.hook.advance(299_999);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 0);
        s.hook.advance(1);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        assert_eq!(s.hook.sent()[0].0, sub);
        assert_eq!(
            s.hook.sent()[0].1["data"]["message_ids"],
            json!(["101:0", "102:0"])
        );
        assert!(!format!("{:?}", s.hook.sent()).contains("private own AI"));
    });
}

#[test]
fn ongoing_conversation_has_no_maximum_wait() {
    scenario(|s, service, tick| {
        rpc(s, service, "events/subscribe", folder_a()).unwrap();
        add(s, work(101));
        tick(s, service).unwrap();
        for i in 102..120 {
            s.hook.advance(240_000);
            add(s, message(i, "계속되는 업무 대화", "2", "10:0", true));
            tick(s, service).unwrap();
        }
        assert_eq!(
            s.hook.sent().len(),
            0,
            "ongoing conversation has no maximum wait"
        );
        s.hook.advance(QUIET_MS);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        assert_eq!(s.hook.sent()[0].1["data"]["count"], 19);
    });
}

#[test]
fn no_sealing_before_catching_up_past_worker_pages() {
    scenario(|s, service, tick| {
        rpc(s, service, "events/subscribe", folder_a()).unwrap();
        add(s, work(101));
        tick(s, service).unwrap();
        s.hook.advance(QUIET_MS);
        for i in 102..=502 {
            add(s, message(i, "미처 읽지 못한 업무 내용", "2", "10:0", true));
        }
        for _ in 0..3 {
            tick(s, service).unwrap();
            assert_eq!(
                s.hook.sent().len(),
                0,
                "no sealing before catching up through >200 messages"
            );
        }
        s.hook.advance(QUIET_MS);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        assert_eq!(s.hook.sent()[0].1["data"]["count"], 402);
    });
}

#[test]
fn folder_failure_restart_seal_and_retry_keep_identity() {
    scenario(|s, service, tick| {
        let a = id(&rpc(s, service, "events/subscribe", folder_a()).unwrap());
        let b = id(&rpc(
            s,
            service,
            "events/subscribe",
            batch_request(json!({"folder_id": "b"})),
        )
        .unwrap());
        add(s, work(101));
        add(s, message(102, "업체B 업무", "2", "20:0", true));
        tick(s, service).unwrap();
        s.failed.borrow_mut().insert("a".into());
        s.hook.advance(QUIET_MS);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        assert_eq!(s.hook.sent()[0].0, b);
        add(s, message(103, "업체A 추가 내용", "2", "10:0", true));
        *service = s.hook.open(s.dir);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        s.failed.borrow_mut().remove("a");
        tick(s, service).unwrap();
        assert_eq!(
            s.hook.sent().len(),
            1,
            "recovery first observes missing messages and restarts quiet wait"
        );
        s.hook.advance(QUIET_MS);
        s.hook.fail.store(true, Ordering::SeqCst);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        let db = db(s.dir);
        let job = text(
            &db,
            "SELECT id FROM deliveries WHERE subscription_id=? AND delivered=0",
            [&a],
        )
        .unwrap();
        assert_eq!(
            count(&db, "SELECT count(*) FROM message_batches", []),
            0,
            "seal persisted before attempted delivery"
        );
        *service = s.hook.open(s.dir);
        s.hook.fail.store(false, Ordering::SeqCst);
        s.hook.advance(6000);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 2);
        assert_eq!(
            s.hook.sent()[1].1["eventId"],
            job,
            "retry identity preserved"
        );
        assert_eq!(
            s.hook.sent()[1].1["data"]["message_ids"],
            json!(["101:0", "103:0"])
        );
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 2);
    });
}

#[test]
fn failed_enqueue_and_failed_seal_roll_back_together() {
    scenario(|s, service, tick| {
        let sub = id(&rpc(s, service, "events/subscribe", folder_a()).unwrap());
        add(s, work(101));
        let db = db(s.dir);
        db.execute_batch("CREATE TRIGGER abort_progress BEFORE UPDATE OF scan_cursor ON subscriptions BEGIN SELECT RAISE(ABORT,'synthetic failure'); END").unwrap();
        assert!(
            tick(s, service)
                .unwrap_err()
                .to_string()
                .contains("synthetic failure")
        );
        assert_eq!(
            text(
                &db,
                "SELECT scan_cursor FROM subscriptions WHERE id=?",
                [&sub]
            )
            .unwrap(),
            "100"
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM message_batches", []),
            0,
            "failed enqueue rolls back buffer and progress together"
        );
        db.execute_batch("DROP TRIGGER abort_progress").unwrap();
        tick(s, service).unwrap();
        s.hook.advance(QUIET_MS);
        db.execute_batch("CREATE TRIGGER abort_seal BEFORE INSERT ON deliveries BEGIN SELECT RAISE(ABORT,'synthetic seal failure'); END").unwrap();
        assert!(
            tick(s, service)
                .unwrap_err()
                .to_string()
                .contains("synthetic seal failure")
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM message_batches", []),
            1,
            "failed seal keeps durable buffer"
        );
        assert_eq!(count(&db, "SELECT count(*) FROM deliveries", []), 0);
        db.execute_batch("DROP TRIGGER abort_seal").unwrap();
        *service = s.hook.open(s.dir);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 1);
    });
}

#[test]
fn in_flight_old_lifetime_cannot_revive_a_replaced_buffer() {
    scenario(|s, service, tick| {
        rpc(s, service, "events/subscribe", folder_a()).unwrap();
        add(s, work(101));
        tick(s, service).unwrap();
        add(s, work(102));
        s.replace_on_poll.set(true);
        tick(s, service).unwrap();
        assert_eq!(
            count(&db(s.dir), "SELECT count(*) FROM message_batches", []),
            0,
            "in-flight old lifetime cannot revive a replaced buffer"
        );
        s.hook.advance(QUIET_MS);
        tick(s, service).unwrap();
        assert_eq!(s.hook.sent().len(), 0);
    });
}

#[test]
fn suppressed_unsubscribed_and_switched_batches_never_send() {
    for variant in [
        "own",
        "short",
        "ownAI",
        "system",
        "unsubscribe",
        "account",
        "empty",
    ] {
        scenario(|s, service, tick| {
            rpc(s, service, "events/subscribe", folder_a()).unwrap();
            let text = match variant {
                "short" => "네",
                "ownAI" => "[AI발신]\n완료",
                _ => "업무 내용",
            };
            let sender = if matches!(variant, "own" | "ownAI") {
                "1"
            } else {
                "2"
            };
            let (log, mut m) = message(101, text, sender, "10:0", true);
            if variant == "system" {
                m["sender_id"] = json!("0");
                m["type_code"] = json!(0);
            }
            add(s, (log, m));
            tick(s, service).unwrap();
            match variant {
                "unsubscribe" => {
                    rpc(s, service, "events/unsubscribe", folder_a()).unwrap();
                }
                "account" => *s.account.borrow_mut() = "2".into(),
                "empty" => {
                    s.failed.borrow_mut().insert("a".into());
                    tick(s, service).unwrap();
                    rpc(s, service, "events/unsubscribe", folder_a()).unwrap();
                }
                _ => {}
            }
            s.hook.advance(QUIET_MS);
            tick(s, service).unwrap();
            assert_eq!(s.hook.sent().len(), 0, "{variant}");
        });
    }
}
