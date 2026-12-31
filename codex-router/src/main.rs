//! codex-router: T3 Code (or a terminal) starts this instead of codex.exe.
//!
//! It picks a ChatGPT account for Codex (spend first the weekly quota that resets first; Uzalka's
//! snapshot, refreshed on demand through Uzalka's local hub, Codex's own `account/rateLimits/*`
//! readings for what Uzalka cannot answer) and runs the real codex.exe with `CODEX_HOME` set to that
//! account's folder.
//!
//! Two ways of running:
//! - `codex app-server` (what T3 keeps running): the router is a JSON-RPC proxy in front of one real
//!   `codex app-server` per account, started when first needed. Each thread lives on one of them;
//!   between turns a thread can move to another account (its rollout file is copied over and resumed
//!   there), without ending the app-server T3 talks to. See `proxy`.
//! - anything else (`exec`, `resume`, the TUI, `--version`, `mcp ...`): the account is chosen once,
//!   a resumed thread's rollout is copied there if needed, and codex.exe runs with stdio inherited.
//!
//! The router's own folder goes first on the PATH of the codex.exe it starts, and the router is
//! named codex.exe there: a `codex` started from inside a chat comes back through the router.
//!
//! Files next to the exe: `router.json` (config) and `state/` (log, live quota, usage answers,
//! thread index, test switch `force-account.txt`, backups of overwritten rollouts).

mod mcp;
mod proxy;
mod quota;
mod rollout;

use quota::{choose, Data, Score};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Set on every codex.exe the router starts, to the account folder it was given. A nested call whose
/// `CODEX_HOME` still equals it inherited the account; a different one was chosen by the caller.
pub const MARK_VAR: &str = "CODEX_ROUTER_HOME";
/// Subcommands that start or continue a conversation: these are routed.
const THREAD_COMMANDS: [&str; 6] = ["exec", "e", "resume", "fork", "review", "agents"];
/// Subcommands that act on one saved thread by id: they run where the thread is.
const BY_ID_COMMANDS: [&str; 4] = ["archive", "unarchive", "delete", "queue"];
/// Options of `codex` (and `codex exec`) that take a value: the word after them is not a subcommand.
const VALUE_FLAGS: [&str; 16] =
    ["-c", "--config", "--enable", "--disable", "-m", "--model", "-p", "--profile", "-s", "--sandbox", "-a", "--ask-for-approval", "-C", "--cd", "-i", "--image"];

pub struct Account {
    pub name: String,
    pub config_dir: PathBuf,
    pub only_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
}

pub struct Config {
    pub codex_exe: PathBuf,
    pub usage_json: PathBuf,
    pub max_snapshot_age_minutes: f64,
    /// Usage data older than this is asked again before a decision.
    pub fresh_minutes: f64,
    pub switch_below_percent: f64,
    /// A new thread starts only on an account with at least this much left, if there is one.
    pub new_chat_min_percent: f64,
    /// A thread moves to an account whose weekly quota resets within this many hours.
    pub burn_soon_hours: f64,
    /// Running commands hold a thread on its account until quota drops below this.
    pub leave_with_tasks_below_percent: f64,
    /// The account T3's status checks show (email, plan, limits) and `--version` runs on.
    pub face_account: usize,
    pub route_nested: bool,
    pub accounts: Vec<Account>,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Expands `%NAME%` the way Windows paths do.
pub fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                out.push_str(&std::env::var(name).unwrap_or_else(|_| format!("%{name}%")));
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn norm_path(s: &str) -> String {
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

pub fn under(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}\\"))
}

pub fn allowed_here(account: &Account, cwd: &str) -> bool {
    (account.only_paths.is_empty() || account.only_paths.iter().any(|p| under(cwd, p))) && !account.exclude_paths.iter().any(|p| under(cwd, p))
}

/// Accounts allowed to run a thread in this folder (all of them for an unknown folder).
pub fn allowed_accounts(cfg: &Config, cwd: Option<&str>) -> Vec<usize> {
    (0..cfg.accounts.len()).filter(|&i| cwd.is_none_or(|c| allowed_here(&cfg.accounts[i], &norm_path(c)))).collect()
}

/// Both paths lead to the same file or folder (junctions and links resolved).
pub fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

pub fn load_config(path: &Path) -> Result<Config, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("bad {}: {e}", path.display()))?;
    let path_of = |key: &str| v[key].as_str().map(|s| PathBuf::from(expand_env(s))).ok_or(format!("{key} is missing in router.json"));
    let list = |a: &Value| a.as_array().map(|x| x.iter().filter_map(|p| p.as_str().map(|s| norm_path(&expand_env(s)))).collect()).unwrap_or_default();
    let mut accounts = Vec::new();
    for a in v["accounts"].as_array().ok_or("accounts is missing in router.json")? {
        accounts.push(Account {
            name: a["name"].as_str().ok_or("account without name")?.to_string(),
            config_dir: PathBuf::from(expand_env(a["config_dir"].as_str().ok_or("account without config_dir")?)),
            only_paths: list(&a["only_paths"]),
            exclude_paths: list(&a["exclude_paths"]),
        });
    }
    if accounts.is_empty() {
        return Err("router.json has no accounts".into());
    }
    let face_account = match v["face_account"].as_str() {
        Some(name) => accounts.iter().position(|a| a.name == name).ok_or(format!("face_account {name} is not in accounts"))?,
        None => 0,
    };
    Ok(Config {
        codex_exe: path_of("codex_exe")?,
        usage_json: path_of("usage_json")?,
        max_snapshot_age_minutes: v["max_snapshot_age_minutes"].as_f64().unwrap_or(120.0),
        fresh_minutes: v["fresh_minutes"].as_f64().unwrap_or(5.0),
        switch_below_percent: v["switch_below_percent"].as_f64().unwrap_or(10.0),
        new_chat_min_percent: v["new_chat_min_percent"].as_f64().unwrap_or(20.0),
        burn_soon_hours: v["burn_soon_hours"].as_f64().unwrap_or(6.0),
        leave_with_tasks_below_percent: v["leave_with_tasks_below_percent"].as_f64().unwrap_or(2.0),
        face_account,
        route_nested: v["route_nested"].as_bool().unwrap_or(true),
        accounts,
    })
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(fs::read_to_string(path).ok()?.trim_start_matches('\u{feff}')).ok()
}

pub fn write_json(path: &Path, v: &Value) {
    // Its own temporary file per write: two routers may write the same file.
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), WRITES.fetch_add(1, Ordering::Relaxed)));
    if fs::write(&tmp, serde_json::to_string_pretty(v).unwrap_or_default()).is_err() {
        return;
    }
    // Another router reading the file at this moment makes the rename fail on Windows.
    for _ in 0..5 {
        if fs::rename(&tmp, path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_file(&tmp);
}

/// Runs `f` holding a short lock file. A lock older than 10 s was left by a router that died; after
/// 2 s of waiting `f` runs anyway.
pub fn locked<T>(lock: &Path, f: impl FnOnce() -> T) -> T {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut taken = false;
    while Instant::now() < deadline {
        if fs::OpenOptions::new().write(true).create_new(true).open(lock).is_ok() {
            taken = true;
            break;
        }
        if fs::metadata(lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(10)) {
            let _ = fs::remove_file(lock);
            continue;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let out = f();
    if taken {
        let _ = fs::remove_file(lock);
    }
    out
}

/// Read-modify-write of a JSON file under a short lock: several routers may change it at once.
pub fn update_json(path: &Path, change: impl FnOnce(&mut Value)) {
    locked(&path.with_extension("lock"), || {
        let mut v = read_json(path).filter(Value::is_object).unwrap_or_else(|| json!({}));
        change(&mut v);
        write_json(path, &v);
    });
}

#[derive(Clone)]
pub struct Log {
    pub path: PathBuf,
}

impl Log {
    pub fn write(&self, mut v: Value) {
        v["ts"] = json!(now_ms());
        v["pid"] = json!(std::process::id());
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(format!("{v}\n").as_bytes());
        }
    }
}

/// Everything a decision needs: config, the folder of `state/`, the log.
pub struct Router {
    pub cfg: Config,
    pub state: PathBuf,
    pub home: PathBuf,
    pub log: Log,
}

impl Router {
    pub fn account_named(&self, name: &str) -> Option<usize> {
        self.cfg.accounts.iter().position(|a| a.name == name)
    }

    pub fn forced(&self) -> Option<String> {
        fs::read_to_string(self.state.join("force-account.txt")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// Scores of every account on data as fresh as asked.
    pub fn scores(&self, data: Data, which: &[usize]) -> Vec<Score> {
        let max_age_ms = match data {
            Data::AsIs => None,
            Data::Fresh => Some((self.cfg.fresh_minutes * 60_000.0) as u64),
            Data::Newest => Some(30_000),
        };
        if let Some(age) = max_age_ms {
            quota::refresh_stale(self, which, age);
        }
        let snapshot = quota::read_snapshot(&self.cfg);
        let now = now_ms();
        self.cfg.accounts.iter().map(|a| quota::score(self, &snapshot, a, now)).collect()
    }

    /// MCP servers the face account has and account i does not: settings T3 sends for them must not
    /// reach account i (see `mcp`).
    pub fn mcp_missing(&self, i: usize) -> BTreeSet<String> {
        let face = self.cfg.face_account;
        if i == face {
            return BTreeSet::new();
        }
        mcp::missing(&self.cfg.accounts[face].config_dir, &self.cfg.accounts[i].config_dir)
    }

    /// A codex.exe for this account: `CODEX_HOME` set and marked, the router first on the PATH.
    pub fn command(&self, account: &Account, args: &[OsString]) -> Command {
        let mut cmd = Command::new(&self.cfg.codex_exe);
        cmd.args(args).env("CODEX_HOME", &account.config_dir).env(MARK_VAR, &account.config_dir);
        if self.cfg.route_nested {
            // `codex` typed in a chat finds the router first; nothing outside this process tree changes.
            let mut path = OsString::from(self.home.as_os_str());
            if let Some(old) = std::env::var_os("PATH") {
                path.push(";");
                path.push(old);
            }
            cmd.env("PATH", path);
        }
        cmd
    }
}

/// How the command line asks codex to run.
#[derive(Debug, PartialEq)]
enum Invocation {
    /// The multiplexed app server T3 keeps running.
    AppServer,
    /// A new or continued conversation: `exec`, `resume`, `fork`, `review`, the TUI.
    Thread { resume: Option<String>, fork: Option<String>, cwd: Option<String> },
    /// A command on one saved thread (`archive <id>`...): runs where the thread is.
    ById(Option<String>),
    /// Everything else (`--version`, `--help`, `login`, `mcp`...): the face account.
    Face,
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// Words of the command line that are not options or option values.
fn positionals(args: &[String]) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut skip = false;
    for (i, a) in args.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        if a == "--" {
            break;
        }
        if a.starts_with('-') {
            skip = VALUE_FLAGS.contains(&a.as_str());
            continue;
        }
        out.push((i, a.as_str()));
    }
    out
}

/// Value of `--name value` or `--name=value`.
fn flag(args: &[String], names: &[&str]) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        for n in names {
            if a == n {
                return args.get(i + 1).filter(|v| !v.starts_with('-')).cloned();
            }
            if let Some(v) = a.strip_prefix(n).and_then(|r| r.strip_prefix('=')) {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn invocation(args: &[String]) -> Invocation {
    let words = positionals(args);
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    let version = args.iter().take_while(|a| *a != "--").any(|a| a == "--version" || a == "-V");
    let first = words.first().map(|w| w.1);
    let second = words.get(1).map(|w| w.1);
    if help || version {
        return Invocation::Face;
    }
    let cwd = flag(args, &["--cd", "-C"]);
    match first {
        // `app-server daemon`, `generate-ts`... are tooling, not the server.
        Some("app-server") if second.is_none() => Invocation::AppServer,
        Some("resume") => Invocation::Thread { resume: second.filter(|s| is_uuid(s)).map(str::to_string), fork: None, cwd },
        Some("exec" | "e") if second == Some("resume") => {
            Invocation::Thread { resume: words.get(2).map(|w| w.1).filter(|s| is_uuid(s)).map(str::to_string), fork: None, cwd }
        }
        Some("fork") => Invocation::Thread { resume: None, fork: second.filter(|s| is_uuid(s)).map(str::to_string), cwd },
        Some(c) if THREAD_COMMANDS.contains(&c) => Invocation::Thread { resume: None, fork: None, cwd },
        Some(c) if BY_ID_COMMANDS.contains(&c) => Invocation::ById(words.iter().skip(1).map(|w| w.1).find(|s| is_uuid(s)).map(str::to_string)),
        // No subcommand, or a prompt: the interactive TUI.
        None => Invocation::Thread { resume: None, fork: None, cwd },
        Some(_) if !is_subcommand(first.unwrap_or("")) => Invocation::Thread { resume: None, fork: None, cwd },
        Some(_) => Invocation::Face,
    }
}

/// A word codex reads as a subcommand (anything else first on the line is the TUI's prompt).
fn is_subcommand(w: &str) -> bool {
    const OTHERS: [&str; 19] = [
        "login", "logout", "mcp", "plugin", "app-server", "remote-control", "app", "completion", "update", "doctor", "sandbox", "debug", "apply", "a",
        "migrate-rollouts", "migrate-nfs-db", "cloud", "exec-server", "features",
    ];
    THREAD_COMMANDS.contains(&w) || BY_ID_COMMANDS.contains(&w) || OTHERS.contains(&w) || w == "help" || w == "mcp-server"
}

/// The job `contain_children` made.
#[cfg(windows)]
fn contain_children() {
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of_val(&info) as u32);
        AssignProcessToJobObject(job, GetCurrentProcess());
        // The handle is kept open on purpose: it closes when the router exits, and every codex.exe
        // the router started (and what they started) ends with it.
    }
}

/// The router's stdin, stdout and stderr are T3's pipes. Windows gives every inheritable handle to every
/// process started with inheritance: a command codex leaves running would hold T3's stdout open after the
/// router is gone. Only the copies made for a child on purpose (`Stdio::inherit` duplicates the handle)
/// are inherited after this.
#[cfg(windows)]
fn keep_std_handles_private() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    unsafe {
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(id);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// T3 starts the router without a console; a console program started from there would get its own
/// visible window unless we ask for none.
#[cfg(windows)]
pub fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null() {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(not(windows))]
fn contain_children() {}

#[cfg(not(windows))]
fn keep_std_handles_private() {}

#[cfg(not(windows))]
pub fn hide_console(_: &mut Command) {}

/// What `--router-explain` prints and every direct start logs: each account and the choice.
fn decision_json(r: &Router, scores: &[Score], allowed: &[usize], chosen: usize, reason: &str, now: u64) -> Value {
    let snapshot = quota::read_snapshot(&r.cfg);
    json!({
        "accounts": r.cfg.accounts.iter().enumerate().zip(scores).map(|((i, a), s)| json!({
            "account": a.name,
            "config_dir": a.config_dir,
            "allowed": allowed.contains(&i),
            "face": i == r.cfg.face_account,
            "login": if quota::login_dead(a) { "dead: sign in with `codex login` and CODEX_HOME set to this folder" } else { "ok" },
            "left_percent": s.as_ref().ok().map(|q| q.left),
            "weekly_reset_in_h": s.as_ref().ok().and_then(|q| q.weekly_reset_ms).map(|t| (t.saturating_sub(now) as f64 / 360_000.0).round() / 10.0),
            "detail": match s { Ok(q) => q.detail.clone(), Err(e) => e.clone() },
            "sources": quota::sources(r, &snapshot, a, now),
        })).collect::<Vec<_>>(),
        "chosen": r.cfg.accounts[chosen].name,
        "reason": reason,
    })
}

/// How long `codex mcp list` may take to answer before a run goes on without asking.
const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// The MCP servers account `i` has for a run with these arguments, as codex itself lists them: its
/// `config.toml` does not show the servers of a project it trusts or of a profile. `None` when codex
/// does not say.
fn mcp_listed(r: &Router, i: usize, args: &[OsString]) -> Option<BTreeSet<String>> {
    let mut list = mcp::config_args(args);
    list.extend(["mcp", "list", "--json"].map(OsString::from));
    let mut cmd = r.command(&r.cfg.accounts[i], &list);
    // Which project's servers count depends on the folder.
    if let Some(cwd) = mcp::cwd_arg(args) {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    hide_console(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(MCP_LIST_TIMEOUT).ok();
    if out.is_none() {
        let _ = child.kill();
    }
    let done = child.wait().ok()?;
    mcp::listed(&out.filter(|_| done.success())?)
}

/// The command line for account `chosen` without the settings of MCP servers it does not have (see
/// `mcp`), and the servers whose settings were left out.
fn fit_mcp_settings(r: &Router, chosen: usize, args: &[OsString]) -> (Vec<OsString>, Vec<String>) {
    if chosen == r.cfg.face_account {
        return (args.to_vec(), Vec::new());
    }
    let account = &r.cfg.accounts[chosen];
    // What the two `config.toml` say. With a profile they are not all the config codex reads: then
    // every server the settings name is asked about.
    let by_files = mcp::strip_args(args, &r.mcp_missing(chosen));
    let ((args, mut dropped), defined) = match mcp::has_profile(args) {
        true => ((args.to_vec(), Vec::new()), BTreeSet::new()),
        false => (by_files.clone(), mcp::defined(&account.config_dir).unwrap_or_default()),
    };
    // Servers the settings name and the files do not explain: codex is asked.
    let unexplained: BTreeSet<String> = mcp::named_in_args(&args).difference(&defined).cloned().collect();
    if unexplained.is_empty() {
        return (args, dropped);
    }
    let Some(listed) = mcp_listed(r, chosen, &args) else {
        r.log.write(json!({"event": "mcp_list_failed", "account": account.name, "servers": unexplained}));
        return by_files;
    };
    let unknown: BTreeSet<String> = unexplained.difference(&listed).cloned().collect();
    let (args, more) = mcp::strip_args(&args, &unknown);
    dropped.extend(more);
    (args, dropped)
}

/// A direct run: choose, copy a resumed thread over if needed, run codex.exe with stdio inherited.
fn run_direct(r: &Router, args: &[OsString], text: &[String], how: Invocation, explain: bool) -> i32 {
    let now = now_ms();
    let all: Vec<usize> = (0..r.cfg.accounts.len()).collect();
    let (mut chosen, mut reason, scores, allowed, source) = match &how {
        Invocation::Thread { resume, fork, cwd } => {
            let cwd = cwd.clone().or_else(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()));
            let allowed = allowed_accounts(&r.cfg, cwd.as_deref());
            let scores = r.scores(Data::Fresh, &allowed);
            let id = resume.as_ref().or(fork.as_ref());
            let copies = id.map(|id| rollout::find(r, id)).unwrap_or_default();
            let holder = rollout::holder(&copies, id.and_then(|id| rollout::indexed_owner(r, id)));
            // A fork is a new thread: it may start anywhere, its source is copied there.
            let (c, why) = locked(&r.state.join("choose.lock"), || {
                choose(&r.cfg, &scores, &allowed, if fork.is_some() { None } else { holder.map(|h| copies[h].account) }, r.forced().as_deref(), &[], now)
            });
            (c, why, scores, allowed, holder.map(|h| copies[h].clone()))
        }
        Invocation::ById(id) => {
            let owner = id.as_deref().and_then(|id| {
                let copies = rollout::find(r, id);
                rollout::holder(&copies, rollout::indexed_owner(r, id)).map(|h| copies[h].account)
            });
            let scores = r.scores(Data::AsIs, &all);
            match owner {
                Some(o) => (o, "the thread lives here".to_string(), scores, all, None),
                None => (r.cfg.face_account, "face account".to_string(), scores, all, None),
            }
        }
        _ => (r.cfg.face_account, "face account (version, help, login, tools)".to_string(), r.scores(Data::AsIs, &all), all, None),
    };
    let id = match &how {
        Invocation::Thread { resume, fork, .. } => resume.clone().or(fork.clone()),
        _ => None,
    };
    if let (Some(src), Some(id)) = (&source, &id) {
        if src.account != chosen {
            let blocked = quota::blocked(&scores[src.account]);
            match rollout::migrate(r, id, src, chosen, blocked) {
                Ok(dst) => r.log.write(json!({"event": "rollout_copied", "id": id, "from": src.path, "to": dst})),
                Err(e) => {
                    r.log.write(json!({"event": "rollout_copy_failed", "id": id, "error": e}));
                    reason = format!("copy to {} failed ({e}), stays on {}", r.cfg.accounts[chosen].name, r.cfg.accounts[src.account].name);
                    chosen = src.account;
                }
            }
        }
    }
    let mut decision = decision_json(r, &scores, &allowed, chosen, &reason, now);
    if explain {
        println!("{}", serde_json::to_string_pretty(&decision).unwrap_or_default());
        return 0;
    }
    let (args, mcp_dropped) = fit_mcp_settings(r, chosen, args);
    decision["event"] = json!("start");
    decision["args"] = json!(text);
    decision["thread"] = json!(id);
    if !mcp_dropped.is_empty() {
        decision["mcp_settings_dropped"] = json!(mcp_dropped);
    }
    r.log.write(decision);
    let mut cmd = r.command(&r.cfg.accounts[chosen], &args);
    hide_console(&mut cmd);
    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("codex-router: cannot start {}: {e}", r.cfg.codex_exe.display());
            1
        }
    };
    if let (Invocation::Thread { .. }, Some(id)) = (&how, &id) {
        rollout::remember(r, id, chosen, None);
    }
    r.log.write(json!({"event": "exit", "account": r.cfg.accounts[chosen].name, "code": code}));
    code
}

fn main() {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let explain = args.first().is_some_and(|a| a == "--router-explain");
    if explain {
        args.remove(0);
    }
    let text: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let exe = std::env::current_exe().unwrap_or_default();
    let home = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let state = home.join("state");
    for sub in ["live", "usage", "backups"] {
        let _ = fs::create_dir_all(state.join(sub));
    }
    let log = Log { path: state.join("router.log") };
    let cfg = match load_config(&home.join("router.json")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("codex-router: {e}");
            std::process::exit(2);
        }
    };
    if same_file(&cfg.codex_exe, &exe) {
        eprintln!("codex-router: codex_exe in router.json points at the router itself");
        std::process::exit(2);
    }
    // cmd and PowerShell may prefer codex.cmd on the PATH over codex.exe: one next to the router
    // sends them here too.
    let wrapper = home.join("codex.cmd");
    if cfg.route_nested && !wrapper.exists() {
        let _ = fs::write(&wrapper, "@\"%~dp0codex.exe\" %*\r\n");
    }
    contain_children();
    keep_std_handles_private();
    let r = Router { cfg, state, home, log };

    // A `codex` started inside a chat comes here too. If its caller chose the account, that is not
    // the router's business.
    let incoming = std::env::var("CODEX_HOME").ok();
    let mark = std::env::var(MARK_VAR).ok();
    if !explain && mark.is_some() && incoming.as_deref().map(norm_path) != mark.as_deref().map(norm_path) {
        r.log.write(json!({"event": "pass_through", "args": text, "codex_home": incoming}));
        let mut cmd = Command::new(&r.cfg.codex_exe);
        cmd.args(&args);
        hide_console(&mut cmd);
        std::process::exit(cmd.status().ok().and_then(|s| s.code()).unwrap_or(1));
    }

    let how = if explain { Invocation::Thread { resume: None, fork: None, cwd: None } } else { invocation(&text) };
    let code = match how {
        Invocation::AppServer => proxy::run(r, args),
        how => run_direct(&r, &args, &text, how, explain),
    };
    std::process::exit(code);
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn account(name: &str, only: &[&str], exclude: &[&str]) -> Account {
        Account {
            name: name.into(),
            config_dir: PathBuf::from(format!(r"C:\x\.codex-{name}")),
            only_paths: only.iter().map(|p| norm_path(p)).collect(),
            exclude_paths: exclude.iter().map(|p| norm_path(p)).collect(),
        }
    }

    pub fn config(accounts: Vec<Account>) -> Config {
        Config {
            codex_exe: "c".into(),
            usage_json: "u".into(),
            max_snapshot_age_minutes: 120.0,
            fresh_minutes: 5.0,
            switch_below_percent: 10.0,
            new_chat_min_percent: 20.0,
            burn_soon_hours: 6.0,
            leave_with_tasks_below_percent: 2.0,
            face_account: 0,
            route_nested: true,
            accounts,
        }
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    const ID: &str = "01a25545-3b27-70e2-b674-f54857676da1";

    #[test]
    fn reads_what_the_command_line_asks_for() {
        let thread = |resume: Option<&str>, fork: Option<&str>, cwd: Option<&str>| Invocation::Thread {
            resume: resume.map(str::to_string),
            fork: fork.map(str::to_string),
            cwd: cwd.map(str::to_string),
        };
        assert_eq!(invocation(&words("app-server")), Invocation::AppServer);
        assert_eq!(invocation(&words("-c model=\"x\" app-server")), Invocation::AppServer);
        assert_eq!(invocation(&words("app-server --help")), Invocation::Face);
        assert_eq!(invocation(&words("app-server generate-ts --out x")), Invocation::Face);
        assert_eq!(invocation(&words("--version")), Invocation::Face);
        assert_eq!(invocation(&words("-V")), Invocation::Face);
        assert_eq!(invocation(&words("mcp list --json")), Invocation::Face);
        assert_eq!(invocation(&words("login status")), Invocation::Face);
        assert_eq!(invocation(&words("exec --ephemeral -C D:\\w hello")), thread(None, None, Some("D:\\w")));
        assert_eq!(invocation(&words(&format!("exec resume {ID} go on"))), thread(Some(ID), None, None));
        assert_eq!(invocation(&words(&format!("resume {ID}"))), thread(Some(ID), None, None));
        assert_eq!(invocation(&words("resume --last")), thread(None, None, None));
        assert_eq!(invocation(&words(&format!("fork {ID}"))), thread(None, Some(ID), None));
        assert_eq!(invocation(&words("-m gpt-6 fix the bug")), thread(None, None, None));
        assert_eq!(invocation(&words("")), thread(None, None, None));
        assert_eq!(invocation(&words(&format!("archive {ID}"))), Invocation::ById(Some(ID.to_string())));
    }

    #[test]
    fn folder_rules() {
        let work = account("work", &[r"D:\work\acme"], &[]);
        let personal = account("personal", &[], &["d:/work/acme"]);
        for (cwd, w, p) in [(r"d:\work\acme\app", true, false), (r"d:\work\acme", true, false), (r"d:\work\acme-other", false, true), (r"d:\projects\x", false, true)] {
            let cwd = norm_path(cwd);
            assert_eq!((allowed_here(&work, &cwd), allowed_here(&personal, &cwd)), (w, p), "{cwd}");
        }
        let cfg = config(vec![work, personal]);
        assert_eq!(allowed_accounts(&cfg, Some(r"D:\work\acme\x")), vec![0]);
        assert_eq!(allowed_accounts(&cfg, None), vec![0, 1]);
    }

    #[test]
    fn example_config_loads() {
        let cfg = load_config(&Path::new(env!("CARGO_MANIFEST_DIR")).join("router.example.json")).unwrap();
        assert_eq!(cfg.accounts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["personal", "work"]);
        assert_eq!(cfg.face_account, 0);
        assert!(cfg.codex_exe.to_string_lossy().ends_with(r"bin\codex.exe"));
    }

    #[test]
    fn config_defaults_and_face() {
        let dir = std::env::temp_dir().join(format!("codex-router-cfg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("router.json");
        fs::write(&path, r#"{"codex_exe": "c.exe", "usage_json": "u.json", "face_account": "b", "accounts": [{"name": "a", "config_dir": "%NOPE_X%\\a"}, {"name": "b", "config_dir": "d"}]}"#).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!((cfg.face_account, cfg.switch_below_percent, cfg.new_chat_min_percent, cfg.route_nested), (1, 10.0, 20.0, true));
        assert_eq!(cfg.accounts[0].config_dir, PathBuf::from("%NOPE_X%\\a"));
        fs::write(&path, r#"{"codex_exe": "c", "usage_json": "u", "face_account": "zz", "accounts": [{"name": "a", "config_dir": "d"}]}"#).unwrap();
        assert!(load_config(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
