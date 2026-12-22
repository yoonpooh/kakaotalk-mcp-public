//! End-to-end checks of the built binary over stdio, with a fake Python reader in place of src/worker.py.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

const FAKE_WORKER: &str = r#"
import json, os, sys, time
calls = sys.argv[1]
for line in sys.stdin:
    request = json.loads(line)
    with open(calls, 'a') as log:
        print(json.dumps(request), file=log)
    name, args, rid = request['name'], request['args'], request['id']
    def reply(result):
        print(json.dumps({'id': rid, 'result': result}), flush=True)
    if name == 'kakao_send_message':
        if args.get('text') == 'slow':
            time.sleep(1)
        reply({'state': 'submitted'})
    elif name == 'kakao_status':
        if args.get('huge'):
            reply({'blob': '<' * 11000000})
        else:
            reply({'account': {'userId': 42}, 'pid': os.getpid()})
    elif name in ('kakao_read_messages', 'kakao_get_message'):
        if args.get('room_id') == 'slow':
            time.sleep(1)
        offset = args.get('offset', 0)
        reply({'messages': [{'message_id': str(offset + 1), 'room_id': args['room_id'], 'text': 'hi', 'sent_at': '2026-01-01T00:00:00+09:00',
                             'attachment': {'download_available': True, 'name': 'a.png'}, 'room_name': 'Room', 'type': 2}],
               'next_offset': offset + 1 if offset < 1 else None, 'scanned': 1.0})
    elif name == 'kakao_list_chats':
        reply({'chats': [{'room_id': '1:2', 'name': 'Room', 'last_updated_at': '2026-01-01', 'unread_count': 0, 'member_count': 3, 'name_source': 'title'}], 'next_offset': None})
    elif name == 'kakao_read_image':
        reply({'mime_type': 'image/png', 'bytes': 3, 'image': 'AAAA'})
    elif name == 'kakao_check_send':
        print(json.dumps({'id': rid, 'error': 'No such request.', 'code': 'not_found'}), flush=True)
    elif name == 'kakao_list_folders':
        os._exit(1)
    else:
        print(json.dumps({'id': rid, 'error': 'Unexpected worker call'}), flush=True)
"#;

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
    next: u64,
    dir: PathBuf,
}

fn temp_dir() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("kakaotalk-cli-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

impl Server {
    fn start(tunnel: bool) -> Server {
        let dir = temp_dir();
        let worker = dir.join("worker.py");
        let calls = dir.join("calls.jsonl");
        std::fs::write(&worker, FAKE_WORKER).unwrap();
        // The reader is started as `/usr/bin/python3 -u <path>`; a wrapper passes the call log path.
        let wrapper = dir.join("wrapper.py");
        std::fs::write(&wrapper, format!("import runpy, sys\nsys.argv = [{:?}, {:?}]\nrunpy.run_path({:?}, run_name='__main__')\n",
            worker.display().to_string(), calls.display().to_string(), worker.display().to_string())).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kakaotalk-mcp"));
        if tunnel {
            command.arg("--tunnel");
        }
        let mut child = command
            .env("KAKAOTALK_WORKER", &wrapper)
            .env("HOME", dir.join("home"))
            .env("KAKAOTALK_STATE_DIR", &dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if sender
                    .send(serde_json::from_str(&line).expect("server writes JSON lines"))
                    .is_err()
                {
                    return;
                }
            }
        });
        Server {
            stdin: child.stdin.take(),
            child,
            lines,
            next: 0,
            dir,
        }
    }

    fn write(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(format!("{message}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn response(&mut self, id: u64) -> Value {
        let response = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("a response");
        assert_eq!(response["id"], json!(id), "{response}");
        response
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.response(id)
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.call("tools/call", json!({"name": name, "arguments": arguments}))["result"].clone()
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn finish(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let status = self.child.wait().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
        status
    }
}

fn names(tools: &Value) -> Vec<String> {
    tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn tunnel_discovery_catalog_and_send_limits_match_the_node_server() {
    let mut server = Server::start(true);
    let discovery = server.call("server/discover", json!({}));
    assert_eq!(discovery["result"]["serverInfo"]["name"], "kakaotalk");
    assert_eq!(
        discovery["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-11-25"])
    );
    let instructions = discovery["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("attachment_paths")
            && !instructions.contains("File/photo sends use prepared plans")
    );
    let listed = server.call(
        "tools/list",
        json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}),
    );
    assert_eq!(listed["result"]["resultType"], "complete");
    let tools = listed["result"]["tools"].clone();
    assert_eq!(tools.as_array().unwrap().len(), 17);
    let find = |name: &str| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()
            .clone()
    };
    assert!(names(&tools).iter().all(|n| !n.starts_with("kakao_")));
    assert_eq!(
        find("begin_message_send")["annotations"]["idempotentHint"],
        false
    );
    assert_eq!(find("send_message")["annotations"]["readOnlyHint"], false);
    assert_eq!(
        find("send_message")["inputSchema"]["properties"]["attachment_paths"]["maxItems"],
        10
    );
    assert!(
        find("prepare_message_send")["description"]
            .as_str()
            .unwrap()
            .contains("never opens an app or sends")
    );
    assert_eq!(
        find("send_message")["execution"],
        json!({"taskSupport": "forbidden"})
    );
    // A legacy (non-modern) list is not wrapped.
    assert!(
        server.call("tools/list", json!({}))["result"]
            .get("resultType")
            .is_none()
    );

    let args = json!({"request_id": "mock-text-send-01", "room_id": "1:0", "text": "Synthetic text", "user_authorized": true});
    let claim = json!({"request_id": "mock-text-send-01", "prepare_token": "0".repeat(64), "recipient_fingerprint": "0".repeat(64)});
    assert_eq!(server.tool("begin_message_send", claim)["isError"], true);
    let mut unauthorized = args.clone();
    unauthorized["user_authorized"] = json!(false);
    assert_eq!(server.tool("send_message", unauthorized)["isError"], true);
    let mut blank = args.clone();
    blank["room_title_hint"] = json!("   ");
    assert_eq!(server.tool("send_message", blank)["isError"], true);
    assert!(server.calls().is_empty());
    assert_eq!(
        server.tool("send_message", args.clone())["structuredContent"],
        json!({"state": "submitted"})
    );
    let mut hinted = args.clone();
    hinted["request_id"] = json!("mock-text-send-02");
    hinted["room_title_hint"] = json!("24");
    assert_eq!(
        server.tool("send_message", hinted.clone())["structuredContent"],
        json!({"state": "submitted"})
    );
    let files = json!({"request_id": "mock-file-send-01", "room_id": "1:0", "attachment_paths": ["/tmp/b.pdf", "/tmp/a.png"], "user_authorized": true});
    for rejected in [
        json!({"request_id": "mock-file-send-01", "room_id": "1:0", "attachment_paths": [], "user_authorized": true}),
        json!({"request_id": "mock-file-send-01", "room_id": "1:0", "attachment_paths": vec!["/tmp/a.png"; 11], "user_authorized": true}),
        json!({"request_id": "mock-file-send-01", "room_id": "1:0", "attachment_paths": ["relative.png"], "user_authorized": true}),
        json!({"request_id": "mock-empty-send-1", "room_id": "1:0", "user_authorized": true}),
        json!({"request_id": "mock-file-send-01", "room_id": "1:0", "attachment_path": "/tmp/a.png", "user_authorized": true}),
    ] {
        assert_eq!(server.tool("send_message", rejected)["isError"], true);
    }
    assert_eq!(
        server.tool("send_message", files.clone())["structuredContent"],
        json!({"state": "submitted"})
    );
    let mut captioned = files.clone();
    captioned["request_id"] = json!("mock-file-send-02");
    captioned["text"] = json!("caption");
    let modern = server.call("tools/call", json!({"name": "send_message", "arguments": captioned, "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}));
    assert_eq!(modern["result"]["resultType"], "complete");
    assert_eq!(
        modern["result"]["structuredContent"],
        json!({"state": "submitted"})
    );
    let dispatched: Vec<Value> = server
        .calls()
        .into_iter()
        .map(|c| json!({"name": c["name"], "args": c["args"]}))
        .collect();
    assert_eq!(
        dispatched,
        vec![
            json!({"name": "kakao_send_message", "args": args}),
            json!({"name": "kakao_send_message", "args": hinted}),
            json!({"name": "kakao_send_message", "args": files}),
            json!({"name": "kakao_send_message", "args": captioned})
        ]
    );
    assert!(server.finish().success());
}

#[test]
fn stdio_mode_negotiates_lists_legacy_names_and_reports_sdk_errors() {
    let mut server = Server::start(false);
    let init = server.call("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}));
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        init["result"]["capabilities"],
        json!({"tools": {"listChanged": true}})
    );
    let init = server.call("initialize", json!({"protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}));
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    server.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    assert_eq!(server.call("ping", json!({}))["result"], json!({}));
    let tools = server.call("tools/list", json!({}))["result"]["tools"].clone();
    let listed = names(&tools);
    assert_eq!(listed.len(), 15);
    assert!(
        listed.contains(&"kakao_send_message".to_string())
            && !listed.contains(&"prepare_chat_attachment".to_string())
    );
    assert_eq!(
        server.call("server/discover", json!({}))["error"],
        json!({"code": -32601, "message": "Method not found"})
    );
    let missing = server.tool("send_message", json!({}));
    assert_eq!(
        missing,
        json!({"content": [{"type": "text", "text": "MCP error -32602: Tool send_message not found"}], "isError": true})
    );
    let invalid = server.tool(
        "kakao_send_message",
        json!({"request_id": "short", "room_id": "1:0", "text": "x", "user_authorized": true}),
    );
    assert_eq!(
        invalid["content"][0]["text"],
        "MCP error -32602: Input validation error: Invalid arguments for tool kakao_send_message: Invalid string: must match pattern /^[A-Za-z0-9_-]{8,100}$/ at request_id"
    );
    // A reader error reaches the caller verbatim with its code; a read reports no local effect.
    let error = server.tool("kakao_check_send", json!({"request_id": "abcdefgh"}));
    assert_eq!(
        error,
        json!({"isError": true, "content": [{"type": "text", "text": "No such request."}],
        "structuredContent": {"error": {"code": "not_found", "retryable": false, "stage": "completed", "effect": "none"}}})
    );
    // A reader crash during a read reports a retryable interruption and the next read starts a fresh reader.
    let crashed = server.tool("kakao_list_folders", json!({}));
    assert_eq!(
        crashed["structuredContent"]["error"],
        json!({"code": "worker_crashed", "retryable": true, "stage": "running", "effect": "none"})
    );
    assert_eq!(
        crashed["content"][0]["text"],
        "The local KakaoTalk reader stopped unexpectedly. Retry the read if still needed."
    );
    let effect = server.tool(
        "kakao_send_message",
        json!({"request_id": "abcdefgh", "room_id": "1:0", "text": "x", "user_authorized": true}),
    );
    assert_eq!(
        effect["structuredContent"]["error"]["code"],
        "worker_recovering"
    );
    assert!(
        effect["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Call kakao_status first")
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        server.tool("kakao_status", json!({}))["structuredContent"]["account"]["userId"],
        42
    );
    // Invalid JSON and non-JSON-RPC lines are ignored.
    server
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"not json\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"extra\":1}\n")
        .unwrap();
    assert_eq!(server.call("ping", json!({}))["result"], json!({}));
    assert!(server.finish().success());
}

#[test]
fn chat_tools_page_with_bound_cursors_and_map_reader_rows() {
    let mut server = Server::start(true);
    let first = server.tool("list_chat_messages", json!({"room_id": "1:2", "limit": 1}));
    let page = &first["structuredContent"];
    assert_eq!(page["has_more"], true);
    assert_eq!(page["scanned"], 1);
    assert_eq!(
        page["messages"][0],
        json!({"message_id": "1", "room_ids": ["1:2"], "text": "hi", "body_unavailable": false,
        "sent_at": "2026-01-01T00:00:00+09:00", "is_from_me": false, "sender": null,
        "attachments": [{"attachment_id": "0", "name": "a.png", "mime_type": null, "size_bytes": null}], "details": {"room_name": "Room", "type": 2}})
    );
    let cursor = page["next_cursor"].clone();
    let second = server.tool(
        "list_chat_messages",
        json!({"room_id": "1:2", "limit": 1, "cursor": cursor}),
    );
    assert_eq!(second["structuredContent"]["has_more"], false);
    assert_eq!(second["structuredContent"]["next_cursor"], Value::Null);
    let calls = server.calls();
    assert_eq!(
        calls[1]["args"],
        json!({"limit": 1, "room_id": "1:2", "offset": 1})
    );
    let mismatch = server.tool(
        "list_chat_messages",
        json!({"room_id": "9:9", "limit": 1, "cursor": cursor}),
    );
    assert_eq!(mismatch["isError"], true);
    assert_eq!(
        mismatch["structuredContent"]["error"],
        json!({"code": "invalid_cursor", "retryable": false})
    );
    assert_eq!(server.calls().len(), 2);
    let rooms = server.tool("list_chat_rooms", json!({}));
    assert_eq!(
        rooms["structuredContent"]["rooms"][0],
        json!({"room_id": "1:2", "name": "Room", "last_message_at": "2026-01-01",
        "details": {"name_source": "title", "unread_count": 0, "member_count": 3}})
    );
    let image = server.tool(
        "read_image",
        json!({"room_id": "1:2", "message_id": "1", "attachment_id": "0"}),
    );
    assert_eq!(
        image["content"][1],
        json!({"type": "image", "data": "AAAA", "mimeType": "image/png"})
    );
    assert_eq!(
        image["structuredContent"],
        json!({"mime_type": "image/png", "bytes": 3})
    );
    let message = server.tool(
        "get_chat_message",
        json!({"room_id": "1:2", "message_id": "1"}),
    );
    assert_eq!(message["structuredContent"]["message"]["message_id"], "1");
    assert_eq!(server.calls().last().unwrap()["args"]["limit"], 1);
    let list = server.call("events/list", json!({}));
    assert_eq!(list["result"]["events"].as_array().unwrap().len(), 2);
    let recent = server.tool("list_recent_events", json!({}));
    assert_eq!(
        recent["structuredContent"],
        json!({"events":[],"has_more":false})
    );
    assert!(server.finish().success());
}

#[test]
fn cancellation_suppresses_the_reply_and_restarts_the_reader() {
    let mut server = Server::start(true);
    let slow = server.send(
        "tools/call",
        json!({"name": "list_chat_messages", "arguments": {"room_id": "slow"}}),
    );
    // Cancel once the reader has the request.
    while server.calls().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    server.write(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": slow, "reason": "user"}}));
    // The cancelled read gets no reply; the next request is answered by a fresh reader.
    let status = server.tool("get_connection_status", json!({}));
    assert_eq!(status["structuredContent"]["account"]["userId"], 42);
    let calls = server.calls();
    assert_eq!(calls.len(), 2);
    assert_ne!(status["structuredContent"]["pid"], Value::Null);
    assert!(server.finish().success());
}

#[test]
fn oversized_tool_results_are_replaced_with_the_effect_class() {
    let mut server = Server::start(true);
    let small = server.tool("get_connection_status", json!({}));
    assert!(small.get("isError").is_none());
    std::fs::write(
        server.dir.join("worker.py"),
        FAKE_WORKER.replace("if args.get('huge'):", "if True:"),
    )
    .unwrap();
    // The worker file is read at reader start; stop the reader by crashing it, then read again.
    let _ = server.tool("list_chat_folders", json!({}));
    std::thread::sleep(Duration::from_millis(400));
    let big = server.tool("get_connection_status", json!({}));
    assert_eq!(big["isError"], true);
    assert_eq!(
        big["structuredContent"]["error"],
        json!({"code": "too_large", "retryable": false, "stage": "response", "effect": "none"})
    );
    assert_eq!(
        big["content"][0]["text"],
        "The response exceeds the tunnel size budget and was not sent. Request a smaller page."
    );
    assert!(server.finish().success());
}

#[test]
fn end_of_input_answers_in_flight_work_and_stops_the_reader() {
    let mut server = Server::start(false);
    let status = server.tool("kakao_status", json!({}));
    let pid = status["structuredContent"]["pid"].as_i64().unwrap() as i32;
    let id = server.send("tools/call", json!({"name": "kakao_send_message", "arguments": {"request_id": "abcdefgh", "room_id": "1:0", "text": "slow", "user_authorized": true}}));
    std::thread::sleep(Duration::from_millis(200));
    drop(server.stdin.take());
    let reply = server.response(id);
    assert_eq!(
        reply["result"]["structuredContent"]["error"],
        json!({"code": "worker_closed", "retryable": false, "stage": "running", "effect": "unknown"})
    );
    let status = server.child.wait().unwrap();
    assert!(status.success());
    assert!(!alive(pid), "reader {pid} still running");
    let _ = std::fs::remove_dir_all(&server.dir);
}

fn alive(pid: i32) -> bool {
    Path::new("/bin/kill").exists()
        && Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
}

#[test]
fn staging_keeps_the_filename_and_never_sends() {
    let mut server = Server::start(true);
    let args = json!({
        "filename":"보고서.txt",
        "content_base64":"YWJj",
        "sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    });
    let first = server.tool("prepare_chat_attachment", args.clone());
    let staged = &first["structuredContent"];
    assert_eq!(staged["sent"], false);
    let path = Path::new(staged["path"].as_str().unwrap());
    assert!(path.starts_with(server.dir.join("home").canonicalize().unwrap()));
    assert_eq!(path.file_name().unwrap(), "보고서.txt");
    assert_eq!(std::fs::read(path).unwrap(), b"abc");
    assert_eq!(server.tool("prepare_chat_attachment", args.clone()), first);
    let mut invalid = args;
    invalid["content_base64"] = json!("YWJk");
    assert_eq!(
        server.tool("prepare_chat_attachment", invalid)["isError"],
        true
    );
    assert_eq!(std::fs::read(path).unwrap(), b"abc");
    assert!(server.calls().is_empty());
    assert!(server.finish().success());
}
