//! A stand-in for codex.exe in the e2e runs: no quota is spent. Its account is `CODEX_HOME`; what it
//! answers comes from `<CODEX_HOME>/fake.json` (read again on every turn, so a test can change it):
//!
//! ```json
//! {"name": "a", "rate_limits": {...RateLimitSnapshot...}, "turn": "ok" | "usage_limit" | "approval" | "auth",
//!  "mcp_servers": ["shared"]}
//! ```
//!
//! With `mcp_servers` given, settings that name any other MCP server (without defining it) are refused
//! the way codex refuses them: "invalid transport in `mcp_servers.<name>`". `mcp list --json` prints
//! these servers.
//!
//! Every request it gets goes to `<CODEX_HOME>/fake.log` (one JSON line each). Rollouts are written
//! where codex writes them: `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`.
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("CODEX_HOME").expect("CODEX_HOME"))
}

fn conf() -> Value {
    fs::read_to_string(home().join("fake.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}))
}

fn log(v: Value) {
    let mut v = v;
    v["pid"] = json!(std::process::id());
    v["ms"] = json!(now_ms());
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(home().join("fake.log")) {
        let _ = writeln!(f, "{v}");
    }
}

/// (year, month, day) of a day count since 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A UUIDv7: its first 48 bits are the time in ms.
fn new_id() -> String {
    let ms = now_ms();
    let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64 ^ (u64::from(std::process::id()) << 20);
    format!("{:08x}-{:04x}-7{:03x}-8{:03x}-{:012x}", ms >> 16, ms & 0xffff, n & 0xfff, (n >> 12) & 0xfff, (n >> 24) ^ 0x5eed_5eed)
}

fn rollout_for(id: &str) -> PathBuf {
    let ms = u64::from_str_radix(&id.replace('-', "")[..12], 16).unwrap();
    let (y, m, d) = civil((ms / 86_400_000) as i64);
    let secs = ms / 1000 % 86_400;
    home()
        .join("sessions")
        .join(format!("{y:04}"))
        .join(format!("{m:02}"))
        .join(format!("{d:02}"))
        .join(format!("rollout-{y:04}-{m:02}-{d:02}T{:02}-{:02}-{:02}-{id}.jsonl", secs / 3600, secs / 60 % 60, secs % 60))
}

fn find_rollout(dir: &Path, id: &str) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_rollout(&p, id) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&format!("-{id}.jsonl"))) {
            return Some(p);
        }
    }
    None
}

fn append(path: &Path, v: Value) {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(f, "{v}").unwrap();
}

fn new_rollout(id: &str, from: Option<&Path>) -> PathBuf {
    let path = rollout_for(id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    match from {
        Some(src) => {
            fs::copy(src, &path).unwrap();
            append(&path, json!({"type": "fork", "id": id}));
        }
        None => append(&path, json!({"type": "session_meta", "payload": {"id": id}})),
    }
    path
}

fn out(v: Value) {
    let mut o = io::stdout().lock();
    writeln!(o, "{v}").unwrap();
    o.flush().unwrap();
}

fn thread_json(id: &str, path: &Path) -> Value {
    json!({"id": id, "path": path, "preview": "", "source": "appServer"})
}

/// Codex's complaint about the first MCP server among `named` this account does not have.
fn unknown_server(named: Vec<String>) -> Option<String> {
    let c = conf();
    let known = c["mcp_servers"].as_array()?;
    named.into_iter().find(|n| !known.iter().any(|k| k == n.as_str())).map(|n| format!("invalid transport\nin `mcp_servers.{n}`\n"))
}

/// MCP servers a thread's `config` has settings for without defining them (`command` or `url`).
fn servers_in_config(config: &Value) -> Vec<String> {
    let defines = |v: &Value| v.get("command").is_some() || v.get("url").is_some();
    let mut named = Vec::new();
    for (key, value) in config.as_object().into_iter().flatten() {
        if key == "mcp_servers" {
            named.extend(value.as_object().into_iter().flatten().filter(|(_, v)| !defines(v)).map(|(n, _)| n.clone()));
        } else if let Some(rest) = key.strip_prefix("mcp_servers.") {
            if !(defines(value) && !rest.contains('.')) {
                named.push(rest.split('.').next().unwrap_or(rest).to_string());
            }
        }
    }
    named
}

/// The same for the `-c`/`--config` settings of a command line.
fn servers_in_args(args: &[String]) -> Vec<String> {
    let mut named = Vec::new();
    let two_words = args.windows(2).filter(|w| w[0] == "-c" || w[0] == "--config").map(|w| w[1].as_str());
    let one_word = args.iter().filter_map(|a| a.strip_prefix("--config="));
    for setting in two_words.chain(one_word) {
        let Some((key, value)) = setting.split_once('=') else { continue };
        if key == "mcp_servers" {
            if let Some(toml::Value::Table(servers)) = format!("v = {value}").parse::<toml::Table>().ok().and_then(|mut t| t.remove("v")) {
                named.extend(servers.keys().cloned());
            }
        } else if let Some(rest) = key.strip_prefix("mcp_servers.") {
            named.push(rest.split('.').next().unwrap_or(rest).to_string());
        }
    }
    named
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let name = conf()["name"].as_str().unwrap_or("?").to_string();
    if let Some(e) = unknown_server(servers_in_args(&args)) {
        log(json!({"cli": "refused", "args": args}));
        eprintln!("Error: failed to load bootstrap configuration\n\nCaused by:\n    {e}");
        std::process::exit(1);
    }
    match words.as_slice() {
        ["--version", ..] => println!("codex-cli 0.0.0-fake ({name})"),
        ["app-server", "--help", ..] => println!("Usage: codex app-server [OPTIONS] (fake {name})"),
        ["app-server", ..] => app_server(),
        [.., "mcp", "list", "--json"] => {
            log(json!({"cli": "mcp list", "args": args}));
            let servers: Vec<Value> = conf()["mcp_servers"].as_array().into_iter().flatten().map(|n| json!({"name": n, "enabled": true})).collect();
            println!("{}", json!(servers));
        }
        ["exec", "resume", id, rest @ ..] => {
            log(json!({"cli": "exec resume", "thread": id, "prompt": rest.join(" ")}));
            match find_rollout(&home().join("sessions"), id) {
                Some(p) => {
                    append(&p, json!({"type": "user", "text": rest.join(" ")}));
                    println!("resumed {id} on {name}");
                }
                None => {
                    eprintln!("Error: no rollout found for thread id {id}");
                    std::process::exit(1);
                }
            }
        }
        ["exec", rest @ ..] => {
            let id = new_id();
            let p = new_rollout(&id, None);
            append(&p, json!({"type": "user", "text": rest.join(" ")}));
            log(json!({"cli": "exec", "thread": id, "args": args}));
            println!("thread {id} on {name}");
        }
        _ => {
            log(json!({"cli": "other", "args": args}));
            println!("fake {name}: {}", args.join(" "));
        }
    }
}

struct Server {
    loaded: HashSet<String>,
    /// Server request id -> (thread, turn).
    approvals: HashMap<u64, (String, String)>,
    next_request: u64,
}

impl Server {
    fn finish(&self, thread: &str, turn: &str, status: &str, error: Value) {
        if let Some(p) = find_rollout(&home().join("sessions"), thread) {
            append(&p, json!({"type": "turn", "id": turn, "status": status, "by": conf()["name"]}));
        }
        out(json!({"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": turn, "items": [], "status": status, "error": error}}}));
    }

    fn request(&mut self, id: Value, method: &str, p: &Value) {
        let thread = p["threadId"].as_str().unwrap_or("").to_string();
        let refused = if matches!(method, "thread/start" | "thread/resume" | "thread/fork") { unknown_server(servers_in_config(&p["config"])) } else { None };
        let result = match method {
            _ if refused.is_some() => Err(format!("failed to load configuration: {}", refused.unwrap_or_default())),
            "initialize" => Ok(json!({"userAgent": "fake_codex/0.0.0", "codexHome": home(), "platformFamily": "windows", "platformOs": "windows"})),
            "account/read" => Ok(json!({"account": {"type": "chatgpt", "email": format!("{}@example.com", conf()["name"].as_str().unwrap_or("?")), "planType": "pro"}, "requiresOpenaiAuth": true})),
            "account/rateLimits/read" => {
                let rl = conf()["rate_limits"].clone();
                Ok(json!({"rateLimits": rl, "rateLimitsByLimitId": {"codex": rl}}))
            }
            "thread/start" => {
                let tid = new_id();
                let path = new_rollout(&tid, None);
                self.loaded.insert(tid.clone());
                out(json!({"method": "thread/started", "params": {"thread": thread_json(&tid, &path)}}));
                Ok(json!({"thread": thread_json(&tid, &path), "model": p["model"].as_str().unwrap_or("gpt-fake"), "cwd": p["cwd"].as_str().unwrap_or("C:\\")}))
            }
            "thread/resume" => match find_rollout(&home().join("sessions"), &thread) {
                Some(path) => {
                    self.loaded.insert(thread.clone());
                    Ok(json!({"thread": thread_json(&thread, &path), "model": "gpt-fake", "cwd": p["cwd"].as_str().unwrap_or("C:\\")}))
                }
                None => Err(format!("no rollout found for thread id {thread}")),
            },
            "thread/fork" => match find_rollout(&home().join("sessions"), &thread) {
                Some(src) => {
                    let tid = new_id();
                    let path = new_rollout(&tid, Some(&src));
                    self.loaded.insert(tid.clone());
                    Ok(json!({"thread": thread_json(&tid, &path), "model": "gpt-fake", "cwd": "C:\\"}))
                }
                None => Err(format!("no rollout found for thread id {thread}")),
            },
            "thread/unsubscribe" => Ok(json!({"status": if self.loaded.remove(&thread) { "unsubscribed" } else { "notLoaded" }})),
            "turn/start" if !self.loaded.contains(&thread) => Err(format!("thread not found: {thread}")),
            "turn/start" => {
                let turn = new_id();
                out(json!({"id": id, "result": {"turn": {"id": turn, "items": [], "status": "inProgress", "error": null}}}));
                out(json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": turn, "items": [], "status": "inProgress", "error": null}}}));
                let c = conf();
                match c["turn"].as_str().unwrap_or("ok") {
                    "usage_limit" => {
                        let mut rl = c["rate_limits"].clone();
                        rl["primary"]["usedPercent"] = json!(100);
                        out(json!({"method": "account/rateLimits/updated", "params": {"rateLimits": rl}}));
                        self.finish(&thread, &turn, "failed", json!({"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded", "additionalDetails": null}));
                    }
                    "auth" => self.finish(&thread, &turn, "failed", json!({"message": "unauthorized", "codexErrorInfo": "unauthorized", "additionalDetails": null})),
                    "approval" => {
                        let rid = self.next_request;
                        self.next_request += 1;
                        self.approvals.insert(rid, (thread.clone(), turn.clone()));
                        out(json!({"id": rid, "method": "item/commandExecution/requestApproval",
                            "params": {"threadId": thread, "turnId": turn, "itemId": "cmd1", "command": "echo hi", "cwd": "C:\\"}}));
                    }
                    _ => {
                        out(json!({"method": "item/completed", "params": {"threadId": thread, "turnId": turn, "item": {"type": "agentMessage", "id": "m1", "text": format!("done on {}", c["name"].as_str().unwrap_or("?"))}}}));
                        self.finish(&thread, &turn, "completed", Value::Null);
                    }
                }
                return;
            }
            _ => Ok(json!({})),
        };
        out(match result {
            Ok(r) => json!({"id": id, "result": r}),
            Err(e) => json!({"id": id, "error": {"code": -32600, "message": e}}),
        });
    }

    /// The client's answer to an approval request.
    fn answer(&mut self, v: &Value) {
        let Some((thread, turn)) = v["id"].as_u64().and_then(|id| self.approvals.remove(&id)) else {
            log(json!({"unknown_answer": v}));
            return;
        };
        out(json!({"method": "serverRequest/resolved", "params": {"threadId": thread, "requestId": v["id"]}}));
        out(json!({"method": "item/completed", "params": {"threadId": thread, "turnId": turn, "item": {"type": "agentMessage", "id": "m1", "text": format!("approval: {}", v["result"]["decision"])}}}));
        self.finish(&thread, &turn, "completed", Value::Null);
    }
}

fn app_server() {
    log(json!({"started": "app-server"}));
    let mut s = Server { loaded: HashSet::new(), approvals: HashMap::new(), next_request: 0 };
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let method = v["method"].as_str().map(str::to_string);
        log(json!({"got": v}));
        match (method, v.get("id").filter(|i| !i.is_null()).cloned()) {
            (Some(m), Some(id)) => s.request(id, &m, &v["params"]),
            (None, Some(_)) => s.answer(&v),
            _ => {}
        }
    }
    log(json!({"exit": "app-server"}));
}
