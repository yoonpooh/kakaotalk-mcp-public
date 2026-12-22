//! KakaoTalk MCP server: stdio, or `--tunnel` for the hosted tunnel. Reads use a serial JSONL worker.
mod catalog;
mod chat_tools;
mod envelope;
mod js;
mod schema;
mod server;
mod worker;

use kakaotalk_mcp::staging;
mod event_service;
use event_service::EventService;
use server::Server;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use worker::{Config, Worker};

/// The SDK stdio transport's read buffer bound.
const MAX_INPUT_BUFFER: usize = 10 * 1024 * 1024;
const EVENT_TICK: Duration = Duration::from_secs(15);

/// The Python reader the Node bundle ran: `src/worker.py` of the checkout holding this binary.
fn worker_path() -> PathBuf {
    if let Some(path) = std::env::var_os("KAKAOTALK_WORKER") {
        return path.into();
    }
    // Installed binaries live in bin/, test builds under target/{debug,release}.
    // Never walk unrelated parent folders looking for executable Python code.
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .expect("server path");
    let dir = exe.parent().expect("server directory");
    let parent = dir.parent().expect("project directory");
    let root = if parent.ends_with("target") && (dir.ends_with("debug") || dir.ends_with("release"))
    {
        parent.parent().expect("cargo project")
    } else {
        parent
    };
    root.join("src/worker.py")
}

async fn read_input(server: Arc<Server>) {
    let mut stdin = tokio::io::stdin();
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = match stdin.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let mut start = 0;
        for end in memchr::memchr_iter(b'\n', &chunk[..read]) {
            if buffer.len() + end - start > MAX_INPUT_BUFFER {
                eprintln!("kakaotalk-mcp: input line too large");
                return;
            }
            let part = &chunk[start..end];
            let line = if buffer.is_empty() {
                part
            } else {
                buffer.extend_from_slice(part);
                &buffer[..]
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            server.receive_line(&String::from_utf8_lossy(line));
            buffer.clear();
            start = end + 1;
        }
        if buffer.len() + read - start > MAX_INPUT_BUFFER {
            eprintln!("kakaotalk-mcp: input line too large");
            return;
        }
        buffer.extend_from_slice(&chunk[start..read]);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let tunnel = std::env::args().skip(1).any(|arg| arg == "--tunnel");
    let worker = Worker::new(Config::new(
        "/usr/bin/python3",
        vec!["-u".into(), worker_path().into_os_string()],
    ));
    let (out, mut outgoing) = mpsc::unbounded_channel::<serde_json::Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = outgoing.recv().await {
            let mut bytes = serde_json::to_vec(&message).expect("serializable");
            bytes.push(b'\n');
            if stdout.write_all(&bytes).await.is_err() || stdout.flush().await.is_err() {
                return;
            }
        }
    });
    let events =
        Arc::new(EventService::new(tunnel, worker.clone()).expect("Could not open event store"));
    let server = Server::new(tunnel, worker, events, out);
    if tunnel {
        let events = server.events().clone();
        tokio::spawn(async move {
            let mut ticks =
                tokio::time::interval_at(tokio::time::Instant::now() + EVENT_TICK, EVENT_TICK);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                events.tick().await;
            }
        });
    }
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = read_input(server.clone()) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    server.close().await;
    drop(server);
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
    std::process::exit(0);
}
