//! `codex app-server` behind one face: T3 talks JSON-RPC (one JSON object per line) to the router as to
//! one app server; behind it runs one real `codex app-server` per account, started when first needed,
//! each with its own `CODEX_HOME`.
//!
//! ```text
//! T3 ──stdin/stdout──▶ proxy ──▶ backend 0 (face account: account/*, config/*, model/list...)
//!                            ├─▶ backend 1 (threads placed or moved there)
//!                            └─▶ ...
//! ```
//!
//! - Request ids are rewritten both ways: T3's ids to per-backend numbers and back; requests a
//!   backend sends T3 (approvals, user input) get proxy numbers from 1_000_000_000 up, and T3's answer
//!   goes back to that backend under its own id.
//! - A new thread goes to the account `quota::choose` picks; a thread's requests go where it lives.
//! - Between turns (`turn/start` with no turn running) a thread moves when another account is better:
//!   unsubscribe on the old backend, copy the rollout, `thread/resume` on the new one, then the turn
//!   starts there. If anything fails it stays where it was.
//! - A turn that fails on a usage limit while another account has room: T3 is told (in a rate-limit
//!   update sent right before the failed turn) that the limit resets in 15 s. T3's auto-resume then sends
//!   "Continue where you left off.", and that turn moves the thread.

use crate::quota::{self, blocked, choose, Data, Score, MARGIN_FLOOR_PERCENT};
use crate::{allowed_accounts, hide_console, mcp, norm_path, now_ms, rollout, under, Router};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ids of requests a backend sends T3 start here (T3's own ids are small).
const SERVER_ID_BASE: u64 = 1_000_000_000;
/// Answered server requests without a `serverRequest/resolved` note are forgotten after this long.
const SERVER_REQ_TTL_MS: u64 = 60_000;
/// T3 is told a refused turn's limit resets this many seconds from now when another account can go on.
const PROMISE_S: u64 = 15;
const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
const RESUME_TIMEOUT: Duration = Duration::from_secs(10);
const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the background refresher looks for stale quota data.
const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// Settings of a thread a backend needs to resume it as T3 started it.
const RUNTIME_KEYS: [&str; 11] =
    ["model", "modelProvider", "cwd", "approvalPolicy", "approvalsReviewer", "sandbox", "config", "baseInstructions", "developerInstructions", "personality", "serviceTier"];
/// Settings a `turn/start` may change for the rest of the thread.
const TURN_KEYS: [&str; 5] = ["model", "cwd", "approvalPolicy", "personality", "serviceTier"];

enum Event {
    Client(Value),
    ClientClosed,
    Backend(usize, u64, Value),
    BackendClosed(usize, u64),
}

struct Backend {
    stdin: ChildStdin,
    child: Child,
    next_id: u64,
    gen: u64,
}

/// A request sent to a backend, waiting for its answer.
enum Pending {
    /// T3's request under its own id (`thread` and `params` for the methods that bind threads).
    /// `mcp_refused`: MCP servers codex refused its `config` over so far (see `mcp`); it was sent
    /// again without their settings.
    Client { id: Value, method: String, thread: Option<String>, params: Value, mcp_refused: BTreeSet<String> },
    /// The router's own request (`call`).
    Internal,
}

#[derive(Default)]
struct ThreadInfo {
    backend: usize,
    /// `RUNTIME_KEYS` of the thread, to resume it elsewhere.
    params: Map<String, Value>,
    /// A turn runs (from `turn/start` to `turn/completed`).
    active: bool,
    /// Command items started and not completed.
    commands: HashSet<String>,
    /// The last turn hit a usage limit and another account has room: the next turn moves.
    must_migrate: bool,
}

struct Proxy {
    r: Arc<Router>,
    args: Vec<OsString>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    refresh: Sender<Data>,
    backends: Vec<Option<Backend>>,
    next_backend_gen: u64,
    /// Threads each backend has loaded (resumed or started, not unsubscribed).
    loaded: Vec<HashSet<String>>,
    pending: HashMap<(usize, u64), Pending>,
    answers: HashMap<(usize, u64), Result<Value, String>>,
    /// Proxy id of a backend's request to T3 -> (backend, its own id, when T3 answered if already answered).
    server_requests: HashMap<u64, (usize, Value, Option<u64>)>,
    next_server_id: u64,
    init_params: Option<Value>,
    threads: HashMap<String, ThreadInfo>,
    /// T3's requests that arrived while the router waited for a backend: handled after, in order.
    deferred: VecDeque<Value>,
    /// The face account's limits as T3 last heard them from codex (merged like T3 merges them).
    face_limits: Option<Value>,
    /// T3 was told a made-up reset (`PROMISE_S`); the face account's real limits go out again after.
    promised: bool,
    client_closed: bool,
}

/// Runs the proxy until T3 closes its input. Returns the exit code.
pub fn run(r: Router, args: Vec<OsString>) -> i32 {
    let r = Arc::new(r);
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&line) {
                    Ok(v) => {
                        if tx.send(Event::Client(v)).is_err() {
                            return;
                        }
                    }
                    Err(e) => eprintln!("codex-router: not JSON from the client ({e}): {}", line.chars().take(200).collect::<String>()),
                }
            }
            let _ = tx.send(Event::ClientClosed);
        });
    }
    let (refresh, refresh_rx) = mpsc::channel::<Data>();
    {
        let r = Arc::clone(&r);
        std::thread::spawn(move || {
            let all: Vec<usize> = (0..r.cfg.accounts.len()).collect();
            loop {
                let max_age = match refresh_rx.recv_timeout(REFRESH_EVERY) {
                    Ok(Data::Newest) => 30_000,
                    Ok(_) | Err(RecvTimeoutError::Timeout) => (r.cfg.fresh_minutes * 60_000.0) as u64,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                quota::refresh_stale(&r, &all, max_age);
            }
        });
    }
    let _ = refresh.send(Data::Fresh);
    let n = r.cfg.accounts.len();
    r.log.write(json!({"event": "proxy_start", "args": args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>()}));
    let mut p = Proxy {
        r,
        args,
        tx,
        rx,
        refresh,
        backends: (0..n).map(|_| None).collect(),
        next_backend_gen: 1,
        loaded: vec![HashSet::new(); n],
        pending: HashMap::new(),
        answers: HashMap::new(),
        server_requests: HashMap::new(),
        next_server_id: SERVER_ID_BASE,
        init_params: None,
        threads: HashMap::new(),
        deferred: VecDeque::new(),
        face_limits: None,
        promised: false,
        client_closed: false,
    };
    p.main_loop();
    p.shutdown();
    0
}

/// `params.threadId` of a message.
fn thread_of(v: &Value) -> Option<String> {
    v["params"]["threadId"].as_str().map(str::to_string)
}

/// Thread id named in any thread-scoped notification (`threadId`, `thread.id`, or `conversationId`).
fn notification_thread(v: &Value) -> Option<&str> {
    let p = &v["params"];
    p["threadId"].as_str().or_else(|| p["thread"]["id"].as_str()).or_else(|| p["conversationId"].as_str())
}

/// A notification about one thread (the others are about the whole app server).
fn thread_scoped(v: &Value) -> bool {
    notification_thread(v).is_some()
}

fn http_status(info: &Value) -> Option<u64> {
    info.as_object()?.values().find_map(|x| x["httpStatusCode"].as_u64())
}

/// A turn error that says the account's quota is used up (or throttled).
fn limit_error(err: &Value) -> Option<&'static str> {
    let info = &err["codexErrorInfo"];
    let msg = err["message"].as_str().unwrap_or("").to_lowercase();
    if info == "usageLimitExceeded" || msg.contains("usage limit") || msg.contains("quota") {
        Some("usage")
    } else if info == "rateLimitExceeded" || http_status(info) == Some(429) || msg.contains("rate limit") {
        Some("rate")
    } else {
        None
    }
}

/// A turn error that says the account's login does not work.
fn auth_error(err: &Value) -> bool {
    let info = &err["codexErrorInfo"];
    let msg = err["message"].as_str().unwrap_or("").to_lowercase();
    info == "unauthorized"
        || matches!(http_status(info), Some(401 | 403))
        || ["unauthorized", "not logged in", "token expired", "log in again", "sign in again"].iter().any(|w| msg.contains(w))
}

/// A rate-limit update for T3: primary window full until `resets_s` (unix seconds).
fn limit_update(resets_s: u64, mins: Option<u64>) -> Value {
    json!({"method": "account/rateLimits/updated", "params": {"rateLimits": {
        "limitId": "codex",
        "primary": {"usedPercent": 100, "windowDurationMins": mins, "resetsAt": resets_s},
        "secondary": null,
        "individualLimit": null,
    }}})
}

fn error_reply(id: &Value, message: String) -> Value {
    json!({"id": id, "error": {"code": -32603, "message": format!("codex-router: {message}")}})
}

impl Proxy {
    fn main_loop(&mut self) {
        while !self.client_closed {
            let ev = match self.deferred.pop_front() {
                Some(v) => Event::Client(v),
                None => match self.rx.recv() {
                    Ok(ev) => ev,
                    Err(_) => break,
                },
            };
            match ev {
                Event::Client(v) => self.on_client(v),
                Event::ClientClosed => self.client_closed = true,
                Event::Backend(i, gen, v) => self.on_backend(i, gen, v),
                Event::BackendClosed(i, gen) => self.on_backend_closed(i, gen),
            }
        }
    }

    fn shutdown(&mut self) {
        // Closing their input ends the backends; whatever is left ends with the router's job.
        let mut children: Vec<Child> = self.backends.iter_mut().filter_map(Option::take).map(|b| b.child).collect();
        let until = Instant::now() + Duration::from_secs(5);
        for c in &mut children {
            while Instant::now() < until && matches!(c.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = c.kill();
        }
        self.r.log.write(json!({"event": "proxy_exit"}));
    }

    fn to_client(&mut self, v: &Value) {
        let mut out = io::stdout().lock();
        if writeln!(out, "{v}").and_then(|_| out.flush()).is_err() {
            self.client_closed = true;
        }
    }

    fn to_backend(&mut self, i: usize, v: &Value) -> Result<(), String> {
        let b = self.backends[i].as_mut().ok_or("backend is not running")?;
        writeln!(b.stdin, "{v}").and_then(|_| b.stdin.flush()).map_err(|e| format!("backend {i} input: {e}"))
    }

    fn name(&self, i: usize) -> String {
        self.r.cfg.accounts[i].name.clone()
    }

    /// Starts the account's app server if it is not running; a backend started after T3's `initialize`
    /// is introduced the same way.
    fn ensure_backend(&mut self, i: usize) -> Result<(), String> {
        if self.backends[i].is_some() {
            return Ok(());
        }
        // The app server's own `-c` settings are T3's too: MCP servers as the face account has them.
        // Its threads run in any folder, so only the two `config.toml` are compared here.
        let (args, mcp_dropped) = mcp::strip_args(&self.args, &self.r.mcp_missing(i));
        let mut cmd = self.r.command(&self.r.cfg.accounts[i], &args);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        hide_console(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", self.r.cfg.codex_exe.display()))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        if let Some(mut err) = child.stderr.take() {
            std::thread::spawn(move || {
                let _ = io::copy(&mut err, &mut io::stderr());
                let _ = io::copy(&mut err, &mut io::sink());
            });
        }
        let gen = self.next_backend_gen;
        self.next_backend_gen += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::with_capacity(1 << 16, stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(Event::Backend(i, gen, v)).is_err() {
                        return;
                    }
                }
            }
            let _ = tx.send(Event::BackendClosed(i, gen));
        });
        let mut started = json!({"event": "backend_started", "account": self.name(i), "pid": child.id(), "gen": gen});
        if !mcp_dropped.is_empty() {
            started["mcp_settings_dropped"] = json!(mcp_dropped);
        }
        self.r.log.write(started);
        self.backends[i] = Some(Backend { stdin, child, next_id: 1, gen });
        if let Some(init) = self.init_params.clone() {
            let intro = self
                .call(i, "initialize", init, INIT_TIMEOUT)
                .and_then(|_| self.to_backend(i, &json!({"method": "initialized"})));
            if let Err(e) = intro {
                if let Some(mut b) = self.backends[i].take() {
                    let _ = b.child.kill();
                    let _ = b.child.wait();
                }
                self.pending.retain(|(b, _), _| *b != i);
                self.answers.retain(|(b, _), _| *b != i);
                return Err(format!("{} did not initialize: {e}", self.name(i)));
            }
        }
        Ok(())
    }

    /// Sends a request to backend i under a fresh id of that backend.
    fn send(&mut self, i: usize, mut v: Value, pending: Pending) -> Result<u64, String> {
        self.ensure_backend(i)?;
        self.strip_mcp_settings(i, &mut v);
        let b = self.backends[i].as_mut().ok_or("backend is not running")?;
        let id = b.next_id;
        b.next_id += 1;
        v["id"] = json!(id);
        self.pending.insert((i, id), pending);
        if let Err(e) = self.to_backend(i, &v) {
            self.pending.remove(&(i, id));
            return Err(e);
        }
        Ok(id)
    }

    /// A request's `config` (`thread/start`, `thread/resume`, `thread/fork`) names MCP servers as the
    /// face account has them: settings of servers account i lacks stay behind (see `mcp`). What the
    /// router remembers of a thread is the config as T3 sent it, so every account gets its own cut.
    fn strip_mcp_settings(&self, i: usize, v: &mut Value) {
        if i == self.r.cfg.face_account {
            return;
        }
        let method = v["method"].clone();
        let Some(config) = v.get_mut("params").and_then(|p| p.get_mut("config")).and_then(Value::as_object_mut) else { return };
        if !config.keys().any(|k| k.trim().starts_with("mcp_servers")) {
            return;
        }
        let dropped = mcp::strip_config(config, &self.r.mcp_missing(i));
        if !dropped.is_empty() {
            self.r.log.write(json!({"event": "mcp_settings_dropped", "account": self.name(i), "method": method, "servers": dropped}));
        }
    }

    /// Codex refused a request's `config` over an MCP server the account turned out not to have (one
    /// of a project it does not trust, of a profile: nothing its `config.toml` shows). The request
    /// once more without that server's settings; `None` when the answer says anything else or there
    /// is nothing of that server to drop. Every server is dropped once: this ends.
    fn without_refused_server(&self, i: usize, method: &str, params: &Value, refused: &mut BTreeSet<String>, answer: &Value) -> Option<Value> {
        let name = mcp::refused_server(answer["error"]["message"].as_str()?)?;
        if !refused.insert(name.to_string()) {
            return None;
        }
        let mut again = params.clone();
        let config = again.get_mut("config").and_then(Value::as_object_mut)?;
        // With what `send` dropped (and logged) the first time, so that it has nothing to drop now.
        let mut gone = self.r.mcp_missing(i);
        gone.extend(refused.iter().cloned());
        if !mcp::strip_config(config, &gone).iter().any(|dropped| dropped == name) {
            return None;
        }
        self.r.log.write(json!({"event": "mcp_settings_dropped", "account": self.name(i), "method": method, "servers": [name], "refused_by_codex": answer["error"]["message"]}));
        Some(json!({"method": method, "params": again}))
    }

    /// The router's own request: waits for the answer, handling what backends send meanwhile; T3's
    /// requests wait in `deferred`, its answers to backends go through at once.
    fn call(&mut self, i: usize, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.send(i, json!({"method": method, "params": params}), Pending::Internal)?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(answer) = self.answers.remove(&(i, id)) {
                return answer;
            }
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                self.pending.remove(&(i, id));
                return Err(format!("{method}: no answer in {} s", timeout.as_secs()));
            };
            match self.rx.recv_timeout(wait) {
                Ok(Event::Client(v)) if v.get("method").is_none() => self.on_client(v),
                Ok(Event::Client(v)) => self.deferred.push_back(v),
                Ok(Event::ClientClosed) => {
                    self.client_closed = true;
                    return Err("the client is gone".into());
                }
                Ok(Event::Backend(j, gen, v)) => self.on_backend(j, gen, v),
                Ok(Event::BackendClosed(j, gen)) => self.on_backend_closed(j, gen),
                Err(_) => {}
            }
        }
    }

    /// T3's request to backend i, answered to T3 under its own id.
    fn forward(&mut self, i: usize, v: Value) {
        let id = v["id"].clone();
        let method = v["method"].as_str().unwrap_or("").to_string();
        let pending = Pending::Client { id: id.clone(), method, thread: thread_of(&v), params: v["params"].clone(), mcp_refused: BTreeSet::new() };
        if let Err(e) = self.send(i, v, pending) {
            self.r.log.write(json!({"event": "forward_failed", "account": self.name(i), "error": e}));
            self.to_client(&error_reply(&id, e));
        }
    }

    fn on_client(&mut self, mut v: Value) {
        let face = self.r.cfg.face_account;
        let Some(method) = v["method"].as_str().map(str::to_string) else {
            // T3's answer to a backend's request: back under the backend's own id.
            let Some((i, orig)) = v["id"].as_u64().and_then(|id| {
                let entry = self.server_requests.get_mut(&id)?;
                entry.2 = Some(now_ms());
                Some((entry.0, entry.1.clone()))
            }) else {
                return;
            };
            v["id"] = orig;
            let _ = self.to_backend(i, &v);
            return;
        };
        if v.get("id").is_none() {
            // A notification (`initialized`): the face backend; later backends get their own.
            if self.ensure_backend(face).is_ok() {
                let _ = self.to_backend(face, &v);
            }
            return;
        }
        match method.as_str() {
            "initialize" => {
                if let Err(e) = self.ensure_backend(face) {
                    self.to_client(&error_reply(&v["id"], e));
                    return;
                }
                self.init_params = Some(v["params"].clone());
                self.forward(face, v);
            }
            "thread/start" => self.thread_start(v),
            "thread/resume" => self.thread_resume(v),
            "thread/fork" => self.thread_fork(v),
            "turn/start" => self.turn_start(v),
            _ => match thread_of(&v) {
                Some(t) => {
                    let i = self.owner(&t);
                    self.forward(i, v);
                }
                None => self.forward(face, v),
            },
        }
    }

    /// Scores of every account and the accounts allowed in this folder.
    fn scores(&self, cwd: Option<&str>) -> (Vec<Score>, Vec<usize>) {
        (self.r.scores(Data::AsIs, &[]), allowed_accounts(&self.r.cfg, cwd))
    }

    fn active_counts(&self) -> Vec<usize> {
        self.loaded.iter().map(HashSet::len).collect()
    }

    fn scores_json(&self, scores: &[Score]) -> Value {
        json!(self.r.cfg.accounts.iter().zip(scores).map(|(a, s)| json!({"account": a.name, "left": s.as_ref().ok().map(|q| q.left),
            "detail": match s { Ok(q) => q.detail.clone(), Err(e) => e.clone() }})).collect::<Vec<_>>())
    }

    /// The backend a thread lives on: known to this proxy, or where its newest rollout is.
    fn owner(&mut self, thread: &str) -> usize {
        if let Some(t) = self.threads.get(thread) {
            return t.backend;
        }
        let copies = rollout::find(&self.r, thread);
        let last = rollout::indexed_owner(&self.r, thread);
        let i = rollout::holder(&copies, last).map(|h| copies[h].account).or(last).unwrap_or(self.r.cfg.face_account);
        self.threads.insert(thread.to_string(), ThreadInfo { backend: i, ..ThreadInfo::default() });
        i
    }

    fn remember_params(&mut self, thread: &str, params: &Value, keys: &[&str]) {
        if let Some(t) = self.threads.get_mut(thread) {
            for k in keys {
                if let Some(v) = params.get(*k).filter(|v| !v.is_null()) {
                    t.params.insert(k.to_string(), v.clone());
                }
            }
        }
    }

    /// The thread now lives (loaded) on backend i.
    fn bind(&mut self, thread: &str, i: usize, path: Option<&str>) {
        for (j, l) in self.loaded.iter_mut().enumerate() {
            if j != i {
                l.remove(thread);
            }
        }
        self.loaded[i].insert(thread.to_string());
        self.threads.entry(thread.to_string()).or_default().backend = i;
        rollout::remember(&self.r, thread, i, path.map(std::path::Path::new));
    }

    fn thread_start(&mut self, v: Value) {
        let cwd = v["params"]["cwd"].as_str().map(str::to_string);
        let (scores, allowed) = self.scores(cwd.as_deref());
        let (i, why) = choose(&self.r.cfg, &scores, &allowed, None, self.r.forced().as_deref(), &self.active_counts(), now_ms());
        self.r.log.write(json!({"event": "thread_start", "cwd": cwd, "chosen": self.name(i), "reason": why, "scores": self.scores_json(&scores)}));
        self.forward(i, v);
    }

    fn thread_fork(&mut self, mut v: Value) {
        let Some(src) = thread_of(&v) else { return self.forward(self.r.cfg.face_account, v) };
        let a = self.owner(&src);
        let cwd = v["params"]["cwd"].as_str().map(str::to_string).or_else(|| self.threads[&src].params.get("cwd").and_then(Value::as_str).map(str::to_string));
        let (scores, allowed) = self.scores(cwd.as_deref());
        let (mut b, mut why) = choose(&self.r.cfg, &scores, &allowed, None, self.r.forced().as_deref(), &self.active_counts(), now_ms());
        let mut copied_dst = None;
        if b != a {
            match self.copy_rollout_inner(&src, a, b, false, false) {
                Ok(dst) => copied_dst = Some(dst),
                Err(e) => {
                    why = format!("copy to {} failed ({e}), forks on {}", self.name(b), self.name(a));
                    b = a;
                }
            }
        }
        self.sanitize_thread_path(&mut v, &src, b, copied_dst.as_deref());
        self.r.log.write(json!({"event": "thread_fork", "source": src, "from": self.name(a), "chosen": self.name(b), "reason": why}));
        // The source's own settings on the new account, unless T3 gives others.
        if let Some(t) = self.threads.get(&src) {
            for (k, val) in t.params.clone() {
                if v["params"].get(&k).is_none_or(Value::is_null) && k != "cwd" {
                    v["params"][&k] = val;
                }
            }
        }
        self.forward(b, v);
    }

    fn thread_resume(&mut self, mut v: Value) {
        let Some(id) = thread_of(&v) else { return self.forward(self.r.cfg.face_account, v) };
        let a = self.owner(&id);
        let active = self.threads.get(&id).is_some_and(|t| t.active);
        let cwd = v["params"]["cwd"].as_str().map(str::to_string).or_else(|| self.threads[&id].params.get("cwd").and_then(Value::as_str).map(str::to_string));
        let (scores, allowed) = self.scores(cwd.as_deref());
        let must = self.threads[&id].must_migrate;
        let forced = self.r.forced();
        let (b, why) = choose(&self.r.cfg, &scores, &allowed, Some(a), forced.as_deref(), &self.active_counts(), now_ms());
        let mut target = a;
        let mut reason = why.clone();
        let mut copied_dst = None;
        if b != a && !active && (must || self.worth_moving(&id, a, b, &scores, forced.is_some())) {
            if self.loaded[a].contains(&id) {
                let _ = self.call(a, "thread/unsubscribe", json!({"threadId": id}), UNSUBSCRIBE_TIMEOUT);
                self.loaded[a].remove(&id);
            }
            match self.copy_rollout(&id, a, b, blocked(&scores[a])) {
                Ok(dst) => {
                    target = b;
                    copied_dst = Some(dst);
                    if let Some(t) = self.threads.get_mut(&id) {
                        t.must_migrate = false;
                    }
                    self.clear_promise();
                }
                Err(e) => reason = format!("copy to {} failed ({e}), stays on {}", self.name(b), self.name(a)),
            }
        }
        self.sanitize_thread_path(&mut v, &id, target, copied_dst.as_deref());
        self.r.log.write(json!({"event": "thread_resume", "thread": id, "from": self.name(a), "chosen": self.name(target), "reason": reason}));
        self.remember_params(&id, &v["params"], &RUNTIME_KEYS);
        self.forward(target, v);
    }

    /// Ensures `params.path` never points into another account's `CODEX_HOME`.
    fn sanitize_thread_path(&self, v: &mut Value, thread: &str, target: usize, known_dst: Option<&Path>) {
        let Some(raw) = v["params"]["path"].as_str() else { return };
        let home = norm_path(&self.r.cfg.accounts[target].config_dir.to_string_lossy());
        if under(&norm_path(raw), &home) {
            return;
        }
        if let Some(dst) = known_dst {
            v["params"]["path"] = json!(dst.to_string_lossy());
        } else if let Some(c) = rollout::find(&self.r, thread).into_iter().find(|c| c.account == target && !c.archived) {
            v["params"]["path"] = json!(c.path.to_string_lossy());
        } else if let Some(obj) = v["params"].as_object_mut() {
            obj.remove("path");
        }
    }

    /// Whether a move `choose` suggests goes ahead now: forced switches and accounts that cannot serve
    /// or are below the safety floor always move; otherwise the target must have room, and running
    /// commands hold the thread unless almost empty.
    fn worth_moving(&self, thread: &str, a: usize, b: usize, scores: &[Score], forced: bool) -> bool {
        if forced || blocked(&scores[a]) {
            return true;
        }
        if let (Ok(qa), Ok(qb)) = (&scores[a], &scores[b]) {
            if qa.left < MARGIN_FLOOR_PERCENT && qb.left > qa.left {
                return true;
            }
        }
        let target_room = scores[b].as_ref().is_ok_and(|q| q.left >= self.r.cfg.switch_below_percent);
        let almost_empty = scores[a].as_ref().is_ok_and(|q| q.left < self.r.cfg.leave_with_tasks_below_percent);
        let busy = self.threads.get(thread).is_some_and(|t| !t.commands.is_empty());
        target_room && (almost_empty || !busy)
    }

    /// Copies the newest rollout of the thread from account a to b (`force`: over a copy that went on
    /// by itself, because a cannot serve).
    fn copy_rollout(&self, thread: &str, a: usize, b: usize, force: bool) -> Result<std::path::PathBuf, String> {
        self.copy_rollout_inner(thread, a, b, force, true)
    }

    fn copy_rollout_inner(&self, thread: &str, a: usize, b: usize, force: bool, claim_owner: bool) -> Result<std::path::PathBuf, String> {
        let copies = rollout::find(&self.r, thread);
        let src = copies
            .iter()
            .filter(|c| !c.archived)
            .find(|c| c.account == a)
            .or_else(|| rollout::holder(&copies, Some(a)).map(|h| &copies[h]))
            .ok_or("no rollout file for this thread")?;
        if src.account == b {
            return Ok(src.path.clone());
        }
        let dst = if claim_owner {
            rollout::migrate(&self.r, thread, src, b, force)?
        } else {
            rollout::copy_for_fork(&self.r, thread, src, b)?
        };
        self.r.log.write(json!({"event": "rollout_copied", "thread": thread, "from": src.path, "to": dst, "fork": !claim_owner}));
        Ok(dst)
    }

    fn turn_start(&mut self, v: Value) {
        let Some(id) = thread_of(&v) else { return self.forward(self.r.cfg.face_account, v) };
        let mut a = self.owner(&id);
        let info = &self.threads[&id];
        if !info.active {
            let must = info.must_migrate;
            let cwd = info.params.get("cwd").and_then(Value::as_str).map(str::to_string);
            let (scores, allowed) = self.scores(cwd.as_deref());
            let forced = self.r.forced();
            let (b, why) = choose(&self.r.cfg, &scores, &allowed, Some(a), forced.as_deref(), &self.active_counts(), now_ms());
            if b != a && (must || self.worth_moving(&id, a, b, &scores, forced.is_some())) {
                match self.move_thread(&id, a, b, blocked(&scores[a])) {
                    Ok(()) => {
                        self.r.log.write(json!({"event": "thread_moved", "thread": id, "from": self.name(a), "to": self.name(b), "reason": why, "after_limit": must,
                            "scores": self.scores_json(&scores)}));
                        a = b;
                    }
                    Err(e) => self.r.log.write(json!({"event": "thread_move_failed", "thread": id, "from": self.name(a), "to": self.name(b), "error": e})),
                }
            } else if must {
                self.r.log.write(json!({"event": "thread_stays_after_limit", "thread": id, "account": self.name(a), "reason": why}));
            }
        }
        if !self.loaded[a].contains(&id) {
            // Not loaded there (its backend exited, or a move failed half way): load it again first.
            let params = self.resume_params(&id);
            if self.resume_with_retry(a, params).is_ok() {
                self.bind(&id, a, None);
            }
        }
        if let Some(t) = self.threads.get_mut(&id) {
            t.active = true;
            t.must_migrate = false;
        }
        self.remember_params(&id, &v["params"], &TURN_KEYS);
        self.forward(a, v);
    }

    fn resume_params(&self, thread: &str) -> Value {
        let mut params = self.threads.get(thread).map(|t| t.params.clone()).unwrap_or_default();
        params.insert("threadId".into(), json!(thread));
        params.insert("excludeTurns".into(), json!(true));
        Value::Object(params)
    }

    /// Calls `thread/resume`, retrying briefly if the backend is still finishing a `thread/unsubscribe`
    /// (`"thread <id> is closing"`), and without an MCP server's settings if codex refuses the config
    /// over it (see `without_refused_server`).
    fn resume_with_retry(&mut self, account: usize, mut params: Value) -> Result<Value, String> {
        let mut closing = 0;
        loop {
            let last = self.call(account, "thread/resume", params.clone(), RESUME_TIMEOUT);
            let Err(e) = &last else { return last };
            if closing < 4 && e.to_lowercase().contains("is closing") {
                closing += 1;
                std::thread::sleep(Duration::from_millis(120));
                continue;
            }
            let Some(name) = mcp::refused_server(e).map(str::to_string) else { return last };
            // With what `send` drops by itself, so that it logs those once. Each round takes the
            // refused server's settings out of the config or stops: this ends.
            let mut gone = self.r.mcp_missing(account);
            gone.insert(name.clone());
            let dropped = params.get_mut("config").and_then(Value::as_object_mut).map(|config| mcp::strip_config(config, &gone)).unwrap_or_default();
            if !dropped.contains(&name) {
                return last;
            }
            self.r.log.write(json!({"event": "mcp_settings_dropped", "account": self.name(account), "method": "thread/resume", "servers": [name], "refused_by_codex": e}));
        }
    }

    fn clear_promise(&mut self) {
        if self.promised {
            // T3 shows the face account's real limits again.
            self.promised = false;
            if let Some(rl) = self.face_limits.clone() {
                self.to_client(&json!({"method": "account/rateLimits/updated", "params": {"rateLimits": rl}}));
            }
        }
    }

    /// Moves a thread between turns: unsubscribe on a, copy the rollout, resume on b. On failure the
    /// thread is loaded on a again.
    fn move_thread(&mut self, thread: &str, a: usize, b: usize, force: bool) -> Result<(), String> {
        if self.loaded[a].contains(thread) {
            if let Err(e) = self.call(a, "thread/unsubscribe", json!({"threadId": thread}), UNSUBSCRIBE_TIMEOUT) {
                self.r.log.write(json!({"event": "unsubscribe_failed", "thread": thread, "account": self.name(a), "error": e}));
            }
            self.loaded[a].remove(thread);
        }
        let params = self.resume_params(thread);
        let moved = self.copy_rollout(thread, a, b, force).and_then(|_| self.resume_with_retry(b, params.clone()));
        match moved {
            Ok(result) => {
                self.bind(thread, b, result["thread"]["path"].as_str());
                self.clear_promise();
                Ok(())
            }
            Err(e) => {
                if self.resume_with_retry(a, params).is_ok() {
                    self.bind(thread, a, None);
                }
                Err(e)
            }
        }
    }

    fn on_backend(&mut self, i: usize, gen: u64, mut v: Value) {
        if self.backends[i].as_ref().is_none_or(|b| b.gen != gen) {
            return;
        }
        let has_id = v.get("id").is_some_and(|id| !id.is_null());
        let method = v["method"].as_str().map(str::to_string);
        match (method, has_id) {
            // A backend asks T3 something (an approval): under a proxy id.
            (Some(_), true) => {
                let now = now_ms();
                self.server_requests.retain(|_, (_, _, answered)| answered.is_none_or(|t| now.saturating_sub(t) < SERVER_REQ_TTL_MS));
                let pid = self.next_server_id;
                self.next_server_id += 1;
                self.server_requests.insert(pid, (i, v["id"].clone(), None));
                v["id"] = json!(pid);
                self.to_client(&v);
            }
            (None, true) => {
                let Some(id) = v["id"].as_u64() else { return };
                match self.pending.remove(&(i, id)) {
                    Some(Pending::Internal) => {
                        let answer = match v.get("error") {
                            Some(e) => Err(e["message"].as_str().unwrap_or("error").to_string()),
                            None => Ok(v["result"].clone()),
                        };
                        self.answers.insert((i, id), answer);
                    }
                    Some(Pending::Client { id: orig, method, thread, params, mut mcp_refused }) => {
                        if let Some(again) = self.without_refused_server(i, &method, &params, &mut mcp_refused, &v) {
                            let pending = Pending::Client { id: orig.clone(), method, thread, params, mcp_refused };
                            if let Err(e) = self.send(i, again, pending) {
                                self.to_client(&error_reply(&orig, e));
                            }
                            return;
                        }
                        self.on_answer(i, &method, thread.as_deref(), &params, &v);
                        v["id"] = orig;
                        self.to_client(&v);
                    }
                    None => {}
                }
            }
            (Some(m), false) => self.on_notification(i, &m, v),
            (None, false) => {}
        }
    }

    /// What the router learns from a backend's answer to T3.
    fn on_answer(&mut self, i: usize, method: &str, thread: Option<&str>, params: &Value, v: &Value) {
        let result = &v["result"];
        let failed = v.get("error").is_some();
        match method {
            "thread/start" | "thread/fork" | "thread/resume" if !failed => {
                if let Some(id) = result["thread"]["id"].as_str() {
                    self.bind(id, i, result["thread"]["path"].as_str());
                    // A fork goes on with its source's settings unless T3 gave others.
                    if method == "thread/fork" {
                        if let Some(src) = thread.and_then(|s| self.threads.get(s)).map(|t| t.params.clone()) {
                            self.threads.get_mut(id).unwrap().params = src;
                        }
                    }
                    let mut p = params.clone();
                    if let Some(cwd) = result["cwd"].as_str() {
                        p["cwd"] = json!(cwd);
                    }
                    self.remember_params(id, &p, &RUNTIME_KEYS);
                }
            }
            "thread/unsubscribe" if !failed => {
                if let Some(t) = thread {
                    self.loaded[i].remove(t);
                }
            }
            "turn/start" if failed => {
                if let Some(t) = thread.and_then(|t| self.threads.get_mut(t)) {
                    t.active = false;
                }
            }
            "account/rateLimits/read" if !failed && i == self.r.cfg.face_account => {
                let rl = if result["rateLimitsByLimitId"]["codex"].is_object() { &result["rateLimitsByLimitId"]["codex"] } else { &result["rateLimits"] };
                quota::on_rate_limits(&self.r.state, &self.r.cfg.accounts[i], rl, true);
                self.face_limits = Some(rl.clone());
            }
            _ => {}
        }
    }

    fn on_notification(&mut self, i: usize, method: &str, mut v: Value) {
        let face = i == self.r.cfg.face_account;
        if method != "thread/started" {
            if let Some(tid) = notification_thread(&v) {
                // `thread/closed` from a backend we already unsubscribed must not abort a migrated turn in T3.
                if method == "thread/closed" && !self.loaded[i].contains(tid) {
                    return;
                }
                // Stale thread events from a backend that no longer owns the thread are dropped.
                if self.threads.get(tid).is_some_and(|t| t.backend != i) {
                    return;
                }
            }
        }
        let thread = thread_of(&v);
        match method {
            "account/rateLimits/updated" => {
                let rl = &v["params"]["rateLimits"];
                quota::on_rate_limits(&self.r.state, &self.r.cfg.accounts[i], rl, false);
                // T3 keeps one snapshot: only the face account's limits go there.
                if !face || rl["limitId"].as_str().is_some_and(|l| l != "codex") {
                    if face {
                        self.to_client(&v);
                    }
                    return;
                }
                let merged = self.face_limits.take().unwrap_or_else(|| json!({}));
                let mut merged = merged;
                for (k, val) in rl.as_object().into_iter().flatten() {
                    merged[k] = val.clone();
                }
                self.face_limits = Some(merged);
            }
            "thread/started" => {
                if let Some(id) = v["params"]["thread"]["id"].as_str() {
                    // Subagents and forks run where they were started.
                    self.bind(id, i, v["params"]["thread"]["path"].as_str());
                }
            }
            "thread/closed" => {
                if let Some(tid) = notification_thread(&v) {
                    self.loaded[i].remove(tid);
                }
            }
            "turn/started" => {
                if let Some(t) = thread.as_ref().and_then(|t| self.threads.get_mut(t)) {
                    t.active = true;
                }
            }
            "item/started" | "item/completed" => {
                let item = &v["params"]["item"];
                if item["type"] == "commandExecution" {
                    if let (Some(t), Some(item_id)) = (thread.as_ref().and_then(|t| self.threads.get_mut(t)), item["id"].as_str()) {
                        if method == "item/started" {
                            t.commands.insert(item_id.to_string());
                        } else {
                            t.commands.remove(item_id);
                        }
                    }
                }
            }
            "turn/completed" => {
                if let Some(t) = thread.as_ref().and_then(|t| self.threads.get_mut(t)) {
                    t.active = false;
                    t.commands.clear();
                }
                if let Some(t) = &thread {
                    self.on_turn_failed(i, t, &v);
                }
            }
            "serverRequest/resolved" => {
                let req = v["params"]["requestId"].clone();
                // The request is forgotten here, not when T3 answers: this note usually comes after.
                if let Some((&pid, _)) = self.server_requests.iter().find(|(_, (b, orig, _))| *b == i && *orig == req) {
                    v["params"]["requestId"] = json!(pid);
                    self.server_requests.remove(&pid);
                }
            }
            _ => {}
        }
        // Another account's app-wide news (its account, skills, MCP servers) is not T3's face.
        if face || thread_scoped(&v) {
            self.to_client(&v);
        }
    }

    /// A failed turn: a usage limit marks the account refused, and if another account has room T3 hears
    /// that the limit resets in `PROMISE_S` s, so its auto-resume continues the thread there. A login
    /// error keeps the account out for a while.
    fn on_turn_failed(&mut self, i: usize, thread: &str, v: &Value) {
        let turn = &v["params"]["turn"];
        if turn["status"] != "failed" {
            return;
        }
        let err = &turn["error"];
        let r = Arc::clone(&self.r);
        let account = &r.cfg.accounts[i];
        let now = now_ms();
        if let Some(kind) = limit_error(err) {
            let snapshot = quota::read_snapshot(&self.r.cfg);
            let own = quota::score(&self.r, &snapshot, account, now);
            // A throttle while the data shows room is not the account running dry.
            if kind == "rate" && own.as_ref().is_ok_and(|q| q.left >= 1.0) {
                self.r.log.write(json!({"event": "throttled", "thread": thread, "account": account.name, "error": err}));
                return;
            }
            let until = quota::usable_at(&self.r, &snapshot, account, now).unwrap_or(now + 3_600_000);
            quota::mark_rejected(&self.r.state, account, until, kind);
            let _ = self.refresh.send(Data::Newest);
            let cwd = self.threads.get(thread).and_then(|t| t.params.get("cwd")).and_then(Value::as_str).map(str::to_string);
            let (scores, allowed) = self.scores(cwd.as_deref());
            let room = allowed.iter().copied().find(|&b| b != i && scores[b].as_ref().is_ok_and(|q| q.left >= self.r.cfg.switch_below_percent));
            let mins = self.face_limits.as_ref().and_then(|l| l["primary"]["windowDurationMins"].as_u64());
            match room {
                Some(b) => {
                    if let Some(t) = self.threads.get_mut(thread) {
                        t.must_migrate = true;
                    }
                    self.promised = true;
                    self.to_client(&limit_update(now / 1000 + PROMISE_S, mins));
                    self.r.log.write(json!({"event": "limit_failover", "thread": thread, "account": account.name, "to": self.name(b), "promised_s": PROMISE_S,
                        "message": format!("rate limit on {}, promising {PROMISE_S}s reset to T3 for failover to {}", account.name, self.name(b))}));
                }
                None => {
                    let first = allowed.iter().filter_map(|&b| quota::usable_at(&self.r, &snapshot, &self.r.cfg.accounts[b], now)).min();
                    if let Some(t) = first {
                        self.to_client(&limit_update(t / 1000, mins));
                    }
                    self.r.log.write(json!({"event": "limit_all_exhausted", "thread": thread, "account": account.name, "first_free_in_min": first.map(|t| t.saturating_sub(now) / 60_000)}));
                }
            }
        } else if auth_error(err) {
            let message = err["message"].as_str().unwrap_or("auth error");
            quota::mark_auth_failed(&self.r.state, account, message);
            self.r.log.write(json!({"event": "auth_failure", "thread": thread, "account": account.name, "error": err}));
        }
    }

    fn on_backend_closed(&mut self, i: usize, gen: u64) {
        if self.backends[i].as_ref().is_none_or(|b| b.gen != gen) {
            return;
        }
        let Some(mut b) = self.backends[i].take() else { return };
        let code = b.child.wait().ok().and_then(|s| s.code());
        self.r.log.write(json!({"event": "backend_exit", "account": self.name(i), "code": code, "threads": self.loaded[i].len(), "gen": gen}));
        self.loaded[i].clear();
        let lost: Vec<(usize, u64)> = self.pending.keys().filter(|k| k.0 == i).copied().collect();
        for key in lost {
            match self.pending.remove(&key) {
                Some(Pending::Client { id, .. }) => self.to_client(&error_reply(&id, format!("the app server of {} exited", self.name(i)))),
                Some(Pending::Internal) => {
                    self.answers.insert(key, Err("the app server exited".into()));
                }
                None => {}
            }
        }
        self.server_requests.retain(|_, (b, _, _)| *b != i);
        for t in self.threads.values_mut().filter(|t| t.backend == i) {
            t.active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_turn_errors() {
        assert_eq!(limit_error(&json!({"message": "x", "codexErrorInfo": "usageLimitExceeded"})), Some("usage"));
        assert_eq!(limit_error(&json!({"message": "You've hit your usage limit."})), Some("usage"));
        assert_eq!(limit_error(&json!({"message": "x", "codexErrorInfo": {"responseStreamConnectionFailed": {"httpStatusCode": 429}}})), Some("rate"));
        assert_eq!(limit_error(&json!({"message": "x", "codexErrorInfo": "rateLimitExceeded"})), Some("rate"));
        assert_eq!(limit_error(&json!({"message": "context too long", "codexErrorInfo": "contextWindowExceeded"})), None);
        assert!(auth_error(&json!({"message": "x", "codexErrorInfo": "unauthorized"})));
        assert!(auth_error(&json!({"message": "x", "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 401}}})));
        assert!(auth_error(&json!({"message": "Your access token expired; token expired"})));
        assert!(!auth_error(&json!({"message": "server overloaded", "codexErrorInfo": "serverOverloaded"})));
    }

    #[test]
    fn promise_is_a_full_primary_window() {
        let v = limit_update(1_800_000_015, Some(10080));
        let rl = &v["params"]["rateLimits"];
        assert_eq!((rl["primary"]["usedPercent"].as_u64(), rl["primary"]["resetsAt"].as_u64()), (Some(100), Some(1_800_000_015)));
        assert!(rl["secondary"].is_null());
        assert!(rl["individualLimit"].is_null());
        assert_eq!(rl["limitId"], "codex");
    }

    #[test]
    fn thread_scope_of_notifications() {
        assert!(thread_scoped(&json!({"method": "turn/completed", "params": {"threadId": "t"}})));
        assert!(thread_scoped(&json!({"method": "thread/started", "params": {"thread": {"id": "t"}}})));
        assert!(!thread_scoped(&json!({"method": "account/updated", "params": {"authMode": "chatgpt"}})));
        assert!(!thread_scoped(&json!({"method": "skills/changed", "params": {}})));
    }
}
