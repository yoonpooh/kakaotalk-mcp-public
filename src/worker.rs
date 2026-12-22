//! One Python reader at a time, fed one JSONL request at a time (port of serial-worker.mjs).
//!
//! Each job is queued, dispatched to the single child, and settled exactly once. Only pure reads may start a
//! replacement child after a failure; an interrupted effect reports an unknown local effect and is never retried.
use crate::catalog::pure_read;
use crate::js::normalize_numbers;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The reader could not run the request, or it was interrupted (`WorkerError`).
    Worker(Value),
    /// The reader answered with an error (`WorkerReplyError`).
    Reply { message: String, detail: Value },
}

impl Failure {
    pub fn detail(&self) -> &Value {
        match self {
            Failure::Worker(detail) | Failure::Reply { detail, .. } => detail,
        }
    }
}

pub type Reply = Result<Value, Failure>;

// Worker deadline per operation. A direct send allows Sparekey unlock, the 90 s helper preflight, one 30 s text
// submission and cache confirmation. Each attachment, and a caption sent after attachments, adds a recipient
// recheck, a 40 s helper part and a 20 s cache confirmation.
pub const BASE_TIMEOUT_MS: u64 = 110_000;
pub const SEND_TIMEOUT_MS: u64 = 170_000;
pub const PART_TIMEOUT_MS: u64 = 65_000;

pub fn operation_timeout(op: &str, args: &Value) -> Duration {
    if op != "kakao_send_message" {
        return Duration::from_millis(BASE_TIMEOUT_MS);
    }
    let files = args
        .get("attachment_paths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len) as u64;
    let parts = if files > 0 {
        files + u64::from(args.get("text").is_some())
    } else {
        0
    };
    Duration::from_millis(SEND_TIMEOUT_MS + PART_TIMEOUT_MS * parts)
}

pub struct Config {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub timeout: fn(&str, &Value) -> Duration,
    pub max_queue: usize,
    pub max_line_bytes: usize,
    pub kill_grace: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub circuit_failures: u32,
    pub circuit_open: Duration,
}

impl Config {
    pub fn new(program: impl Into<OsString>, args: Vec<OsString>) -> Self {
        Config {
            program: program.into(),
            args,
            timeout: operation_timeout,
            max_queue: 16,
            max_line_bytes: 16 * 1024 * 1024,
            kill_grace: Duration::from_secs(5),
            backoff_base: Duration::from_millis(250),
            backoff_max: Duration::from_secs(8),
            circuit_failures: 5,
            circuit_open: Duration::from_secs(60),
        }
    }
}

struct Job {
    id: u64,
    op: String,
    args: Value,
    read: bool,
    reply: Option<oneshot::Sender<Reply>>,
    dispatched: bool,
    deadline: Instant,
    timer: Option<JoinHandle<()>>,
    watcher: Option<JoinHandle<()>>,
}

struct Child {
    generation: u64,
    pid: i32,
    exited: bool,
    stdin: mpsc::UnboundedSender<Vec<u8>>,
    line: Vec<u8>,
}

struct State {
    queue: VecDeque<Job>,
    active: Option<Job>,
    child: Option<Child>,
    retiring: HashMap<u64, Option<JoinHandle<()>>>,
    generation: u64,
    sequence: u64,
    closed: bool,
    failures: u32,
    recovering: bool,
    retry_at: Instant,
    wake_timer: Option<JoinHandle<()>>,
}

struct Shared {
    config: Config,
    state: Mutex<State>,
    drained: Notify,
}

#[derive(Clone)]
pub struct Worker {
    shared: Arc<Shared>,
}

fn not_started(code: &str, stage: &str, retry_after: Option<Duration>) -> Failure {
    let mut detail = Map::new();
    detail.insert("code".into(), json!(code));
    detail.insert("retryable".into(), json!(code != "worker_closed"));
    detail.insert("stage".into(), json!(stage));
    detail.insert("effect".into(), json!("none"));
    if let Some(after) = retry_after {
        detail.insert("retry_after_ms".into(), json!(after.as_millis() as u64));
    }
    Failure::Worker(Value::Object(detail))
}

fn interrupted(code: &str, read: bool) -> Failure {
    Failure::Worker(
        json!({"code": code, "retryable": read && code != "worker_closed", "stage": "running",
        "effect": if read { "none" } else { "unknown" }}),
    )
}

fn reply_code(code: Option<&Value>) -> String {
    match code.and_then(Value::as_str) {
        Some(c)
            if (1..=40).contains(&c.len())
                && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            c.to_string()
        }
        _ => "operation_failed".into(),
    }
}

fn signal_group(pid: i32, signal: i32) {
    if pid <= 0 {
        return;
    }
    // SAFETY: kill(2) on the child's own process group; failure only means the group is already gone.
    unsafe {
        libc::kill(-pid, signal);
    }
}

fn settle(job: &mut Job, outcome: Reply, active: bool) {
    let Some(reply) = job.reply.take() else {
        return;
    };
    if let Some(watcher) = job.watcher.take() {
        watcher.abort();
    }
    if !active && let Some(timer) = job.timer.take() {
        timer.abort();
    }
    let _ = reply.send(outcome);
}

fn clear_timer(job: &mut Job) {
    if let Some(timer) = job.timer.take() {
        timer.abort();
    }
}

impl Worker {
    pub fn new(config: Config) -> Self {
        let state = State {
            queue: VecDeque::new(),
            active: None,
            child: None,
            retiring: HashMap::new(),
            generation: 0,
            sequence: 0,
            closed: false,
            failures: 0,
            recovering: false,
            retry_at: Instant::now(),
            wake_timer: None,
        };
        Worker {
            shared: Arc::new(Shared {
                config,
                state: Mutex::new(state),
                drained: Notify::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run one operation. A cancelled token settles the job as `cancelled`; a started effect keeps its deadline.
    pub async fn run(&self, op: &str, args: Value, cancel: Option<CancellationToken>) -> Reply {
        let receiver = {
            let mut st = self.lock();
            let read = pure_read(op);
            let config = &self.shared.config;
            let now = Instant::now();
            if st.closed {
                return Err(not_started("worker_closed", "admission", None));
            }
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(not_started("cancelled", "admission", None));
            }
            if st.recovering && !read {
                return Err(not_started("worker_recovering", "admission", None));
            }
            if st.recovering && st.failures >= config.circuit_failures && now < st.retry_at {
                return Err(not_started(
                    "worker_unavailable",
                    "admission",
                    Some(st.retry_at - now),
                ));
            }
            if st.queue.len() >= config.max_queue {
                return Err(not_started("queue_full", "admission", None));
            }
            let deadline = now + (config.timeout)(op, &args);
            if deadline <= now {
                return Err(not_started("queue_timeout", "admission", None));
            }
            st.sequence += 1;
            let id = st.sequence;
            let (sender, receiver) = oneshot::channel();
            let worker = self.clone();
            let timer = tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                worker.expire(id);
            });
            let watcher = cancel.map(|token| {
                let worker = self.clone();
                tokio::spawn(async move {
                    token.cancelled().await;
                    worker.cancel(id);
                })
            });
            st.queue.push_back(Job {
                id,
                op: op.to_string(),
                args,
                read,
                reply: Some(sender),
                dispatched: false,
                deadline,
                timer: Some(timer),
                watcher,
            });
            self.pump(&mut st);
            receiver
        };
        receiver
            .await
            .unwrap_or_else(|_| Err(not_started("worker_closed", "queued", None)))
    }

    /// Stop the child, fail queued work, and wait until every retiring child has exited or been killed.
    pub async fn close(&self) {
        {
            let mut st = self.lock();
            if !st.closed {
                st.closed = true;
                if let Some(timer) = st.wake_timer.take() {
                    timer.abort();
                }
                let job = st.active.take();
                self.retire(&mut st);
                if let Some(mut job) = job {
                    clear_timer(&mut job);
                    let read = job.read;
                    settle(&mut job, Err(interrupted("worker_closed", read)), false);
                }
                for mut job in std::mem::take(&mut st.queue) {
                    settle(
                        &mut job,
                        Err(not_started("worker_closed", "queued", None)),
                        false,
                    );
                }
            }
        }
        loop {
            let notified = self.shared.drained.notified();
            if self.lock().retiring.is_empty() {
                return;
            }
            notified.await;
        }
    }

    fn release(&self, st: &mut State, generation: u64) {
        if let Some(timer) = st.retiring.remove(&generation) {
            if let Some(timer) = timer {
                timer.abort();
            }
            if st.retiring.is_empty() {
                self.shared.drained.notify_waiters();
            }
        }
    }

    fn retire(&self, st: &mut State) {
        let Some(old) = st.child.take() else { return };
        signal_group(old.pid, libc::SIGTERM);
        if old.exited {
            return;
        }
        let worker = self.clone();
        let (pid, generation, grace) = (old.pid, old.generation, self.shared.config.kill_grace);
        let timer = tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            signal_group(pid, libc::SIGKILL);
            let mut st = worker.lock();
            worker.release(&mut st, generation);
        });
        st.retiring.insert(generation, Some(timer));
    }

    fn schedule(&self, st: &mut State) {
        if st.closed || st.wake_timer.is_some() || st.queue.is_empty() {
            return;
        }
        let worker = self.clone();
        let retry_at = st.retry_at;
        st.wake_timer = Some(tokio::spawn(async move {
            tokio::time::sleep_until(retry_at).await;
            let mut st = worker.lock();
            st.wake_timer = None;
            worker.pump(&mut st);
        }));
    }

    fn failed(&self, st: &mut State) {
        let config = &self.shared.config;
        st.failures += 1;
        st.recovering = true;
        let open = st.failures >= config.circuit_failures;
        let delay = if open {
            config.circuit_open
        } else {
            config
                .backoff_base
                .saturating_mul(1u32 << (st.failures - 1).min(20))
                .min(config.backoff_max)
        };
        st.retry_at = Instant::now() + delay;
        let retry_at = st.retry_at;
        let (keep, drop): (VecDeque<Job>, VecDeque<Job>) = std::mem::take(&mut st.queue)
            .into_iter()
            .partition(|job| job.read && !open);
        st.queue = keep;
        for mut job in drop {
            let failure = if job.read {
                not_started(
                    "worker_unavailable",
                    "queued",
                    Some(retry_at.saturating_duration_since(Instant::now())),
                )
            } else {
                not_started("worker_recovering", "queued", None)
            };
            settle(&mut job, Err(failure), false);
        }
        self.schedule(st);
    }

    fn fail_child(&self, st: &mut State, generation: u64, code: &str) {
        if st.closed || st.child.as_ref().map(|c| c.generation) != Some(generation) {
            return;
        }
        let job = st.active.take();
        self.retire(st);
        if let Some(mut job) = job {
            clear_timer(&mut job);
            let read = job.read;
            settle(&mut job, Err(interrupted(code, read)), false);
        }
        self.failed(st);
    }

    fn answer(&self, st: &mut State, generation: u64, line: &[u8]) {
        let reply: Option<Value> = serde_json::from_str(&String::from_utf8_lossy(line)).ok();
        let valid = match (st.active.as_ref(), reply.as_ref()) {
            (Some(job), Some(Value::Object(reply))) => {
                reply.get("id").and_then(Value::as_f64) == Some(job.id as f64)
                    && reply.get("error").is_some_and(Value::is_string)
                        != reply.contains_key("result")
            }
            _ => false,
        };
        if !valid {
            return self.fail_child(st, generation, "worker_protocol");
        }
        let mut job = st.active.take().expect("checked above");
        let Some(Value::Object(mut reply)) = reply else {
            unreachable!()
        };
        clear_timer(&mut job);
        st.failures = 0;
        st.recovering = false;
        let outcome = match reply.remove("error") {
            Some(Value::String(message)) => {
                let detail = json!({"code": reply_code(reply.get("code")), "retryable": false, "stage": "completed",
                    "effect": if job.read { "none" } else { "unknown" }});
                Err(Failure::Reply { message, detail })
            }
            _ => Ok(normalize_numbers(
                reply.remove("result").unwrap_or(Value::Null),
            )),
        };
        settle(&mut job, outcome, false);
        self.pump(st);
    }

    fn receive(&self, st: &mut State, generation: u64, chunk: &[u8]) {
        let max = self.shared.config.max_line_bytes;
        let current = |st: &State| st.child.as_ref().map(|c| c.generation) == Some(generation);
        let mut start = 0;
        while current(st) {
            let Some(offset) = chunk[start..].iter().position(|&b| b == b'\n') else {
                break;
            };
            let end = start + offset;
            let child = st.child.as_mut().expect("current child");
            child.line.extend_from_slice(&chunk[start..end]);
            start = end + 1;
            if child.line.len() > max {
                return self.fail_child(st, generation, "worker_protocol");
            }
            let line = std::mem::take(&mut child.line);
            self.answer(st, generation, &line);
        }
        if !current(st) || start == chunk.len() {
            return;
        }
        let child = st.child.as_mut().expect("current child");
        child.line.extend_from_slice(&chunk[start..]);
        if child.line.len() > max {
            self.fail_child(st, generation, "worker_protocol");
        }
    }

    fn start(&self, st: &mut State) -> bool {
        st.generation += 1;
        let generation = st.generation;
        let config = &self.shared.config;
        let mut command = Command::new(&config.program);
        command
            .args(&config.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        // SAFETY: setsid(2) is async-signal-safe. The reader leads its own group so a stop reaches its helpers too.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut process = match command.spawn() {
            Ok(process) => process,
            Err(_) => {
                self.failed(st);
                return false;
            }
        };
        let pid = process.id().map_or(0, |id| id as i32);
        let mut stdin = process.stdin.take().expect("piped stdin");
        let mut stdout = process.stdout.take().expect("piped stdout");
        let (sender, mut lines) = mpsc::unbounded_channel::<Vec<u8>>();
        let worker = self.clone();
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(&line).await.is_err() {
                    let mut st = worker.lock();
                    worker.fail_child(&mut st, generation, "worker_write_failed");
                    return;
                }
            }
        });
        let worker = self.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 64 * 1024];
            while let Ok(read) = stdout.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let mut st = worker.lock();
                worker.receive(&mut st, generation, &buffer[..read]);
            }
        });
        let worker = self.clone();
        tokio::spawn(async move {
            let _ = process.wait().await;
            let mut st = worker.lock();
            if let Some(child) = st.child.as_mut().filter(|c| c.generation == generation) {
                child.exited = true;
            }
            worker.release(&mut st, generation);
            worker.fail_child(&mut st, generation, "worker_crashed");
        });
        st.child = Some(Child {
            generation,
            pid,
            exited: false,
            stdin: sender,
            line: Vec::new(),
        });
        true
    }

    fn dispatch(&self, st: &mut State) {
        let Some(mut job) = st.queue.pop_front() else {
            return;
        };
        if Instant::now() >= job.deadline {
            settle(
                &mut job,
                Err(not_started("queue_timeout", "queued", None)),
                false,
            );
            return self.pump(st);
        }
        job.dispatched = true;
        let mut line = serde_json::to_vec(&json!({"id": job.id, "name": job.op, "args": job.args}))
            .expect("serializable");
        line.push(b'\n');
        st.active = Some(job);
        let child = st.child.as_ref().expect("dispatch needs a child");
        let generation = child.generation;
        if child.stdin.send(line).is_err() {
            self.fail_child(st, generation, "worker_write_failed");
        }
    }

    fn pump(&self, st: &mut State) {
        if st.closed || st.active.is_some() || st.queue.is_empty() {
            return;
        }
        if st.child.is_some() {
            return self.dispatch(st);
        }
        if st.recovering {
            let (keep, drop): (VecDeque<Job>, VecDeque<Job>) = std::mem::take(&mut st.queue)
                .into_iter()
                .partition(|job| job.read);
            st.queue = keep;
            for mut job in drop {
                settle(
                    &mut job,
                    Err(not_started("worker_recovering", "queued", None)),
                    false,
                );
            }
            if st.queue.is_empty() {
                return;
            }
            if Instant::now() < st.retry_at {
                return self.schedule(st);
            }
        }
        if self.start(st) {
            self.pump(st);
        }
    }

    fn expire(&self, id: u64) {
        let mut st = self.lock();
        if st.active.as_ref().is_some_and(|job| job.id == id) {
            let generation = st.child.as_ref().map_or(0, |c| c.generation);
            return self.fail_child(&mut st, generation, "execution_timeout");
        }
        if let Some(index) = st.queue.iter().position(|job| job.id == id) {
            let mut job = st.queue.remove(index).expect("index in range");
            settle(
                &mut job,
                Err(not_started("queue_timeout", "queued", None)),
                false,
            );
        }
    }

    fn cancel(&self, id: u64) {
        let mut st = self.lock();
        if let Some(index) = st.queue.iter().position(|job| job.id == id) {
            let mut job = st.queue.remove(index).expect("index in range");
            return settle(
                &mut job,
                Err(not_started("cancelled", "queued", None)),
                false,
            );
        }
        let Some(job) = st
            .active
            .as_mut()
            .filter(|job| job.id == id && job.reply.is_some())
        else {
            return;
        };
        if !job.read {
            // The child finishes a started local effect; its reply is discarded and its deadline still applies.
            return settle(job, Err(interrupted("cancelled", false)), true);
        }
        // A deliberate interrupt adds no failure or backoff, but the replacement child must still start with a read.
        self.retire(&mut st);
        let mut job = st.active.take().expect("active job");
        clear_timer(&mut job);
        st.recovering = true;
        settle(&mut job, Err(interrupted("cancelled", true)), false);
        self.pump(&mut st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(body: &str) -> (tempdir::Dir, Config) {
        let dir = tempdir::Dir::new();
        let path = dir.path.join("worker.py");
        std::fs::write(&path, format!("import json, sys, time, os\n{body}")).unwrap();
        let config = Config::new("/usr/bin/python3", vec!["-u".into(), path.into_os_string()]);
        (dir, config)
    }

    const ECHO: &str = "for line in sys.stdin:\n    r = json.loads(line)\n    a = r['args']\n    if a.get('sleep'): time.sleep(a['sleep'])\n    if a.get('exit'): os._exit(3)\n    if a.get('garbage'): print('nope', flush=True); continue\n    if a.get('fail'): print(json.dumps({'id': r['id'], 'error': 'boom', 'code': a['fail']}), flush=True); continue\n    print(json.dumps({'id': r['id'], 'result': {'op': r['name'], 'pid': os.getpid(), 'n': 2.0}}), flush=True)\n";

    #[tokio::test]
    async fn answers_in_order_and_maps_reply_errors() {
        let (_dir, config) = script(ECHO);
        let worker = Worker::new(config);
        let ok = worker.run("kakao_status", json!({}), None).await.unwrap();
        assert_eq!(ok["op"], "kakao_status");
        assert_eq!(serde_json::to_string(&ok["n"]).unwrap(), "2");
        let error = worker
            .run("kakao_send_message", json!({"fail": "Bad Code"}), None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            Failure::Reply {
                message: "boom".into(),
                detail: json!({"code": "operation_failed", "retryable": false, "stage": "completed", "effect": "unknown"})
            }
        );
        let error = worker
            .run("kakao_status", json!({"fail": "not_found"}), None)
            .await
            .unwrap_err();
        assert_eq!(error.detail()["code"], "not_found");
        assert_eq!(error.detail()["effect"], "none");
        worker.close().await;
        assert_eq!(
            worker
                .run("kakao_status", json!({}), None)
                .await
                .unwrap_err()
                .detail()["code"],
            "worker_closed"
        );
    }

    #[tokio::test]
    async fn a_crash_blocks_effects_until_a_read_succeeds() {
        let (_dir, mut config) = script(ECHO);
        config.backoff_base = Duration::from_millis(20);
        let worker = Worker::new(config);
        let first = worker
            .run("kakao_status", json!({"exit": true}), None)
            .await
            .unwrap_err();
        assert_eq!(first, interrupted("worker_crashed", true));
        let effect = worker
            .run("kakao_send_message", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(effect.detail()["code"], "worker_recovering");
        assert_eq!(effect.detail()["stage"], "admission");
        worker.run("kakao_status", json!({}), None).await.unwrap();
        worker
            .run("kakao_send_message", json!({}), None)
            .await
            .unwrap();
        let garbage = worker
            .run("kakao_send_message", json!({"garbage": true}), None)
            .await
            .unwrap_err();
        assert_eq!(garbage, interrupted("worker_protocol", false));
        worker.close().await;
    }

    #[tokio::test]
    async fn deadlines_and_cancellation() {
        let (_dir, mut config) = script(ECHO);
        config.timeout = |_, args| {
            Duration::from_millis(args.get("deadline").and_then(Value::as_u64).unwrap_or(5000))
        };
        config.backoff_base = Duration::from_millis(1);
        let worker = Worker::new(config);
        let timed_out = worker
            .run("kakao_status", json!({"sleep": 5, "deadline": 200}), None)
            .await
            .unwrap_err();
        assert_eq!(timed_out, interrupted("execution_timeout", true));
        // A cancelled read stops its reader; the next read starts a fresh one.
        let token = CancellationToken::new();
        let pending = {
            let w = worker.clone();
            let t = token.clone();
            tokio::spawn(async move { w.run("kakao_status", json!({"sleep": 5}), Some(t)).await })
        };
        let queued = {
            let w = worker.clone();
            let t = CancellationToken::new();
            t.cancel();
            tokio::spawn(async move { w.run("kakao_status", json!({}), Some(t)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
        assert_eq!(
            pending.await.unwrap().unwrap_err(),
            interrupted("cancelled", true)
        );
        assert_eq!(
            queued.await.unwrap().unwrap_err().detail()["stage"],
            "admission"
        );
        let before = worker.run("kakao_status", json!({}), None).await.unwrap()["pid"].clone();
        // A cancelled effect settles at once, but its child keeps running and the next job waits for it.
        let token = CancellationToken::new();
        let effect = {
            let w = worker.clone();
            let t = token.clone();
            tokio::spawn(async move {
                w.run("kakao_send_message", json!({"sleep": 0.5}), Some(t))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        token.cancel();
        assert_eq!(
            effect.await.unwrap().unwrap_err(),
            interrupted("cancelled", false)
        );
        let after = worker.run("kakao_status", json!({}), None).await.unwrap()["pid"].clone();
        assert_eq!(before, after);
        worker.close().await;
    }

    #[tokio::test]
    async fn a_full_queue_refuses_new_work() {
        let (_dir, mut config) = script(ECHO);
        config.max_queue = 1;
        let worker = Worker::new(config);
        let busy = {
            let w = worker.clone();
            tokio::spawn(async move { w.run("kakao_status", json!({"sleep": 0.3}), None).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let queued = {
            let w = worker.clone();
            tokio::spawn(async move { w.run("kakao_status", json!({}), None).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            worker
                .run("kakao_status", json!({}), None)
                .await
                .unwrap_err()
                .detail()["code"],
            "queue_full"
        );
        busy.await.unwrap().unwrap();
        queued.await.unwrap().unwrap();
        worker.close().await;
    }

    #[test]
    fn send_deadline_grows_with_each_part() {
        let ms = |op: &str, args: Value| operation_timeout(op, &args).as_millis() as u64;
        assert_eq!(ms("kakao_status", json!({})), BASE_TIMEOUT_MS);
        assert_eq!(
            ms("kakao_send_message", json!({"text": "hi"})),
            SEND_TIMEOUT_MS
        );
        assert_eq!(
            ms("kakao_send_message", json!({"attachment_paths": ["/a"]})),
            SEND_TIMEOUT_MS + PART_TIMEOUT_MS
        );
        assert_eq!(
            ms(
                "kakao_send_message",
                json!({"attachment_paths": ["/a", "/b"], "text": "c"})
            ),
            SEND_TIMEOUT_MS + 3 * PART_TIMEOUT_MS
        );
        assert_eq!(
            ms(
                "kakao_send_message",
                json!({"attachment_paths": vec!["/a"; 10], "text": "c"})
            ),
            885_000
        );
    }

    mod tempdir {
        pub struct Dir {
            pub path: std::path::PathBuf,
        }
        impl Dir {
            pub fn new() -> Self {
                static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let path = std::env::temp_dir()
                    .join(format!("kakaotalk-worker-test-{}-{n}", std::process::id()));
                std::fs::create_dir_all(&path).unwrap();
                Dir { path }
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }
}
