//! Port of `src/events.mjs`: webhook subscriptions over the existing `events.sqlite3`.
//!
//! The schema, subscription IDs, delivery IDs, payloads and cursors match the Node service,
//! so either implementation can continue a store the other one wrote.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::event_webhook::{self, Post, WebhookSubscription};
use crate::{event_js as js, message_batch};

/// The worker call the Node service named `run`: operation name and JSON arguments in, JSON result out.
pub type Run<'a> = &'a mut dyn FnMut(&str, Value) -> Result<Value>;
pub type Clock = Box<dyn Fn() -> i64 + Send>;

const RETENTION: i64 = 7 * 86_400_000;
const DAY: i64 = 86_400_000;
const MAX_ATTEMPTS: i64 = 8;
const LOCAL_EXCLUSIONS: &str = "Invalid local event exclusions configuration";

static DEFINITIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("event_definitions.json")).expect("event definitions")
});

/// `events/list` result entries: `message.created` and `message.batch`, as the Node service published them.
pub fn event_definitions() -> Value {
    DEFINITIONS["events"].clone()
}

/// JSON Schema of `list_recent_events` input (`recentSchema`).
pub fn recent_input_schema() -> Value {
    DEFINITIONS["recent_input_schema"].clone()
}

fn is_room_id(value: &str) -> bool {
    value.split_once(':').is_some_and(|(a, b)| {
        [a, b]
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
    })
}

/// `readLocalExclusions(directory)`: room IDs from `event-exclusions.json`, in file order, deduplicated.
/// A missing file is empty; any other problem is an error so exclusions never silently turn off.
pub fn read_local_exclusions(directory: &Path) -> Result<Vec<String>> {
    let bytes = match fs::read(directory.join("event-exclusions.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => bail!(LOCAL_EXCLUSIONS),
    };
    let parsed: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes))
        .map_err(|_| anyhow!(LOCAL_EXCLUSIONS))?;
    let rooms = parsed
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("exclude_room_ids"))
        .and_then(Value::as_array)
        .filter(|rooms| rooms.len() <= 1000)
        .ok_or_else(|| anyhow!(LOCAL_EXCLUSIONS))?;
    let mut list = Vec::new();
    for room in rooms {
        let room = room
            .as_str()
            .filter(|room| is_room_id(room))
            .ok_or_else(|| anyhow!(LOCAL_EXCLUSIONS))?;
        if !list.iter().any(|seen| seen == room) {
            list.push(room.to_owned());
        }
    }
    Ok(list)
}

fn local_exclusions(directory: &Path) -> Result<HashSet<String>> {
    Ok(read_local_exclusions(directory)?.into_iter().collect())
}

fn has_room(set: &HashSet<String>, room: Option<&Value>) -> bool {
    room.and_then(Value::as_str)
        .is_some_and(|room| set.contains(room))
}

/// `JSON.parse(sub.excluded_rooms).includes(room)`.
fn excludes(excluded_rooms: &str, room: Option<&Value>) -> Result<bool> {
    let list: Value = serde_json::from_str(excluded_rooms)?;
    let list = list
        .as_array()
        .ok_or_else(|| anyhow!("excluded_rooms is not a list"))?;
    Ok(room.is_some_and(|room| !room.is_null() && list.contains(room)))
}

fn sha256(text: &str) -> String {
    crate::hex(&Sha256::digest(text.as_bytes()))
}

fn system_clock() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---- request validation (the zod schemas) ----

struct Filters {
    room_id: Option<String>,
    folder_id: Option<String>,
    exclude_room_ids: Vec<String>,
    include_own: bool,
}

struct Request {
    name: String,
    arguments: Filters,
    url: String,
    secret: Option<String>,
    ttl_ms: Option<i64>,
    cursor: Option<String>,
}

fn invalid(what: &str) -> anyhow::Error {
    anyhow!("Invalid event request: {what}")
}

fn strict(object: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<()> {
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(invalid(&format!("unrecognized key {key} in {what}"))),
        None => Ok(()),
    }
}

fn parse_filters(value: Option<&Value>, batch: bool) -> Result<Filters> {
    let empty = Map::new();
    let object = match value {
        None => &empty,
        Some(Value::Object(object)) => object,
        Some(_) => return Err(invalid("arguments")),
    };
    strict(
        object,
        &["room_id", "folder_id", "exclude_room_ids", "include_own"],
        "arguments",
    )?;
    let room_id = match object.get("room_id") {
        None => None,
        Some(Value::String(room)) if is_room_id(room) => Some(room.clone()),
        Some(_) => return Err(invalid("room_id")),
    };
    let folder_id = match object.get("folder_id") {
        None => None,
        Some(Value::String(folder))
            if (1..=200).contains(&js::utf16_len(folder)) && !folder.contains('\0') =>
        {
            Some(folder.clone())
        }
        Some(_) => return Err(invalid("folder_id")),
    };
    let mut exclude_room_ids = match object.get("exclude_room_ids") {
        None => Vec::new(),
        Some(Value::Array(rooms)) if rooms.len() <= 1000 => rooms
            .iter()
            .map(|room| {
                room.as_str()
                    .filter(|room| is_room_id(room))
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("exclude_room_ids"))?,
        Some(_) => return Err(invalid("exclude_room_ids")),
    };
    exclude_room_ids.sort();
    exclude_room_ids.dedup();
    let include_own = match (object.get("include_own"), batch) {
        (None, batch) => batch,
        (Some(Value::Bool(true)), true) => true,
        (Some(Value::Bool(own)), false) => *own,
        _ => return Err(invalid("include_own")),
    };
    Ok(Filters {
        room_id,
        folder_id,
        exclude_room_ids,
        include_own,
    })
}

fn parse_request(params: &Value, unsubscribe: bool) -> Result<Request> {
    let object = params.as_object().ok_or_else(|| invalid("params"))?;
    let name = match object.get("name").and_then(Value::as_str) {
        Some(name @ ("message.created" | "message.batch")) => name.to_owned(),
        _ => return Err(invalid("name")),
    };
    strict(
        object,
        &["name", "arguments", "delivery", "ttlMs", "cursor", "_meta"],
        "request",
    )?;
    let arguments = parse_filters(object.get("arguments"), name == "message.batch")?;
    let delivery = object
        .get("delivery")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("delivery"))?;
    strict(delivery, &["mode", "url", "secret"], "delivery")?;
    match delivery.get("mode") {
        Some(Value::String(mode)) if mode == "webhook" => {}
        None if unsubscribe => {}
        _ => return Err(invalid("delivery.mode")),
    }
    let url = delivery
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("delivery.url"))?
        .to_owned();
    let secret = match delivery.get("secret") {
        Some(Value::String(secret)) => Some(secret.clone()),
        None if unsubscribe => None,
        _ => return Err(invalid("delivery.secret")),
    };
    let ttl_ms = match object.get("ttlMs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if !(x > 0.0 && x.fract() == 0.0 && x <= 9_007_199_254_740_991.0) {
                return Err(invalid("ttlMs"));
            }
            Some(x as i64)
        }
        Some(_) => return Err(invalid("ttlMs")),
    };
    let cursor = match object.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.clone()),
        Some(_) => return Err(invalid("cursor")),
    };
    if object.get("_meta").is_some_and(|meta| !meta.is_object()) {
        return Err(invalid("_meta"));
    }
    Ok(Request {
        name,
        arguments,
        url,
        secret,
        ttl_ms,
        cursor,
    })
}

/// Callback href, the in-process key, and the account-scoped subscription ID.
/// Legacy IDs stay unchanged when the optional lists are empty.
fn identify(request: &Request) -> Result<(String, Vec<Value>)> {
    let url = event_webhook::callback_url(&request.url)?;
    let filters = &request.arguments;
    let mut key = vec![
        json!(request.name),
        json!(filters.room_id),
        json!(filters.include_own),
        json!(url),
    ];
    if !filters.exclude_room_ids.is_empty() {
        key.push(json!(filters.exclude_room_ids));
    }
    if let Some(folder) = &filters.folder_id {
        key.push(json!({ "folder_id": folder }));
    }
    Ok((url, key))
}

fn subscription_id(account: &str, key: &[Value]) -> String {
    let mut parts = vec![json!(account)];
    parts.extend(key.iter().cloned());
    format!("sub_{}", sha256(&Value::Array(parts).to_string()))
}

// ---- SQLite rows ----

fn text(value: Sql) -> Option<String> {
    match value {
        Sql::Null => None,
        Sql::Integer(i) => Some(i.to_string()),
        Sql::Real(x) => Some(js::number(x)),
        Sql::Text(s) => Some(s),
        Sql::Blob(b) => Some(String::from_utf8_lossy(&b).into_owned()),
    }
}

fn integer(value: Sql) -> Option<i64> {
    match value {
        Sql::Integer(i) => Some(i),
        Sql::Real(x) => Some(x as i64),
        Sql::Text(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn col(row: &Row, name: &str) -> rusqlite::Result<Sql> {
    row.get::<_, Sql>(name)
}

fn as_json(value: &Option<String>) -> Value {
    value.as_ref().map_or(Value::Null, |s| json!(s))
}

/// A text value bound the way node:sqlite binds a JSON value into a TEXT column.
fn bind_text(value: Option<&Value>, what: &str) -> Result<Option<String>> {
    match value {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(Value::Number(n)) => Ok(Some(n.as_i64().map_or_else(
            || js::number(n.as_f64().unwrap_or(f64::NAN)),
            |i| i.to_string(),
        ))),
        _ => bail!("{what} cannot be bound to SQLite"),
    }
}

#[derive(Debug, Clone)]
struct Subscription {
    id: String,
    room: Option<String>,
    own: bool,
    callback_url: String,
    secret: String,
    baseline: Option<String>,
    folder: Option<String>,
    scan_cursor: Option<String>,
    event_name: String,
    excluded_rooms: String,
    generation: Option<String>,
}

impl Subscription {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: text(col(row, "id")?).unwrap_or_default(),
            room: text(col(row, "room")?),
            own: integer(col(row, "own")?).is_some_and(|own| own != 0),
            callback_url: text(col(row, "callback_url")?).unwrap_or_default(),
            secret: text(col(row, "secret")?).unwrap_or_default(),
            baseline: text(col(row, "baseline")?),
            folder: text(col(row, "folder")?),
            scan_cursor: text(col(row, "scan_cursor")?),
            event_name: text(col(row, "event_name")?).unwrap_or_default(),
            excluded_rooms: text(col(row, "excluded_rooms")?).unwrap_or_default(),
            generation: text(col(row, "generation")?),
        })
    }

    fn webhook(&self) -> WebhookSubscription {
        WebhookSubscription {
            id: self.id.clone(),
            callback_url: self.callback_url.clone(),
            secret: self.secret.clone(),
            previous_secret: None,
            rotated_at: None,
        }
    }
}

#[derive(Debug, Clone)]
struct Job {
    id: String,
    subscription_id: Option<String>,
    account: Option<String>,
    payload: String,
    attempts: Option<i64>,
    generation: Option<String>,
    created: Option<i64>,
    seq: Option<i64>,
    excluded_rooms: String,
    folder: Option<String>,
}

impl Job {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: text(col(row, "id")?).unwrap_or_default(),
            subscription_id: text(col(row, "subscription_id")?),
            account: text(col(row, "account")?),
            payload: text(col(row, "payload")?).unwrap_or_else(|| "null".into()),
            attempts: integer(col(row, "attempts")?),
            generation: text(col(row, "generation")?),
            created: integer(col(row, "created")?),
            seq: integer(col(row, "seq")?),
            excluded_rooms: text(col(row, "excluded_rooms")?).unwrap_or_default(),
            folder: text(col(row, "folder")?),
        })
    }
}

struct Pending {
    subscription_id: String,
    generation: Option<String>,
    room: String,
    messages: String,
    folder: Option<String>,
}

// ---- worker calls ----

fn identity(run: Run) -> Result<String> {
    let status = run("kakao_status", json!({}))?;
    let account = status
        .get("account")
        .filter(|a| !a.is_null())
        .ok_or_else(|| anyhow!("kakao_status returned no account"))?;
    Ok(js::string(account.get("userId")))
}

fn check_room(run: Run, room: Option<&Value>) -> Result<()> {
    if js::truthy(room) {
        run("kakao_read_messages", json!({"room_id": room, "limit": 1}))?;
    }
    Ok(())
}

/// Every room in a custom folder, following `next_offset` pages; errors close the folder.
fn folder_rooms(run: Run, folder: &str) -> Result<HashSet<String>> {
    let mut rooms = HashSet::new();
    let mut offset: i64 = 0;
    loop {
        let page = run(
            "kakao_list_chats",
            json!({"folder_id": folder, "limit": 200, "offset": offset}),
        )?;
        let chats = page
            .get("chats")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Folder membership is unavailable."))?;
        for chat in chats {
            let room = chat
                .get("room_id")
                .and_then(Value::as_str)
                .filter(|room| is_room_id(room));
            rooms.insert(
                room.ok_or_else(|| anyhow!("Invalid room_id in folder membership"))?
                    .to_owned(),
            );
        }
        match page.get("next_offset") {
            Some(Value::Null) => return Ok(rooms),
            Some(Value::Number(n))
                if n.as_f64().is_some_and(|next| {
                    next.fract() == 0.0
                        && next.abs() <= 9_007_199_254_740_991.0
                        && next > offset as f64
                }) =>
            {
                offset = n.as_f64().unwrap_or_default() as i64;
            }
            _ => bail!("Invalid folder membership pagination."),
        }
    }
}

fn message_log(message: &Value) -> Result<i128> {
    let id = message
        .get("message_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("message_id is not a string"))?;
    js::bigint_str(id.split(':').next().unwrap_or(id))
}

fn cursor_value(cursor: &Option<String>) -> Option<Value> {
    Some(as_json(cursor))
}

// ---- the service ----

pub struct EventOptions {
    pub post: Post,
    pub clock: Clock,
}

impl Default for EventOptions {
    fn default() -> Self {
        Self {
            post: Box::new(event_webhook::post_webhook),
            clock: Box::new(system_clock),
        }
    }
}

/// The event store and delivery loop. Blocking; call it from one thread at a time.
pub struct Events {
    db: Connection,
    directory: PathBuf,
    post: Post,
    clock: Clock,
}

impl Events {
    /// Opens or migrates `events.sqlite3` in `dir` with real webhook delivery and the system clock.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_with(dir, EventOptions::default())
    }

    pub fn open_with(dir: &Path, options: EventOptions) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let file = dir.join("events.sqlite3");
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&file)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        let db = Connection::open(&file)?;
        // node:sqlite waits for no lock; a busy delivery start is skipped rather than blocked.
        db.busy_timeout(std::time::Duration::ZERO)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, account TEXT, cursor TEXT);
             CREATE TABLE IF NOT EXISTS subscriptions (id TEXT PRIMARY KEY, account TEXT, room TEXT, own INTEGER, callback_url TEXT, secret TEXT, expires INTEGER, baseline TEXT);
             CREATE TABLE IF NOT EXISTS deliveries (id TEXT PRIMARY KEY, subscription_id TEXT, account TEXT, payload TEXT, attempts INTEGER DEFAULT 0, next INTEGER, delivered INTEGER DEFAULT 0);
             CREATE UNIQUE INDEX IF NOT EXISTS deliveries_dedupe ON deliveries(subscription_id,id);",
        )?;
        // Additive migration preserves existing subscription IDs, filters and delivery state.
        let add_column = |table: &str, column: &str, kind: &str| -> Result<()> {
            let mut statement = db.prepare(&format!("PRAGMA table_info({table})"))?;
            let names = statement
                .query_map([], |row| row.get::<_, String>("name"))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if !names.iter().any(|name| name == column) {
                db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
            }
            Ok(())
        };
        add_column("subscriptions", "folder", "TEXT")?;
        add_column("subscriptions", "scan_cursor", "TEXT")?;
        add_column(
            "subscriptions",
            "event_name",
            "TEXT NOT NULL DEFAULT 'message.created'",
        )?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS message_batches (subscription_id TEXT, generation TEXT, account TEXT, room TEXT, messages TEXT NOT NULL, last_observed INTEGER NOT NULL, PRIMARY KEY(subscription_id,room))")?;
        db.execute_batch("UPDATE subscriptions SET scan_cursor=COALESCE((SELECT cursor FROM state WHERE id=1 AND state.account=subscriptions.account),baseline) WHERE scan_cursor IS NULL")?;
        add_column(
            "subscriptions",
            "excluded_rooms",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        // NULL generation marks a lifetime that began before generations existed; it matches only its own NULL jobs.
        add_column("subscriptions", "generation", "TEXT")?;
        add_column("deliveries", "generation", "TEXT")?;
        add_column("deliveries", "created", "INTEGER")?;
        add_column("deliveries", "seq", "INTEGER")?;
        // Persist legacy insertion order once; later queue ordering must survive rowid changes.
        db.execute_batch("UPDATE deliveries SET seq=rowid WHERE seq IS NULL")?;
        db.execute_batch("CREATE INDEX IF NOT EXISTS deliveries_account_next ON deliveries(account,delivered,next,id)")?;
        Ok(Self {
            db,
            directory: dir.to_owned(),
            post: options.post,
            clock: options.clock,
        })
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn transaction<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match work(&self.db) {
            Ok(result) => {
                self.db.execute_batch("COMMIT")?;
                Ok(result)
            }
            Err(error) => {
                self.db.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    fn state(&self) -> Result<Option<(Option<String>, Option<String>)>> {
        Ok(self
            .db
            .query_row("SELECT account,cursor FROM state WHERE id=1", [], |row| {
                Ok((text(col(row, "account")?), text(col(row, "cursor")?)))
            })
            .optional()?)
    }

    /// Handles `events/list`, `events/subscribe` and `events/unsubscribe`.
    pub fn rpc(&mut self, method: &str, params: Value, run: Run) -> Result<Value> {
        let params = if params.is_null() { json!({}) } else { params };
        match method {
            "events/list" => {
                identity(run)?;
                Ok(json!({ "events": event_definitions() }))
            }
            "events/unsubscribe" => {
                let request = parse_request(&params, true)?;
                let (_, key) = identify(&request)?;
                let account = identity(run)?;
                let id = subscription_id(&account, &key);
                self.transaction(|db| {
                    db.execute("DELETE FROM message_batches WHERE subscription_id=? AND account=?", params![id, account])?;
                    db.execute("DELETE FROM deliveries WHERE subscription_id=? AND account=? AND delivered=0", params![id, account])?;
                    db.execute("DELETE FROM subscriptions WHERE id=? AND account=?", params![id, account])?;
                    Ok(())
                })?;
                Ok(json!({}))
            }
            "events/subscribe" => self.subscribe(&params, run),
            _ => bail!("Unknown event method"),
        }
    }

    fn subscribe(&mut self, params: &Value, run: Run) -> Result<Value> {
        let request = parse_request(params, false)?;
        let (url, key) = identify(&request)?;
        let secret = request.secret.clone().unwrap_or_default();
        event_webhook::signing_key(&secret)?;
        let account = identity(run)?;
        let id = subscription_id(&account, &key);
        check_room(
            run,
            request
                .arguments
                .room_id
                .as_ref()
                .map(|room| json!(room))
                .as_ref(),
        )?;
        let active = self
            .db
            .query_row(
                "SELECT 1 FROM subscriptions WHERE id=? AND account=? AND expires>?",
                params![id, account, self.now()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !active && let Some(folder) = &request.arguments.folder_id {
            folder_rooms(run, folder)?;
        }
        let target = WebhookSubscription {
            id: id.clone(),
            callback_url: url.clone(),
            secret: secret.clone(),
            previous_secret: None,
            rotated_at: None,
        };
        event_webhook::verify_callback(&target, &mut self.post)?;
        if identity(run)? != account {
            bail!("The connected account changed.");
        }
        // Seed before subscribing so existing history is never replayed as new messages.
        let seed = run("kakao_poll_events", json!({}))?;
        if js::string(seed.get("account_id")) != account {
            bail!("The connected account changed.");
        }
        let seed_cursor = bind_text(seed.get("cursor"), "cursor")?;
        let filters = &request.arguments;
        let ttl = request.ttl_ms.unwrap_or(DAY).min(DAY);
        let expires = self.transaction(|db| {
            let now = (self.clock)();
            let expires = now + ttl;
            let state = self.state()?;
            let live = db
                .query_row("SELECT 1 FROM subscriptions WHERE account=? AND expires>?", params![account, now], |_| Ok(()))
                .optional()?
                .is_some();
            if state.as_ref().is_none_or(|(owner, _)| owner.as_deref() != Some(&account)) || !live {
                db.execute("INSERT OR REPLACE INTO state VALUES(1,?,?)", params![account, seed_cursor])?;
            }
            // An active renewal keeps its lifetime: generation, baseline, cursor and queued jobs stay as they are.
            if db.execute(
                "UPDATE subscriptions SET secret=?,expires=? WHERE id=? AND account=? AND expires>?",
                params![secret, expires, id, account, now],
            )? > 0
            {
                return Ok(expires);
            }
            db.execute("DELETE FROM message_batches WHERE subscription_id=? AND account=?", params![id, account])?;
            db.execute("DELETE FROM deliveries WHERE subscription_id=? AND account=? AND delivered=0", params![id, account])?;
            db.execute(
                "INSERT OR REPLACE INTO subscriptions (id,account,room,own,callback_url,secret,expires,baseline,excluded_rooms,generation,folder,scan_cursor,event_name) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    id,
                    account,
                    filters.room_id,
                    i64::from(filters.include_own),
                    url,
                    secret,
                    expires,
                    seed_cursor,
                    serde_json::to_string(&filters.exclude_room_ids)?,
                    event_webhook::random_uuid(),
                    filters.folder_id,
                    seed_cursor,
                    request.name,
                ],
            )?;
            Ok(expires)
        })?;
        Ok(
            json!({"id": id, "refreshBefore": js::iso(expires), "cursor": null, "truncated": request.cursor.is_some()}),
        )
    }

    /// `list_recent_events`: delivered events for the connected account, newest first.
    pub fn recent(&mut self, input: Value, run: Run) -> Result<Value> {
        let input = if input.is_null() { json!({}) } else { input };
        let object = input.as_object().ok_or_else(|| invalid("recent input"))?;
        let limit = match object.get("limit") {
            None => 20,
            Some(Value::Number(n)) => match n.as_f64() {
                Some(x) if x.fract() == 0.0 && (1.0..=100.0).contains(&x) => x as i64,
                _ => return Err(invalid("limit")),
            },
            Some(_) => return Err(invalid("limit")),
        };
        let since_input = match object.get("since") {
            None => None,
            Some(Value::String(since)) => {
                Some(js::parse_datetime(since).ok_or_else(|| invalid("since"))?)
            }
            Some(_) => return Err(invalid("since")),
        };
        let before = match object.get("before") {
            None => None,
            Some(Value::String(before)) if js::utf16_len(before) <= 160 => {
                Some(parse_history_cursor(before).ok_or_else(|| invalid("before"))?)
            }
            Some(_) => return Err(invalid("before")),
        };
        let account = identity(run)?;
        let scope = sha256(&account)[..16].to_owned();
        let mut since = since_input.unwrap_or_else(|| self.now() - DAY);
        let mut bound = None;
        if let Some(cursor) = before {
            if cursor.scope != scope || since_input.is_some_and(|since| since != cursor.since) {
                bail!("The history cursor belongs to another account or since.");
            }
            since = cursor.since;
            bound = Some((cursor.next, cursor.id));
        }
        let rows: Vec<(String, String, i64)> = {
            let row = |row: &Row| {
                Ok((
                    text(col(row, "id")?).unwrap_or_default(),
                    // A NULL payload reads as JSON null and is skipped like the Node service.
                    text(col(row, "payload")?).unwrap_or_else(|| "null".into()),
                    integer(col(row, "next")?).unwrap_or_default(),
                ))
            };
            match &bound {
                Some((next, id)) => self
                    .db
                    .prepare("SELECT id,payload,next FROM deliveries WHERE account=? AND delivered=1 AND next>=? AND (next<? OR next=? AND id<?) ORDER BY next DESC,id DESC LIMIT ?")?
                    .query_map(params![account, since, next, next, id, limit + 1], row)?
                    .collect::<rusqlite::Result<_>>()?,
                None => self
                    .db
                    .prepare("SELECT id,payload,next FROM deliveries WHERE account=? AND delivered=1 AND next>=? ORDER BY next DESC,id DESC LIMIT ?")?
                    .query_map(params![account, since, limit + 1], row)?
                    .collect::<rusqlite::Result<_>>()?,
            }
        };
        let page = &rows[..rows.len().min(limit as usize)];
        let mut events = Vec::new();
        for (_, payload, _) in page {
            let event: Value = serde_json::from_str(payload)?;
            // Events in rooms the account can no longer read are left out.
            let readable = event
                .get("data")
                .filter(|d| !d.is_null())
                .is_some_and(|data| check_room(run, data.get("room_id")).is_ok());
            if readable {
                events.push(event);
            }
        }
        if rows.len() as i64 <= limit {
            return Ok(json!({"events": events, "has_more": false}));
        }
        // The cursor follows the last scanned row, so a page whose events were all filtered still advances.
        let (last_id, _, last_next) = &page[page.len() - 1];
        Ok(
            json!({"events": events, "has_more": true, "next_cursor": format!("1.{since}.{last_next}.{last_id}.{scope}")}),
        )
    }

    fn sweep(&self) -> Result<()> {
        self.transaction(|db| {
            let now = (self.clock)();
            db.execute("DELETE FROM subscriptions WHERE expires<=?", [now])?;
            db.execute("DELETE FROM message_batches WHERE NOT EXISTS(SELECT 1 FROM subscriptions s WHERE s.id=message_batches.subscription_id AND s.account=message_batches.account AND s.generation IS message_batches.generation)", [])?;
            db.execute("DELETE FROM deliveries WHERE delivered=0 AND NOT EXISTS(SELECT 1 FROM subscriptions s WHERE s.id=deliveries.subscription_id AND s.account=deliveries.account AND s.generation IS deliveries.generation)", [])?;
            // Pending rows of unknown age get one fixed grace from first sight; retries never move it.
            db.execute("UPDATE deliveries SET created=? WHERE created IS NULL AND delivered=0", [now])?;
            db.execute("DELETE FROM deliveries WHERE delivered=0 AND created<? OR delivered=1 AND next<?", [now - RETENTION, now - RETENTION])?;
            Ok(())
        })
    }

    /// Rechecks a queued job under the write lock and returns where to post it, or `None` to skip.
    fn start(&self, job: &Job, event: &Value) -> Result<Option<WebhookSubscription>> {
        let room = event.get("data").and_then(|d| d.get("room_id"));
        let local = local_exclusions(&self.directory)?;
        if let Err(error) = self.db.execute_batch("BEGIN IMMEDIATE") {
            if let rusqlite::Error::SqliteFailure(failure, _) = &error
                && failure.code == ErrorCode::DatabaseBusy
                && failure.extended_code == 5
            {
                return Ok(None);
            }
            return Err(error.into());
        }
        let checked = (|| -> Result<Option<WebhookSubscription>> {
            let now = self.now();
            let sub = self
                .db
                .query_row(
                    "SELECT * FROM subscriptions WHERE id=? AND account=? AND generation IS ? AND expires>?",
                    params![job.subscription_id, job.account, job.generation, now],
                    Subscription::from_row,
                )
                .optional()?;
            let Some(sub) = sub else { return Ok(None) };
            let live = self
                .db
                .query_row(
                    "SELECT 1 FROM deliveries WHERE id=? AND delivered=0 AND attempts<? AND next<=? AND generation IS ?",
                    params![job.id, MAX_ATTEMPTS, now, job.generation],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !live {
                return Ok(None);
            }
            if has_room(&local, room) || excludes(&sub.excluded_rooms, room)? {
                self.db.execute(
                    "DELETE FROM deliveries WHERE id=? AND delivered=0",
                    [&job.id],
                )?;
                return Ok(None);
            }
            Ok(Some(sub.webhook()))
        })();
        match checked {
            Ok(target) => {
                self.db.execute_batch("COMMIT")?;
                Ok(target)
            }
            Err(error) => {
                self.db.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    /// A request that started before its subscription ended still completed; keep it as history without reviving a retry.
    fn delivered(&self, job: &Job) -> Result<()> {
        self.transaction(|db| {
            let now = (self.clock)();
            if db.execute(
                "UPDATE deliveries SET delivered=1,attempts=attempts+1,next=? WHERE id=? AND delivered=0 AND generation IS ?",
                params![now, job.id, job.generation],
            )? == 0
            {
                db.execute(
                    "INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,attempts,next,delivered,generation,created,seq) VALUES(?,?,?,?,?,?,1,?,?,?)",
                    params![job.id, job.subscription_id, job.account, job.payload, job.attempts.unwrap_or(0) + 1, now, job.generation, job.created, job.seq],
                )?;
            }
            Ok(())
        })
    }

    fn retry(&self, job: &Job) -> Result<()> {
        let attempts = job.attempts.unwrap_or(0).clamp(0, 20) as u32;
        let next = self.now() + (5000_i64 * 2_i64.pow(attempts)).min(3_600_000);
        self.db.execute(
            "UPDATE deliveries SET attempts=attempts+1,next=? WHERE id=? AND delivered=0 AND generation IS ?",
            params![next, job.id, job.generation],
        )?;
        Ok(())
    }

    /// One collection and delivery pass; the Node service ran it every 15 seconds.
    pub fn tick(&mut self, run: Run) -> Result<()> {
        self.sweep()?;
        let Some((Some(account), _)) = self.state()? else {
            return Ok(());
        };
        let subs: Vec<Subscription> = self
            .db
            .prepare("SELECT * FROM subscriptions WHERE expires>? AND account=?")?
            .query_map(params![self.now(), account], Subscription::from_row)?
            .collect::<rusqlite::Result<_>>()?;
        if subs.is_empty() {
            return Ok(());
        }
        let local_excluded = local_exclusions(&self.directory)?;
        let mut membership: HashMap<String, HashSet<String>> = HashMap::new();
        let mut blocked: HashSet<String> = HashSet::new();
        for folder in subs.iter().filter_map(|sub| sub.folder.as_ref()) {
            if membership.contains_key(folder) || blocked.contains(folder) {
                continue;
            }
            match folder_rooms(run, folder) {
                Ok(rooms) => {
                    membership.insert(folder.clone(), rooms);
                }
                Err(_) => {
                    blocked.insert(folder.clone());
                }
            }
        }
        let is_blocked = |blocked: &HashSet<String>, folder: &Option<String>| {
            folder.as_ref().is_some_and(|f| blocked.contains(f))
        };
        let mut groups: Vec<(Option<String>, Vec<Subscription>)> = Vec::new();
        for sub in subs {
            if is_blocked(&blocked, &sub.folder) {
                continue;
            }
            match groups
                .iter_mut()
                .find(|(cursor, _)| *cursor == sub.scan_cursor)
            {
                Some((_, group)) => group.push(sub),
                None => groups.push((sub.scan_cursor.clone(), vec![sub])),
            }
        }
        let mut caught_up: HashSet<String> = HashSet::new();
        for (cursor, group) in &groups {
            let Ok(batch) = run("kakao_poll_events", json!({ "cursor": cursor })) else {
                continue;
            };
            if js::string(batch.get("account_id")) != account {
                self.transaction(|db| {
                    db.execute(
                        "DELETE FROM deliveries WHERE account=? AND delivered=0",
                        [&account],
                    )?;
                    db.execute("DELETE FROM subscriptions WHERE account=?", [&account])?;
                    db.execute("DELETE FROM message_batches WHERE account=?", [&account])?;
                    Ok(())
                })?;
                return Ok(());
            }
            self.transaction(|db| {
                self.consume(
                    db,
                    &account,
                    cursor,
                    group,
                    &batch,
                    &local_excluded,
                    &membership,
                    &mut caught_up,
                )
            })?;
        }
        self.seal(&account, &caught_up, &blocked, &membership)?;
        self.deliver(run, &account, &mut blocked)
    }

    #[allow(clippy::too_many_arguments)]
    fn consume(
        &self,
        db: &Connection,
        account: &str,
        cursor: &Option<String>,
        group: &[Subscription],
        batch: &Value,
        local_excluded: &HashSet<String>,
        membership: &HashMap<String, HashSet<String>>,
        caught_up: &mut HashSet<String>,
    ) -> Result<()> {
        if self.state()?.and_then(|(owner, _)| owner).as_deref() != Some(account) {
            return Ok(());
        }
        let now = self.now();
        let mut seq: i64 = db.query_row(
            "SELECT ifnull(max(seq),0) AS n FROM deliveries",
            [],
            |row| row.get(0),
        )?;
        let messages = || {
            batch
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("batch.messages is not a list"))
        };
        for sub in group {
            // A replaced, expired or concurrently advanced lifetime cannot consume this batch.
            let current = db
                .query_row(
                    "SELECT 1 FROM subscriptions WHERE id=? AND account=? AND generation IS ? AND scan_cursor=? AND expires>?",
                    params![sub.id, account, sub.generation, cursor, now],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !current {
                continue;
            }
            for m in messages()? {
                let log = message_log(m)?;
                let room = m.get("room_id");
                if log <= js::bigint(cursor_value(cursor).as_ref())?
                    || log <= js::bigint(cursor_value(&sub.baseline).as_ref())?
                    || has_room(local_excluded, room)
                    || excludes(&sub.excluded_rooms, room)?
                    || sub
                        .folder
                        .as_ref()
                        .is_some_and(|folder| !has_room(&membership[folder], room))
                    || sub
                        .room
                        .as_ref()
                        .is_some_and(|r| !r.is_empty() && room.and_then(Value::as_str) != Some(r))
                    || !sub.own && m.get("sender_id").and_then(Value::as_str) == Some(account)
                {
                    continue;
                }
                let room_text = js::string(room);
                if sub.event_name == "message.batch" {
                    let system = m.get("sender_id").and_then(Value::as_str) == Some("0")
                        || m.get("type_code").and_then(Value::as_f64) == Some(0.0);
                    if system {
                        continue;
                    }
                    let pending: Option<String> = db
                        .query_row(
                            "SELECT messages FROM message_batches WHERE subscription_id=? AND room=? AND generation IS ?",
                            params![sub.id, room_text, sub.generation],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let mut buffered: Vec<Value> = match pending {
                        Some(json) => serde_json::from_str(&json)?,
                        None => Vec::new(),
                    };
                    if !buffered
                        .iter()
                        .any(|previous| previous.get("message_id") == m.get("message_id"))
                    {
                        buffered.push(m.clone());
                    }
                    db.execute(
                        "INSERT OR REPLACE INTO message_batches(subscription_id,generation,account,room,messages,last_observed) VALUES(?,?,?,?,?,?)",
                        params![sub.id, sub.generation, account, room_text, serde_json::to_string(&buffered)?, now],
                    )?;
                    continue;
                }
                let id = sha256(&format!(
                    "{}:{}:{}",
                    sub.id,
                    room_text,
                    js::string(m.get("message_id"))
                ));
                let mut data = message_batch::public_message(m);
                if data.get("sent_at").is_none_or(Value::is_null)
                    && let Some(fields) = data.as_object_mut()
                {
                    fields.insert("sent_at".into(), json!(js::iso(self.now())));
                }
                let event = json!({"eventId": id, "name": "message.created", "timestamp": js::iso(system_clock()), "data": data, "cursor": null});
                seq += 1;
                db.execute(
                    "INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,next,generation,created,seq) VALUES(?,?,?,?,?,?,?,?)",
                    params![id, sub.id, account, event.to_string(), now, sub.generation, now, seq],
                )?;
            }
            let next_cursor = bind_text(batch.get("cursor"), "cursor")?;
            db.execute(
                "UPDATE subscriptions SET scan_cursor=? WHERE id=? AND generation IS ?",
                params![next_cursor, sub.id, sub.generation],
            )?;
            let caught = match batch.get("has_more") {
                Some(Value::Bool(false)) => true,
                None => messages()?.len() < 200,
                _ => false,
            };
            if caught {
                caught_up.insert(sub.id.clone());
            }
        }
        // Keep the legacy cursor as an account high-water mark, never as a recovery cursor.
        let current: Option<Option<String>> = db
            .query_row(
                "SELECT cursor FROM state WHERE id=1 AND account=?",
                [account],
                |row| Ok(text(col(row, "cursor")?)),
            )
            .optional()?;
        if let Some(current) = current
            && js::bigint(batch.get("cursor"))? > js::bigint(cursor_value(&current).as_ref())?
        {
            db.execute(
                "UPDATE state SET cursor=? WHERE id=1",
                [bind_text(batch.get("cursor"), "cursor")?],
            )?;
        }
        Ok(())
    }

    /// Turns room buffers quiet for `QUIET_MS` into `message.batch` deliveries.
    fn seal(
        &self,
        account: &str,
        caught_up: &HashSet<String>,
        blocked: &HashSet<String>,
        membership: &HashMap<String, HashSet<String>>,
    ) -> Result<()> {
        self.transaction(|db| {
            let now = (self.clock)();
            let mut seq: i64 = db.query_row("SELECT ifnull(max(seq),0) AS n FROM deliveries", [], |row| row.get(0))?;
            let due: Vec<Pending> = db
                .prepare("SELECT b.*,s.folder FROM message_batches b JOIN subscriptions s ON s.id=b.subscription_id AND s.account=b.account AND s.generation IS b.generation WHERE b.account=? AND s.expires>? AND b.last_observed<=?")?
                .query_map(params![account, now, now - message_batch::QUIET_MS], |row| {
                    Ok(Pending {
                        subscription_id: text(col(row, "subscription_id")?).unwrap_or_default(),
                        generation: text(col(row, "generation")?),
                        room: text(col(row, "room")?).unwrap_or_default(),
                        messages: text(col(row, "messages")?).unwrap_or_default(),
                        folder: text(col(row, "folder")?),
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            for batch in due {
                if !caught_up.contains(&batch.subscription_id) || batch.folder.as_ref().is_some_and(|f| blocked.contains(f)) {
                    continue;
                }
                let buffered: Vec<Value> = serde_json::from_str(&batch.messages)?;
                let data = message_batch::batch_data(account, &buffered);
                let in_folder = batch.folder.as_ref().is_none_or(|f| membership.get(f).is_some_and(|rooms| rooms.contains(&batch.room)));
                if let Some(data) = data
                    && in_folder
                {
                    // Array.join writes null and undefined as empty strings.
                    let ids: Vec<String> = buffered
                        .iter()
                        .map(|m| m.get("message_id").filter(|id| !id.is_null()).map_or_else(String::new, |id| js::string(Some(id))))
                        .collect();
                    let id = sha256(&format!("{}:batch:{}:{}", batch.subscription_id, batch.room, ids.join(",")));
                    let event = json!({"eventId": id, "name": "message.batch", "timestamp": js::iso(now), "data": data, "cursor": null});
                    seq += 1;
                    db.execute(
                        "INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,next,generation,created,seq) VALUES(?,?,?,?,?,?,?,?)",
                        params![id, batch.subscription_id, account, event.to_string(), now, batch.generation, now, seq],
                    )?;
                }
                db.execute(
                    "DELETE FROM message_batches WHERE subscription_id=? AND room=? AND generation IS ?",
                    params![batch.subscription_id, batch.room, batch.generation],
                )?;
            }
            Ok(())
        })
    }

    fn deliver(&mut self, run: Run, account: &str, blocked: &mut HashSet<String>) -> Result<()> {
        let now = self.now();
        let live: Vec<(String, Option<String>)> = self
            .db
            .prepare("SELECT id,folder FROM subscriptions WHERE account=? AND expires>?")?
            .query_map(params![account, now], |row| {
                Ok((
                    text(col(row, "id")?).unwrap_or_default(),
                    text(col(row, "folder")?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        // Give each live subscription a delivery budget so a failed queue cannot occupy every slot.
        let mut jobs = Vec::new();
        for (id, folder) in live {
            if folder.as_ref().is_some_and(|f| blocked.contains(f)) {
                continue;
            }
            jobs.extend(
                self.db
                    .prepare("SELECT d.*,s.excluded_rooms,s.folder FROM deliveries d JOIN subscriptions s ON s.id=d.subscription_id AND s.account=d.account AND s.generation IS d.generation WHERE s.id=? AND d.account=? AND d.delivered=0 AND d.attempts<? AND d.next<=? AND s.expires>? ORDER BY d.next,d.seq,d.id LIMIT 20")?
                    .query_map(params![id, account, MAX_ATTEMPTS, now, now], Job::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        for job in jobs {
            if job.folder.as_ref().is_some_and(|f| blocked.contains(f)) {
                continue;
            }
            let step = (|| -> Result<Step> {
                let event: Value = serde_json::from_str(&job.payload)?;
                let data = event
                    .get("data")
                    .filter(|d| !d.is_null())
                    .ok_or_else(|| anyhow!("Queued event has no data"))?;
                let room = data.get("room_id");
                // Recheck persisted queued/retry jobs before any webhook is sent.
                if has_room(&local_exclusions(&self.directory)?, room)
                    || excludes(&job.excluded_rooms, room)?
                {
                    self.db.execute(
                        "DELETE FROM deliveries WHERE id=? AND delivered=0",
                        [&job.id],
                    )?;
                    return Ok(Step::Skip);
                }
                check_room(run, room)?;
                if let Some(folder) = &job.folder {
                    let Ok(rooms) = folder_rooms(run, folder) else {
                        blocked.insert(folder.clone());
                        return Ok(Step::Skip);
                    };
                    if !has_room(&rooms, room) {
                        self.db.execute(
                            "DELETE FROM deliveries WHERE id=? AND delivered=0",
                            [&job.id],
                        )?;
                        return Ok(Step::Skip);
                    }
                }
                if identity(run)? != account {
                    return Ok(Step::Stop);
                }
                Ok(match self.start(&job, &event)? {
                    Some(target) => Step::Post(target, event),
                    None => Step::Skip,
                })
            })();
            let response = match step {
                Ok(Step::Stop) => break,
                Ok(Step::Skip) => continue,
                Ok(Step::Post(target, event)) => (self.post)(&target, &event),
                Err(error) => Err(error),
            };
            match response {
                Ok(response) if (200..300).contains(&response.status) => self.delivered(&job)?,
                _ => self.retry(&job)?,
            }
        }
        Ok(())
    }
}

enum Step {
    Stop,
    Skip,
    Post(WebhookSubscription, Value),
}

struct HistoryCursor {
    since: i64,
    next: i64,
    id: String,
    scope: String,
}

/// `^1\.(-?\d{1,16})\.(\d{1,16})\.([0-9a-f]{64})\.([0-9a-f]{16})$`
fn parse_history_cursor(text: &str) -> Option<HistoryCursor> {
    let parts: Vec<&str> = text.split('.').collect();
    let [version, since, next, id, scope] = parts.as_slice() else {
        return None;
    };
    let decimal = |s: &str| (1..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    let hex = |s: &str, len: usize| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let since_digits = since.strip_prefix('-').unwrap_or(since);
    if *version != "1"
        || !decimal(since_digits)
        || !decimal(next)
        || !hex(id, 64)
        || !hex(scope, 16)
    {
        return None;
    }
    Some(HistoryCursor {
        since: since.parse().ok()?,
        next: next.parse().ok()?,
        id: (*id).to_owned(),
        scope: (*scope).to_owned(),
    })
}
