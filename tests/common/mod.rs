#![allow(dead_code)]
//! Shared mock webhook and clock. Nothing here touches the network or real KakaoTalk data.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use kakaotalk_mcp::event_webhook::{Post, WebhookResponse};
use kakaotalk_mcp::{EventOptions, Events};
use rusqlite::Connection;
use serde_json::{Value, json};

pub const URL: &str = "https://example.com/webhook";

pub fn secret() -> String {
    format!(
        "whsec_{}",
        base64::engine::general_purpose::STANDARD.encode([1u8; 32])
    )
}

pub fn request(name: &str, arguments: Value) -> Value {
    json!({"name": name, "arguments": arguments, "delivery": {"mode": "webhook", "url": URL, "secret": secret()}})
}

/// Records posted events by subscription; answers verification challenges like a well-behaved receiver.
#[derive(Clone, Default)]
pub struct Hook {
    pub sent: Arc<Mutex<Vec<(String, Value)>>>,
    pub verifications: Arc<AtomicUsize>,
    pub fail: Arc<AtomicBool>,
    pub now: Arc<AtomicI64>,
    pub fixed_clock: bool,
}

impl Hook {
    pub fn with_clock(now: i64) -> Self {
        let hook = Self {
            fixed_clock: true,
            ..Self::default()
        };
        hook.now.store(now, Ordering::SeqCst);
        hook
    }

    pub fn post(&self) -> Post {
        let hook = self.clone();
        Box::new(move |sub, event| {
            if event.get("type").and_then(Value::as_str) == Some("verification") {
                hook.verifications.fetch_add(1, Ordering::SeqCst);
                return Ok(WebhookResponse {
                    status: 200,
                    body: json!({"challenge": event["challenge"]}).to_string(),
                });
            }
            if hook.fail.load(Ordering::SeqCst) {
                return Ok(WebhookResponse {
                    status: 503,
                    body: String::new(),
                });
            }
            hook.sent
                .lock()
                .unwrap()
                .push((sub.id.clone(), event.clone()));
            Ok(WebhookResponse {
                status: 200,
                body: String::new(),
            })
        })
    }

    pub fn open(&self, dir: &Path) -> Events {
        let options = if self.fixed_clock {
            let now = self.now.clone();
            EventOptions {
                post: self.post(),
                clock: Box::new(move || now.load(Ordering::SeqCst)),
            }
        } else {
            EventOptions {
                post: self.post(),
                ..EventOptions::default()
            }
        };
        Events::open_with(dir, options).unwrap()
    }

    pub fn advance(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn sent(&self) -> Vec<(String, Value)> {
        self.sent.lock().unwrap().clone()
    }

    pub fn count(&self, sub: &str) -> usize {
        self.sent().iter().filter(|(id, _)| id == sub).count()
    }

    pub fn clear(&self) {
        self.sent.lock().unwrap().clear();
    }
}

pub fn db(dir: &Path) -> Connection {
    Connection::open(dir.join("events.sqlite3")).unwrap()
}

pub fn scalar(db: &Connection, sql: &str, params: impl rusqlite::Params) -> rusqlite::types::Value {
    db.query_row(sql, params, |row| row.get(0)).unwrap()
}

pub fn count(db: &Connection, sql: &str, params: impl rusqlite::Params) -> i64 {
    db.query_row(sql, params, |row| row.get(0)).unwrap()
}

pub fn text(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Option<String> {
    db.query_row(sql, params, |row| row.get(0)).unwrap()
}

pub fn id(result: &Value) -> String {
    result["id"].as_str().unwrap().to_owned()
}
