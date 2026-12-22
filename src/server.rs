//! MCP over stdio as the Node server spoke it: the SDK's request handling (initialize, ping, tools/list,
//! tools/call, cancellation) plus, with `--tunnel`, the hosted tunnel's discovery, event RPC, size envelope
//! and modern-protocol result wrapper.
use crate::catalog::{Catalog, INSTRUCTIONS, Kind, public_name, server_info};
use crate::chat_tools::{self, text_result};
use crate::envelope::{bound_request, fit_response};
use crate::event_service::EventService;
use crate::js::{stringify, truthy};
use crate::schema::{self, Refine};
use crate::worker::{Failure, Worker};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
const MODERN_PROTOCOL: &str = "2026-07-28";
const MAX_CONTEXTS: usize = 1024;

struct Context {
    modern: bool,
    tool: Value,
}

pub struct Server {
    tunnel: bool,
    catalog: Catalog,
    worker: Worker,
    events: Arc<EventService>,
    out: mpsc::UnboundedSender<Value>,
    /// The SDK's per-request abort controllers.
    inflight: Mutex<HashMap<String, (u64, CancellationToken)>>,
    requests: AtomicU64,
    /// Tunnel request contexts: modern result wrapper and the effect class used when a response is too large.
    contexts: Mutex<HashMap<String, Context>>,
    tasks: TaskTracker,
}

fn key(id: &Value) -> String {
    stringify(id)
}

fn tool_error(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Whether the message is one the SDK's JSONRPCMessageSchema accepts as a request or notification.
fn request_shape(message: &Map<String, Value>) -> bool {
    let allowed = |k: &String| matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params");
    let id_ok = match message.get("id") {
        None => true,
        Some(Value::String(_)) => true,
        Some(Value::Number(n)) => n
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f.abs() <= 9007199254740991.0),
        _ => false,
    };
    let params_ok = match message.get("params") {
        None => true,
        Some(Value::Object(params)) => params.get("_meta").is_none_or(Value::is_object),
        _ => false,
    };
    message.get("jsonrpc") == Some(&json!("2.0"))
        && message.keys().all(allowed)
        && id_ok
        && params_ok
        && message.get("method").is_some_and(Value::is_string)
}

impl Server {
    pub fn new(
        tunnel: bool,
        worker: Worker,
        events: Arc<EventService>,
        out: mpsc::UnboundedSender<Value>,
    ) -> Arc<Self> {
        Arc::new(Server {
            tunnel,
            catalog: Catalog::new(tunnel),
            worker,
            events,
            out,
            inflight: Mutex::default(),
            requests: AtomicU64::new(0),
            contexts: Mutex::default(),
            tasks: TaskTracker::new(),
        })
    }

    pub fn events(&self) -> &Arc<EventService> {
        &self.events
    }

    fn public(&self, name: &str) -> String {
        public_name(name, self.tunnel).unwrap_or_else(|| "undefined".into())
    }

    fn unknown_effect(&self) -> String {
        format!(
            " Its local effect is unknown. Never repeat it automatically: inspect {} with the same request_id, or the private downloads folder, before any new attempt.",
            self.public("kakao_check_send")
        )
    }

    fn describe(&self, detail: &Value) -> String {
        let not_started = " This request was not started.";
        let reason = match detail.get("code").and_then(Value::as_str).unwrap_or("") {
            "queue_full" => {
                format!("The local KakaoTalk reader is busy.{not_started} Retry shortly.")
            }
            "server_busy" => {
                format!("Too many concurrent KakaoTalk requests.{not_started} Retry shortly.")
            }
            "queue_timeout" => format!(
                "The local KakaoTalk reader could not start this request before its deadline.{not_started}"
            ),
            "cancelled" => "The request was cancelled.".into(),
            "execution_timeout" => {
                "The local KakaoTalk request timed out and the reader was stopped.".into()
            }
            "worker_crashed" => "The local KakaoTalk reader stopped unexpectedly.".into(),
            "worker_protocol" => {
                "The local KakaoTalk reader returned an invalid response and was stopped.".into()
            }
            "worker_write_failed" => {
                "The request could not be delivered to the local KakaoTalk reader.".into()
            }
            "worker_recovering" => format!(
                "The local KakaoTalk reader is restarting.{not_started} Call {} first, then retry.",
                self.public("kakao_status")
            ),
            "worker_unavailable" => format!(
                "The local KakaoTalk reader is unavailable after repeated failures.{not_started} Retry later."
            ),
            "worker_closed" => {
                "The KakaoTalk plugin is shutting down. Reconnect the plugin.".into()
            }
            _ => "The local KakaoTalk request failed.".into(),
        };
        let suffix = if detail.get("stage") == Some(&json!("running")) {
            if detail.get("effect") == Some(&json!("unknown")) {
                self.unknown_effect()
            } else {
                " Retry the read if still needed.".into()
            }
        } else {
            String::new()
        };
        reason + &suffix
    }

    fn failure(&self, failure: Failure) -> Value {
        let (text, detail) = match failure {
            Failure::Reply { message, detail } => (message, detail),
            Failure::Worker(detail) => (self.describe(&detail), detail),
        };
        json!({"isError": true, "content": [{"type": "text", "text": text}], "structuredContent": {"error": detail}})
    }

    fn write(&self, message: Value) {
        let _ = self.out.send(message);
    }

    fn fit(&self, message: Value, read: bool) -> Value {
        let text = format!(
            "The response exceeds the tunnel size budget and was not sent. Request a smaller page.{}",
            if read {
                String::new()
            } else {
                self.unknown_effect()
            }
        );
        fit_response(message, &text, if read { "none" } else { "unknown" })
    }

    /// A direct tunnel reply that bypasses request contexts.
    fn reply(&self, message: Value) {
        self.write(self.fit(message, true));
    }

    fn read_tool(&self, tool: &Value) -> bool {
        let Some(name) = tool.as_str() else {
            return false;
        };
        crate::catalog::CHAT_TOOLS.contains(&name)
            || name == crate::catalog::RECENT_EVENTS_TOOL
            || crate::catalog::PURE_READS
                .iter()
                .any(|op| public_name(op, true).as_deref() == Some(name))
    }

    /// Every SDK response passes through here; in tunnel mode it gains its wrapper and envelope bound.
    fn send(&self, mut message: Value) {
        if !self.tunnel {
            return self.write(message);
        }
        let context = match message.get("id") {
            Some(id) if message.get("result").is_some() || message.get("error").is_some() => {
                self.contexts.lock().unwrap().remove(&key(id))
            }
            _ => None,
        };
        if let (Some(context), Some(Value::Object(result))) =
            (context.as_ref(), message.get_mut("result"))
            && context.modern
        {
            let mut wrapped = Map::new();
            wrapped.insert("resultType".into(), json!("complete"));
            wrapped.append(result);
            *result = wrapped;
        }
        // A tool result without its request context may come from an effect tool.
        let read = match &context {
            Some(context) => !truthy(Some(&context.tool)) || self.read_tool(&context.tool),
            None => !message
                .get("result")
                .and_then(|r| r.get("content"))
                .is_some_and(Value::is_array),
        };
        self.write(self.fit(message, read));
    }

    /// Handle one stdin line. Invalid JSON and non-request messages are ignored, as the SDK transport did.
    pub fn receive_line(self: &Arc<Self>, line: &str) {
        let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if !request_shape(&message) {
            return;
        }
        if let Some(id) = message.get_mut("id") {
            *id = crate::js::normalize_numbers(id.take());
        }
        if self.tunnel && !self.tunnel_receive(&message) {
            return;
        }
        self.core(message);
    }

    /// The tunnel's message hook. Returns false when the tunnel answered the message itself.
    fn tunnel_receive(self: &Arc<Self>, message: &Map<String, Value>) -> bool {
        if let Some(rejected) = bound_request(message) {
            self.write(rejected);
            return false;
        }
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").unwrap_or(&Value::Null);
        if method == "notifications/cancelled"
            && let Some(id) = params.get("requestId")
        {
            self.contexts.lock().unwrap().remove(&key(id));
        }
        let with_id = |mut body: Map<String, Value>| {
            if let Some(id) = message.get("id") {
                body.insert("id".into(), id.clone());
            }
            body
        };
        if method == "server/discover" {
            let mut body = Map::new();
            body.insert("jsonrpc".into(), json!("2.0"));
            let mut body = with_id(body);
            body.insert("result".into(), json!({"resultType": "complete", "serverInfo": server_info(), "instructions": INSTRUCTIONS,
                "supportedVersions": [MODERN_PROTOCOL, LATEST_PROTOCOL_VERSION], "capabilities": {"tools": {}, "events": {}}}));
            self.reply(Value::Object(body));
            return false;
        }
        if method.starts_with("events/") {
            let mut head = Map::new();
            head.insert("jsonrpc".into(), json!("2.0"));
            let head = with_id(head);
            let server = self.clone();
            let method = method.to_string();
            let params = params.clone();
            self.tasks.spawn(async move {
                let mut body = head;
                match server.events.rpc(method, params).await {
                    Ok(Value::Object(result)) => {
                        let mut wrapped = Map::new();
                        wrapped.insert("resultType".into(), json!("complete"));
                        wrapped.extend(result);
                        body.insert("result".into(), Value::Object(wrapped));
                    }
                    Ok(_) | Err(_) => {
                        body.insert("error".into(), json!({"code": -32602, "message": "Event request failed. Check the account, filters, callback URL and signing secret."}));
                    }
                }
                server.reply(Value::Object(body));
            });
            return false;
        }
        if let (Some(id), true) = (message.get("id"), message.contains_key("method")) {
            let modern = params
                .get("_meta")
                .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
                == Some(&json!(MODERN_PROTOCOL));
            let tool = if method == "tools/call" {
                params.get("name").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            if modern || truthy(Some(&tool)) {
                let mut contexts = self.contexts.lock().unwrap();
                // Refuse new work at capacity: evicting an in-flight context would drop its modern wrapper and effect class.
                if contexts.len() >= MAX_CONTEXTS {
                    drop(contexts);
                    let busy = json!({"code": "server_busy", "retryable": true, "stage": "admission", "effect": "none"});
                    let refusal = self.failure(Failure::Worker(busy.clone()));
                    let reply = if truthy(Some(&tool)) {
                        let mut result = Map::new();
                        if modern {
                            result.insert("resultType".into(), json!("complete"));
                        }
                        result.extend(refusal.as_object().cloned().unwrap_or_default());
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    } else {
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": refusal["content"][0]["text"], "data": busy}})
                    };
                    self.reply(reply);
                    return false;
                }
                contexts.insert(key(id), Context { modern, tool });
            }
        }
        true
    }

    fn core(self: &Arc<Self>, mut message: Map<String, Value>) {
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = message.shift_remove("params");
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/cancelled" {
                let request = params
                    .as_ref()
                    .and_then(|p| p.get("requestId"))
                    .filter(|id| truthy(Some(id)));
                let reason_ok = params
                    .as_ref()
                    .and_then(|p| p.get("reason"))
                    .is_none_or(Value::is_string);
                if let (Some(request), true) = (request, reason_ok)
                    && let Some((_, token)) = self.inflight.lock().unwrap().get(&key(request))
                {
                    token.cancel();
                }
            }
            return;
        };
        if !matches!(
            method.as_str(),
            "initialize" | "ping" | "tools/list" | "tools/call"
        ) {
            return self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}));
        }
        let token = CancellationToken::new();
        let serial = self.requests.fetch_add(1, Ordering::Relaxed);
        // A reused id replaces the earlier abort controller, as the SDK's map did.
        self.inflight
            .lock()
            .unwrap()
            .insert(key(&id), (serial, token.clone()));
        let server = self.clone();
        self.tasks.spawn(async move {
            let outcome = server
                .handle(&method, params.unwrap_or(Value::Null), token.clone())
                .await;
            if !token.is_cancelled() {
                server.send(match outcome {
                    Ok(result) => json!({"result": result, "jsonrpc": "2.0", "id": id}),
                    Err((code, message)) => rpc_error(&id, code, &message),
                });
            }
            let mut inflight = server.inflight.lock().unwrap();
            if inflight
                .get(&key(&id))
                .is_some_and(|(current, _)| *current == serial)
            {
                inflight.remove(&key(&id));
            }
        });
    }

    async fn handle(
        &self,
        method: &str,
        mut params: Value,
        token: CancellationToken,
    ) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let version = params.get("protocolVersion").and_then(Value::as_str);
                let shaped = version.is_some()
                    && params.get("capabilities").is_some_and(Value::is_object)
                    && params.get("clientInfo").is_some_and(|c| {
                        c.get("name").is_some_and(Value::is_string)
                            && c.get("version").is_some_and(Value::is_string)
                    });
                if !shaped {
                    return Err((-32603, "Invalid initialize request parameters.".into()));
                }
                let version = version
                    .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                Ok(
                    json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": true}}, "serverInfo": server_info(), "instructions": INSTRUCTIONS}),
                )
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.catalog.list()})),
            _ => {
                let (Some(name), true) = (
                    params.get("name").and_then(Value::as_str),
                    params.get("arguments").is_none_or(Value::is_object),
                ) else {
                    return Err((-32603, "Invalid tools/call request parameters.".into()));
                };
                let name = name.to_owned();
                let args = params.get_mut("arguments").map(Value::take);
                let result = self.call_tool(&name, args, token).await;
                check_result(&result).map_err(|problem| {
                    (
                        -32602,
                        format!("MCP error -32602: Invalid tools/call result: {problem}"),
                    )
                })?;
                Ok(result)
            }
        }
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Option<Value>,
        token: CancellationToken,
    ) -> Value {
        let Some(tool) = self.catalog.find(name) else {
            return tool_error(format!("MCP error -32602: Tool {name} not found"));
        };
        let refine = match tool.internal.as_str() {
            "kakao_send_message" => Refine::SendMessage,
            crate::catalog::STAGING_TOOL => Refine::StagedFile,
            _ => Refine::None,
        };
        let args =
            match schema::parse_owned(name, &tool.definition["inputSchema"], arguments, refine) {
                Ok(args) => args,
                Err(text) => return tool_error(text),
            };
        match tool.kind {
            Kind::Chat => chat_tools::call(&self.worker, &tool.internal, args, Some(token)).await,
            Kind::Worker => match self.worker.run(&tool.internal, args, Some(token)).await {
                Ok(result) => text_result(result),
                Err(failure) => self.failure(failure),
            },
            Kind::Staging => stage(args).await,
            Kind::RecentEvents => match self.events.recent(args, token).await {
                Ok(result) => text_result(result),
                Err(detail) => {
                    let detail = detail.unwrap_or_else(|| json!({"code": "events_unavailable", "retryable": true, "stage": "completed", "effect": "none"}));
                    json!({"isError": true, "content": [{"type": "text", "text": "Recent events are unavailable."}], "structuredContent": {"error": detail}})
                }
            },
        }
    }

    /// Stop the reader and the event service, then wait for every in-flight request to answer.
    pub async fn close(&self) {
        self.worker.close().await;
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// prepare_chat_attachment: copy bytes from the conversation to a private local path (src/staging.rs).
async fn stage(args: Value) -> Value {
    let outcome =
        tokio::task::spawn_blocking(move || crate::staging::stage_attachment(&args)).await;
    match outcome {
        Ok(Ok(result)) => text_result(result),
        Ok(Err(error)) => staging_failed(if too_large(&error) {
            "too_large"
        } else {
            "staging_failed"
        }),
        Err(_) => staging_failed("staging_failed"),
    }
}

/// staging.mjs marked the size refusal with `tooLarge`; the Rust contract carries it in the error text.
fn too_large(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .contains("exceeds the 7 MiB staging limit")
    })
}

fn staging_failed(code: &str) -> Value {
    json!({"isError": true, "content": [{"type": "text", "text": "Attachment staging failed. Check the file name, exact bytes, size and checksum."}],
        "structuredContent": {"error": {"code": code, "retryable": false, "stage": "completed", "effect": "none"}}})
}

/// The parts of CallToolResultSchema a reader reply can break.
fn check_result(result: &Value) -> Result<(), String> {
    let Value::Object(result) = result else {
        return Err("expected object".into());
    };
    if let Some(content) = result.get("content") {
        let Value::Array(items) = content else {
            return Err("content: expected array".into());
        };
        for (index, item) in items.iter().enumerate() {
            let field = |name: &str| item.get(name).is_some_and(Value::is_string);
            let ok = match item.get("type").and_then(Value::as_str) {
                Some("text") => field("text"),
                Some("image") | Some("audio") => field("data") && field("mimeType"),
                Some("resource_link") => field("uri") && field("name"),
                Some("resource") => item.get("resource").is_some_and(Value::is_object),
                _ => false,
            };
            if !ok {
                return Err(format!("content[{index}]: invalid content block"));
            }
        }
    }
    if result
        .get("structuredContent")
        .is_some_and(|s| !s.is_object())
    {
        return Err("structuredContent: expected record".into());
    }
    if result.get("isError").is_some_and(|e| !e.is_boolean()) {
        return Err("isError: expected boolean".into());
    }
    Ok(())
}
