//! MCP server settings that follow a thread to an account that does not have the server.
//!
//! T3 learns the MCP servers from `codex mcp list`, which runs on the face account, and then sends
//! settings for each of them with every thread: `mcp_servers.<name>.env.T3CODE_THREAD_ID` in the
//! `config` of `thread/start`, `-c mcp_servers.<name>.enabled=false` for `exec`. Codex merges such a
//! setting into its config. For a server the thread's account does not define, what comes out is a
//! server with no `command` and no `url`, and codex refuses the whole config:
//!
//! ```text
//! failed to load configuration: invalid transport
//! in `mcp_servers.<name>`
//! ```
//!
//! So on the way to an account other than the face, settings of the servers that the face account's
//! `config.toml` defines and that account's does not are dropped (`missing`). What the two files do
//! not show (a server of a project only the face account trusts, of a profile) codex itself tells.
//! An app server answers a request: when it refuses a config over a server (`refused_server`), that
//! server's settings are dropped and the same is asked again. A direct run has no answer to read, so
//! codex is asked before it, the way T3 asked the face account: `mcp list` on that account, in that
//! folder (`config_args`, `listed`). A server the settings define themselves (as T3's own `t3-code`
//! is) is never dropped. Such a thread runs without the server, as any thread of that account does.

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;

const ROOT: &str = "mcp_servers";
/// A server needs one of these to start: settings that carry one define the server themselves.
const TRANSPORT_KEYS: [&str; 2] = ["command", "url"];

/// Servers the `config.toml` of this `CODEX_HOME` defines: entries of `mcp_servers` with a `command`
/// or a `url`. No file: none. A file that cannot be read as TOML: unknown.
pub fn defined(config_dir: &Path) -> Option<BTreeSet<String>> {
    match fs::read_to_string(config_dir.join("config.toml")) {
        Ok(text) => defined_in(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(BTreeSet::new()),
        Err(_) => None,
    }
}

fn defined_in(text: &str) -> Option<BTreeSet<String>> {
    let config: toml::Table = text.trim_start_matches('\u{feff}').parse().ok()?;
    let servers = config.get(ROOT).and_then(toml::Value::as_table);
    Some(servers.into_iter().flatten().filter(|(_, server)| TRANSPORT_KEYS.iter().any(|k| server.get(*k).is_some())).map(|(name, _)| name.clone()).collect())
}

/// Servers the face account defines and `account` does not. Nothing when either config is unknown:
/// then the settings go through as they came.
pub fn missing(face: &Path, account: &Path) -> BTreeSet<String> {
    match (defined(face), defined(account)) {
        (Some(f), Some(a)) => f.difference(&a).cloned().collect(),
        _ => BTreeSet::new(),
    }
}

/// The server a dotted settings key is about and the rest of the key after its name (empty for the
/// server's whole table). Codex splits such keys on every dot, quotes or not.
fn server_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.trim().strip_prefix(ROOT)?.strip_prefix('.')?;
    Some(rest.split_once('.').unwrap_or((rest, "")))
}

fn has_transport(server: &Value) -> bool {
    TRANSPORT_KEYS.iter().any(|k| server.get(*k).is_some_and(|v| !v.is_null()))
}

/// Drops the settings of `missing` servers from a thread's `config` (dotted keys as T3 sends them,
/// or a nested `mcp_servers` table). A server the settings define themselves stays. Returns the
/// servers whose settings were dropped.
pub fn strip_config(config: &mut Map<String, Value>, missing: &BTreeSet<String>) -> Vec<String> {
    if missing.is_empty() {
        return Vec::new();
    }
    let mut own = BTreeSet::new();
    for (key, value) in config.iter() {
        if key.trim() == ROOT {
            own.extend(value.as_object().into_iter().flatten().filter(|(_, server)| has_transport(server)).map(|(name, _)| name.clone()));
        } else if let Some((name, field)) = server_key(key) {
            if (TRANSPORT_KEYS.contains(&field) && !value.is_null()) || (field.is_empty() && has_transport(value)) {
                own.insert(name.to_string());
            }
        }
    }
    let gone = |name: &str| missing.contains(name) && !own.contains(name);
    let mut dropped = BTreeSet::new();
    config.retain(|key, value| {
        if key.trim() == ROOT {
            // The table stays even when nothing is left in it: codex takes a whole table as a
            // replacement of what was set for `mcp_servers` before it, and `{}` still is one.
            if let Some(servers) = value.as_object_mut() {
                servers.retain(|name, _| {
                    if gone(name) {
                        dropped.insert(name.clone());
                    }
                    !gone(name)
                });
            }
            return true;
        }
        match server_key(key) {
            Some((name, _)) if gone(name) => {
                dropped.insert(name.to_string());
                false
            }
            _ => true,
        }
    });
    dropped.into_iter().collect()
}

/// The server codex refused a config over, from its message: the reason, then
/// "in `mcp_servers.<name>`". The reason is "invalid transport" for settings of a server the account
/// does not define, "env is not supported for streamable_http" and the like for one it defines
/// another way (a `url` where the face account has a `command`): either way the settings do not fit.
pub fn refused_server(message: &str) -> Option<&str> {
    let (_, rest) = message.split_once("in `mcp_servers.")?;
    rest.split(['`', '.']).next().filter(|name| !name.is_empty())
}

/// One `-c key=value` of a command line.
struct Setting {
    /// Index of its first word and how many words it takes (`--config=key=value` is one).
    at: usize,
    words: usize,
    key: String,
    value: String,
}

/// Options that decide how codex reads its config: `-c key=value` and what picks other config files.
const CONFIG_FLAGS: [&str; 6] = ["-c", "--config", "-p", "--profile", "--enable", "--disable"];
const SETTING_FLAGS: [&str; 2] = ["-c", "--config"];
const PROFILE_FLAGS: [&str; 2] = ["-p", "--profile"];
const CWD_FLAGS: [&str; 2] = ["-C", "--cd"];

/// A word that is one of `flags` with its value in the same word: `--config=x`, `-c=x`, `-cx`.
fn joined<'a>(word: &'a str, flags: &[&'static str]) -> Option<(&'static str, &'a str)> {
    for flag in flags.iter().copied() {
        let long = flag.starts_with("--");
        // A short option takes the rest of the word as its value, with or without `=`.
        match word.strip_prefix(flag) {
            Some(rest) if long => {
                if let Some(value) = rest.strip_prefix('=') {
                    return Some((flag, value));
                }
            }
            Some(rest) if !rest.is_empty() && !word.starts_with("--") => return Some((flag, rest.strip_prefix('=').unwrap_or(rest))),
            _ => {}
        }
    }
    None
}

/// The options of a command line among `flags`, up to `--`, as codex reads them: (index of the first
/// word, words taken, option, its value).
fn options<'a>(args: &'a [OsString], flags: &[&'static str]) -> Vec<(usize, usize, &'static str, &'a str)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let Some(a) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if a == "--" {
            break;
        }
        let words = if let Some(flag) = flags.iter().copied().find(|f| *f == a) {
            if let Some(value) = args.get(i + 1).and_then(|v| v.to_str()) {
                out.push((i, 2, flag, value));
            }
            2
        } else if crate::VALUE_FLAGS.contains(&a) {
            // Another option's value is not one of these, whatever it looks like.
            2
        } else {
            if let Some((flag, value)) = joined(a, flags) {
                out.push((i, 1, flag, value));
            }
            1
        };
        i += words;
    }
    out
}

/// The `-c`/`--config` settings of a command line.
fn settings(args: &[OsString]) -> Vec<Setting> {
    options(args, &SETTING_FLAGS)
        .into_iter()
        .filter_map(|(at, words, _, text)| text.split_once('=').map(|(key, value)| Setting { at, words, key: key.trim().to_string(), value: value.to_string() }))
        .collect()
}

/// The folder a command line asks codex to work in (`-C`, `--cd`; the last one counts).
pub fn cwd_arg(args: &[OsString]) -> Option<&str> {
    options(args, &CWD_FLAGS).last().map(|(_, _, _, dir)| *dir)
}

/// Whether a command line picks a profile: a config file of its own, next to `config.toml`.
pub fn has_profile(args: &[OsString]) -> bool {
    !options(args, &PROFILE_FLAGS).is_empty()
}

/// Whether the value of a `-c` sets something of an MCP server.
fn is_mcp_setting(text: &str) -> bool {
    let key = text.split_once('=').map_or(text, |(key, _)| key).trim();
    key == ROOT || server_key(key).is_some()
}

/// The config options of a command line without the settings of MCP servers: what `codex mcp list`
/// takes to list the servers a run with this command line would have. Of several profiles codex
/// takes the last, and `mcp list` takes only one.
pub fn config_args(args: &[OsString]) -> Vec<OsString> {
    let options = options(args, &CONFIG_FLAGS);
    let profile = options.iter().rposition(|(_, _, flag, _)| PROFILE_FLAGS.contains(flag));
    options
        .iter()
        .enumerate()
        .filter(|(n, (_, _, flag, value))| if PROFILE_FLAGS.contains(flag) { Some(*n) == profile } else { !(SETTING_FLAGS.contains(flag) && is_mcp_setting(value)) })
        .flat_map(|(_, (at, words, _, _))| args[*at..*at + *words].iter().cloned())
        .collect()
}

/// The servers in what `codex mcp list --json` prints.
pub fn listed(json: &str) -> Option<BTreeSet<String>> {
    let servers: Value = serde_json::from_str(json).ok()?;
    servers.as_array()?.iter().map(|server| server["name"].as_str().map(str::to_string)).collect()
}

/// The value of a `-c key=value` as codex reads it: TOML.
fn toml_value(text: &str) -> Option<toml::Value> {
    format!("v = {text}").parse::<toml::Table>().ok()?.remove("v")
}

fn toml_has_transport(server: &toml::Value) -> bool {
    TRANSPORT_KEYS.iter().any(|k| server.get(*k).is_some())
}

/// Servers the settings name, and those among them the settings define themselves.
fn servers_in(settings: &[Setting]) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut named, mut own) = (BTreeSet::new(), BTreeSet::new());
    for s in settings {
        if s.key == ROOT {
            let Some(toml::Value::Table(servers)) = toml_value(&s.value) else { continue };
            for (name, server) in &servers {
                named.insert(name.clone());
                if toml_has_transport(server) {
                    own.insert(name.clone());
                }
            }
        } else if let Some((name, field)) = server_key(&s.key) {
            named.insert(name.to_string());
            if TRANSPORT_KEYS.contains(&field) || (field.is_empty() && toml_value(&s.value).is_some_and(|v| toml_has_transport(&v))) {
                own.insert(name.to_string());
            }
        }
    }
    (named, own)
}

/// Servers a command line has settings for without defining them.
pub fn named_in_args(args: &[OsString]) -> BTreeSet<String> {
    let (named, own) = servers_in(&settings(args));
    named.difference(&own).cloned().collect()
}

/// The same as `strip_config` for a command line: a `-c`/`--config` that sets something of a
/// `missing` server is left out, and `-c mcp_servers={...}` loses its entries for them. Returns the
/// new command line and the servers whose settings were dropped.
pub fn strip_args(args: &[OsString], missing: &BTreeSet<String>) -> (Vec<OsString>, Vec<String>) {
    let settings = settings(args);
    let (named, own) = servers_in(&settings);
    let gone = |name: &str| missing.contains(name) && !own.contains(name);
    if !named.iter().any(|name| gone(name)) {
        return (args.to_vec(), Vec::new());
    }
    let mut dropped: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(args.len());
    let mut next = 0;
    for s in &settings {
        out.extend_from_slice(&args[next..s.at]);
        next = s.at + s.words;
        let original = &args[s.at..next];
        if s.key == ROOT {
            let Some(toml::Value::Table(mut servers)) = toml_value(&s.value) else {
                out.extend_from_slice(original);
                continue;
            };
            let before = servers.len();
            servers.retain(|name, _| {
                if gone(name) {
                    dropped.insert(name.to_string());
                }
                !gone(name)
            });
            if servers.len() == before {
                out.extend_from_slice(original);
                continue;
            }
            // Written even when nothing is left in it: codex takes a whole table as a replacement of
            // what was set for `mcp_servers` before it, and `{}` still is one.
            let setting = format!("{ROOT}={}", toml::Value::Table(servers));
            if s.words == 2 {
                out.push(args[s.at].clone());
                out.push(setting.into());
            } else {
                out.push(format!("--config={setting}").into());
            }
        } else {
            match server_key(&s.key) {
                Some((name, _)) if gone(name) => {
                    dropped.insert(name.to_string());
                }
                _ => out.extend_from_slice(original),
            }
        }
    }
    out.extend_from_slice(&args[next..]);
    (out, dropped.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn words(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    const FACE: &str = r#"
model = "gpt-6"

[mcp_servers.node_repl]
args = []
command = 'C:\Users\x\node_repl.exe'

[mcp_servers.node_repl.env]
CODEX_HOME = 'C:\Users\x\.codex'

[mcp_servers.docs]
url = "https://example.com/mcp"

[mcp_servers."chat-history"]
command = "node"

[mcp_servers.half]
enabled = false
"#;

    #[test]
    fn servers_a_config_defines() {
        // `half` has no command and no url: codex would not take it as a server either.
        assert_eq!(defined_in(FACE), Some(names(&["chat-history", "docs", "node_repl"])));
        assert_eq!(defined_in("mcp_servers = { a = { command = \"c\" }, b = { enabled = true } }"), Some(names(&["a"])));
        assert_eq!(defined_in("\u{feff}model = \"x\"\n"), Some(names(&[])));
        assert_eq!(defined_in(""), Some(names(&[])));
        assert_eq!(defined_in("[mcp_servers.a\ncommand ="), None);
    }

    #[test]
    fn missing_is_what_only_the_face_has() {
        let dir = std::env::temp_dir().join(format!("codex-router-mcp-{}", std::process::id()));
        let (face, same, none, broken) = (dir.join("face"), dir.join("same"), dir.join("none"), dir.join("broken"));
        for d in [&face, &same, &none, &broken] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(face.join("config.toml"), FACE).unwrap();
        fs::write(same.join("config.toml"), "[mcp_servers.docs]\nurl = \"u\"\n[mcp_servers.chat-history]\ncommand = \"node\"\n[mcp_servers.own]\ncommand = \"x\"\n").unwrap();
        fs::write(broken.join("config.toml"), "[mcp_servers").unwrap();
        assert_eq!(missing(&face, &same), names(&["node_repl"]));
        // An account without a config.toml has no servers; one codex cannot read is left to codex.
        assert_eq!(missing(&face, &none), names(&["chat-history", "docs", "node_repl"]));
        assert_eq!(missing(&face, &broken), names(&[]));
        assert_eq!(missing(&broken, &same), names(&[]));
        assert_eq!(missing(&face, &face), names(&[]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The `config` T3 sent with the `thread/start` that failed on 2026-12-10.
    fn t3_config() -> Map<String, Value> {
        json!({
            "tools.update_plan.enabled": true,
            "model_reasoning_effort": "xhigh",
            "shell_environment_policy.set.T3CODE_THREAD_ID": "t",
            "mcp_servers.chat-history.env.T3CODE_THREAD_ID": "t",
            "mcp_servers.chatcut_desktop.env.T3CODE_THREAD_ID": "t",
            "mcp_servers.node_repl.env.T3CODE_THREAD_ID": "t",
            "mcp_servers.t3-code": {"url": "http://127.0.0.1:3773/mcp", "tool_timeout_sec": 3900},
            "mcp_servers.t3-code-direct": {"url": "http://127.0.0.1:3773/mcp"},
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn thread_config_loses_only_the_missing_servers() {
        let mut config = t3_config();
        assert_eq!(strip_config(&mut config, &names(&["node_repl"])), ["node_repl"]);
        let mut want = t3_config();
        want.remove("mcp_servers.node_repl.env.T3CODE_THREAD_ID");
        assert_eq!(config, want);

        let mut config = t3_config();
        assert!(strip_config(&mut config, &names(&[])).is_empty());
        assert!(strip_config(&mut config, &names(&["elsewhere"])).is_empty());
        assert_eq!(config, t3_config());
    }

    #[test]
    fn thread_config_as_nested_tables() {
        let mut config = json!({
            "mcp_servers": {"node_repl": {"enabled": false}, "docs": {"enabled": false}},
            "mcp_servers.node_repl": {"startup_timeout_sec": 5},
            "model": "m",
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(strip_config(&mut config, &names(&["node_repl"])), ["node_repl"]);
        assert_eq!(Value::Object(config), json!({"mcp_servers": {"docs": {"enabled": false}}, "model": "m"}));

        // An emptied table stays: for codex a whole table replaces what was set before it.
        let mut config = json!({"mcp_servers": {"node_repl": {"enabled": false}}, " mcp_servers.docs.enabled": false}).as_object().unwrap().clone();
        assert_eq!(strip_config(&mut config, &names(&["docs", "node_repl"])), ["docs", "node_repl"]);
        assert_eq!(Value::Object(config), json!({"mcp_servers": {}}));
    }

    #[test]
    fn reads_the_server_codex_refused() {
        assert_eq!(refused_server("failed to load configuration: invalid transport\nin `mcp_servers.node_repl`\n"), Some("node_repl"));
        assert_eq!(refused_server("Error: failed to load bootstrap configuration\n\nCaused by:\n    invalid transport\n    in `mcp_servers.chat-history`"), Some("chat-history"));
        // A server the account defines another way than the face account does.
        assert_eq!(refused_server("failed to load configuration: env is not supported for streamable_http\nin `mcp_servers.docs`\n"), Some("docs"));
        assert_eq!(refused_server("failed to load configuration: unknown field\nin `mcp_servers.node_repl.env`\n"), Some("node_repl"));
        assert_eq!(refused_server("invalid transport\nin `model_providers.x`"), None);
        assert_eq!(refused_server("invalid transport\nin `mcp_servers.`"), None);
        assert_eq!(refused_server("no rollout found for thread id 1"), None);
    }

    #[test]
    fn settings_that_define_the_server_stay() {
        for own in [
            json!({"mcp_servers.node_repl": {"command": "x"}, "mcp_servers.node_repl.env.A": "1"}),
            json!({"mcp_servers.node_repl.url": "http://x", "mcp_servers.node_repl.enabled": true}),
            json!({"mcp_servers": {"node_repl": {"command": "x"}}, "mcp_servers.node_repl.env.A": "1"}),
        ] {
            let mut config = own.as_object().unwrap().clone();
            assert!(strip_config(&mut config, &names(&["node_repl"])).is_empty(), "{own}");
            assert_eq!(Value::Object(config), own);
        }
        // A null is no transport.
        for not_own in [json!({"mcp_servers.node_repl": {"command": null, "enabled": true}}), json!({"mcp_servers.node_repl.url": null})] {
            let mut config = not_own.as_object().unwrap().clone();
            assert_eq!(strip_config(&mut config, &names(&["node_repl"])), ["node_repl"], "{not_own}");
            assert!(config.is_empty());
        }
    }

    /// The command line T3 runs to name a thread (shortened), which exited with 1 on 2026-12-10.
    const T3_EXEC: [&str; 18] = [
        "exec",
        "--config",
        r#"mcp_servers={"chat-history"={enabled=false},"node_repl"={enabled=false},"sentry"={enabled=false}}"#,
        "--config",
        "features.plugins=false",
        "--config",
        "mcp_servers.chat-history.enabled=false",
        "--config",
        "mcp_servers.node_repl.enabled=false",
        "--config",
        "mcp_servers.sentry.enabled=false",
        "--ephemeral",
        "-s",
        "read-only",
        "--config",
        "model_reasoning_effort=\"low\"",
        "--output-schema",
        "-",
    ];

    #[test]
    fn command_line_loses_only_the_missing_servers() {
        let (out, dropped) = strip_args(&words(&T3_EXEC), &names(&["node_repl"]));
        assert_eq!(dropped, ["node_repl"]);
        let mut want = words(&T3_EXEC);
        want.drain(7..9);
        let table = out[2].to_str().unwrap().strip_prefix("mcp_servers=").unwrap().to_string();
        want[2] = out[2].clone();
        assert_eq!(out, want);
        // The table codex reads from it: the two servers left, as they were.
        assert_eq!(toml_value(&table), toml_value(r#"{"chat-history"={enabled=false},"sentry"={enabled=false}}"#));

        for nothing in [names(&[]), names(&["elsewhere"])] {
            assert_eq!(strip_args(&words(&T3_EXEC), &nothing), (words(&T3_EXEC), vec![]));
        }
    }

    #[test]
    fn command_line_forms() {
        let gone = names(&["node_repl"]);
        let strip = |list: &[&str]| strip_args(&words(list), &gone).0;
        assert_eq!(strip(&["-c", "mcp_servers.node_repl.enabled=false", "exec", "hi"]), words(&["exec", "hi"]));
        assert_eq!(strip(&["--config=mcp_servers.node_repl.enabled=false", "exec"]), words(&["exec"]));
        // The short option with its value in the same word, as clap reads it.
        assert_eq!(strip(&["-c=mcp_servers.node_repl.enabled=false", "exec"]), words(&["exec"]));
        assert_eq!(strip(&["-cmcp_servers.node_repl.enabled=false", "-cmodel=x", "exec"]), words(&["-cmodel=x", "exec"]));
        // An emptied table stays: for codex a whole table replaces what was set before it.
        assert_eq!(strip(&["exec", "-c", "mcp_servers={node_repl={enabled=false}}", "hi"]), words(&["exec", "-c", "mcp_servers={}", "hi"]));
        assert_eq!(strip(&["--config=mcp_servers={node_repl={enabled=false},a={enabled=true}}"]), words(&["--config=mcp_servers={ a = { enabled = true } }"]));
        assert_eq!(strip(&["-cmcp_servers={node_repl={enabled=false},a={enabled=true}}"]), words(&["--config=mcp_servers={ a = { enabled = true } }"]));
        // Settings that define the server keep it, in either form.
        let own = ["-c", "mcp_servers.node_repl.command=\"x\"", "-c", "mcp_servers.node_repl.enabled=true"];
        assert_eq!(strip(&own), words(&own));
        let own = ["-c", "mcp_servers={node_repl={url=\"http://x\"}}", "-c", "mcp_servers.node_repl.enabled=true"];
        assert_eq!(strip(&own), words(&own));
        // A prompt after `--`, another option's value and a value that is not TOML are not touched.
        let prompt = ["exec", "--", "-c", "mcp_servers.node_repl.enabled=false"];
        assert_eq!(strip(&prompt), words(&prompt));
        let value = ["exec", "-m", "--config=mcp_servers.node_repl.enabled=false", "hi"];
        assert_eq!(strip(&value), words(&value));
        let odd = ["exec", "-c", "mcp_servers={node_repl", "-c", "model=x"];
        assert_eq!(strip(&odd), words(&odd));
    }

    #[test]
    fn what_a_command_line_says_about_the_config() {
        let line = words(&[
            "-p",
            "work",
            "exec",
            "-c",
            "mcp_servers={a={enabled=false},own={command=\"x\"}}",
            "--config=mcp_servers.b.enabled=false",
            "-cmcp_servers.own.enabled=true",
            "--enable",
            "goals",
            "-m",
            "gpt-6",
            "--config",
            "model_reasoning_effort=\"low\"",
            "--profile=other",
            "-C",
            "D:\\w",
            "--",
            "-c",
            "mcp_servers.prompt.enabled=false",
        ]);
        // Servers with settings that do not define them: codex has to know them from elsewhere.
        assert_eq!(named_in_args(&line), names(&["a", "b"]));
        // What `mcp list` is asked with: the config options, not the settings of the servers, and the
        // profile codex would take (the last).
        assert_eq!(config_args(&line), words(&["--enable", "goals", "--config", "model_reasoning_effort=\"low\"", "--profile=other"]));
        assert!(has_profile(&line));
        assert_eq!(cwd_arg(&line), Some("D:\\w"));
        let plain = words(&["exec", "-c", "model=x", "hi", "--", "--cd=Z:\\prompt", "-p", "x"]);
        assert!(named_in_args(&plain).is_empty());
        assert!(!has_profile(&plain));
        assert_eq!(cwd_arg(&plain), None);
        // The folder as clap reads it: joined to the option too, the last one counts.
        assert_eq!(cwd_arg(&words(&["-C", "d1", "exec", "-Cd2", "hi"])), Some("d2"));
        assert_eq!(cwd_arg(&words(&["exec", "--cd=d3", "-c", "-C=no", "hi"])), Some("d3"));
    }

    #[test]
    fn servers_codex_lists() {
        let list = r#"[{"name": "projsrv", "enabled": false, "transport": {"type": "stdio", "command": "cmd"}}, {"name": "shared", "enabled": true}]"#;
        assert_eq!(listed(list), Some(names(&["projsrv", "shared"])));
        assert_eq!(listed("[]"), Some(BTreeSet::new()));
        assert_eq!(listed("Error: failed to load bootstrap configuration"), None);
        assert_eq!(listed(r#"{"error": "x"}"#), None);
    }
}
