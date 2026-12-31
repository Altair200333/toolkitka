//! What the router knows about each account's quota, and the choice of an account.
//!
//! Three sources, newest wins:
//! - Uzalka's snapshot (`usage.json`), refreshed on demand through Uzalka's local hub;
//! - a full reading from Codex itself (`account/rateLimits/read`, asked by the router or answered to
//!   T3 through the proxy), kept in `state/usage/<account>.json`;
//! - live updates codex sends after requests (`account/rateLimits/updated`, sparse), merged into
//!   `state/live/<account>.json`, together with refusals and login errors seen in turns.

use crate::{now_ms, read_json, update_json, write_json, Account, Config, Router};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A login error seen in a turn keeps the account out of new choices this long: such errors often
/// pass. A login that died for good shows in `auth.json` instead (see `login_dead`).
pub const AUTH_BLOCK_MS: u64 = 10 * 60_000;
/// A refusal stands until a reading taken at least this long after it shows room: a reading right
/// after the refusal may still round 99.6% down.
pub const LIFT_AFTER_MS: u64 = 5 * 60_000;
const HOUR_MS: u64 = 3_600_000;
const MOVE_MARGIN_PERCENT: f64 = 5.0;
/// Below this the margin rule no longer keeps a thread where it is: the next request would fail.
pub const MARGIN_FLOOR_PERCENT: f64 = 2.0;
/// Resets this close count as the same time: then the account with fewer threads takes a new one.
const SAME_RESET_MS: u64 = HOUR_MS;
/// How long a usage request to codex.exe may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Uzalka refreshes all its accounts in about 4 s; a hung one must not hold a decision long.
const UZALKA_TIMEOUT: Duration = Duration::from_secs(15);
/// Words of Uzalka's error for a dead Codex login.
const SIGNED_OUT: [&str; 2] = ["sign in to codex", "auth.json:"];

/// One quota window with the share already used, in percent.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// `session` (5 h), `weekly_all`, `monthly` (Free plans) or `other`.
    pub kind: String,
    pub used: f64,
    pub resets_ms: Option<u64>,
}

/// What the router knows about one account's quota.
#[derive(Debug, Clone)]
pub struct Quota {
    pub left: f64,
    /// When the long (weekly or monthly) window resets next.
    pub weekly_reset_ms: Option<u64>,
    pub detail: String,
}

pub type Score = Result<Quota, String>;

/// How fresh the usage data must be for a decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Data {
    /// Whatever is on disk.
    AsIs,
    /// Refresh what is older than `fresh_minutes`.
    Fresh,
    /// Refresh what is older than half a minute: codex just reported a limit.
    Newest,
}

/// One full reading of an account's quota from Uzalka or from codex.exe.
pub enum Reading {
    Windows(Vec<Window>),
    SignedOut(String),
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-10-04T07:40:00.300952+00:00` -> unix ms.
fn parse_rfc3339(s: &str) -> Option<u64> {
    let num = |a: usize, l: usize| s.get(a..a + l)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let b = s.as_bytes();
    let mut i = 19;
    let mut frac_ms = 0;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &s[start..i];
        frac_ms = format!("{:0<3}", &digits[..digits.len().min(3)]).parse::<i64>().ok()?;
    }
    let offset_min = match b.get(i) {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(&c) if c == b'+' || c == b'-' => {
            let o = num(i + 1, 2)? * 60 + num(i + 4, 2)?;
            if c == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset_min * 60;
    u64::try_from(secs * 1000 + frac_ms).ok()
}

/// RFC 3339 strings, unix seconds (Codex) or unix ms.
pub fn parse_time_ms(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|t| *t > 0.0).map(|t| if t > 1e12 { t as u64 } else { (t * 1000.0) as u64 }),
        Value::String(s) => parse_rfc3339(s).or_else(|| s.parse::<f64>().ok().and_then(|t| parse_time_ms(&json!(t)))),
        _ => None,
    }
}

/// The kind of a window by its length in minutes.
fn kind_by_minutes(mins: u64) -> &'static str {
    match mins {
        0 => "other",
        m if m <= 6 * 60 => "session",
        m if m >= 25 * 1440 => "monthly",
        m if m >= 6 * 1440 => "weekly_all",
        _ => "other",
    }
}

/// The kind of an Uzalka window: its own `kind`, or (older snapshots) read from its label.
fn uzalka_kind(w: &Value) -> String {
    if let Some(k) = w["kind"].as_str() {
        return k.to_string();
    }
    let label = w["label"].as_str().unwrap_or("");
    if label.starts_with("Session") {
        "session"
    } else if label.starts_with("Weekly") {
        "weekly_all"
    } else if label.starts_with("Monthly") {
        "monthly"
    } else {
        "other"
    }
    .to_string()
}

/// `primary` and `secondary` of a Codex rate-limit snapshot (`usedPercent`, `windowDurationMins`,
/// `resetsAt` in unix seconds).
pub fn snapshot_windows(rl: &Value) -> Vec<Window> {
    ["primary", "secondary"]
        .iter()
        .filter_map(|k| {
            let w = &rl[*k];
            Some(Window {
                kind: kind_by_minutes(w["windowDurationMins"].as_u64().unwrap_or(0)).to_string(),
                used: w["usedPercent"].as_f64()?,
                resets_ms: parse_time_ms(&w["resetsAt"]),
            })
        })
        .collect()
}

/// The length of a window kind, to roll a past reset forward.
fn span_ms(kind: &str) -> Option<u64> {
    match kind {
        "session" => Some(5 * HOUR_MS),
        "weekly_all" => Some(7 * 24 * HOUR_MS),
        "monthly" => Some(30 * 24 * HOUR_MS),
        _ => None,
    }
}

/// Smallest share left among the windows, plus a short description. A window that has already reset
/// since the data was taken is full again.
pub fn remaining(windows: &[Window], now: u64) -> Option<(f64, String)> {
    let mut least: Option<f64> = None;
    let mut parts = Vec::new();
    for w in windows {
        let used = if w.resets_ms.is_some_and(|r| r <= now) { 0.0 } else { w.used };
        let left = (100.0 - used).clamp(0.0, 100.0);
        parts.push(format!("{} {left:.0}%", w.kind));
        least = Some(least.map_or(left, |l| l.min(left)));
    }
    least.map(|l| (l, parts.join(", ")))
}

/// When the long window (weekly, or monthly on Free plans) resets next (a reset already past means one
/// period later).
pub fn next_long_reset(windows: &[Window], now: u64) -> Option<u64> {
    let w = windows.iter().filter(|w| w.kind == "weekly_all" || w.kind == "monthly").max_by_key(|w| span_ms(&w.kind))?;
    let mut r = w.resets_ms?;
    let span = span_ms(&w.kind)?;
    while r <= now {
        r += span;
    }
    Some(r)
}

/// When this account can serve again if its full windows are what stops it (the latest of their resets).
pub fn usable_again_ms(windows: &[Window], now: u64) -> Option<u64> {
    let full: Vec<&Window> = windows.iter().filter(|w| w.used >= 99.5 && !w.resets_ms.is_some_and(|r| r <= now)).collect();
    if full.is_empty() {
        return None;
    }
    full.iter().map(|w| w.resets_ms).collect::<Option<Vec<u64>>>()?.into_iter().max()
}

pub fn read_snapshot(cfg: &Config) -> Result<Value, String> {
    fs::read_to_string(&cfg.usage_json)
        .map_err(|e| format!("cannot read uzalka snapshot: {e}"))
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).map_err(|e| format!("bad uzalka snapshot: {e}")))
}

/// This account in Uzalka's usage.json (twins share an account_key): when, and what it saw.
pub fn uzalka_reading(snapshot: &Value, account: &Account) -> Result<(u64, Reading), String> {
    if let Some(p) = snapshot["paused"].as_str() {
        return Err(format!("uzalka paused: {p}"));
    }
    let entries = snapshot["accounts"].as_array().ok_or("uzalka snapshot has no accounts")?;
    let me = crate::norm_path(&account.config_dir.to_string_lossy());
    let mine = entries
        .iter()
        .find(|a| a["kind"] == "codex" && a["path"].as_str().map(crate::norm_path).as_deref() == Some(me.as_str()))
        .ok_or("not in uzalka")?;
    let key = mine["account_key"].as_str();
    let source = entries
        .iter()
        .filter(|a| a["kind"] == "codex" && (a["account_key"].as_str() == key && key.is_some() || std::ptr::eq(*a, mine)))
        .filter(|a| a["windows"].as_array().is_some_and(|w| !w.is_empty()) && a["updated_ms"].as_u64().is_some())
        .max_by_key(|a| a["updated_ms"].as_u64());
    let error = mine["error"].as_str().unwrap_or("").to_lowercase();
    let Some(source) = source else {
        if SIGNED_OUT.iter().any(|m| error.contains(m)) {
            return Ok((mine["updated_ms"].as_u64().unwrap_or(now_ms()), Reading::SignedOut(format!("uzalka: {error}"))));
        }
        return Err(if error.is_empty() { "no quota snapshot in uzalka".into() } else { format!("uzalka: {error}") });
    };
    let updated = source["updated_ms"].as_u64().unwrap_or(0);
    let source_error = source["error"].as_str().unwrap_or("").to_lowercase();
    if SIGNED_OUT.iter().any(|m| source_error.contains(m)) {
        return Ok((updated, Reading::SignedOut(format!("uzalka: {source_error}"))));
    }
    let windows = source["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| Some(Window { kind: uzalka_kind(w), used: w["percent"].as_f64()?, resets_ms: parse_time_ms(&w["resets_at"]) }))
        .collect();
    Ok((updated, Reading::Windows(windows)))
}

pub fn live_path(state: &Path, account: &Account) -> PathBuf {
    state.join("live").join(format!("{}.json", account.name))
}

pub fn usage_path(state: &Path, account: &Account) -> PathBuf {
    state.join("usage").join(format!("{}.json", account.name))
}

/// The last full reading codex.exe gave for this account (asked by the router, or answered to T3).
fn probe_reading(state: &Path, account: &Account) -> Result<(u64, Reading), String> {
    let v = read_json(&usage_path(state, account)).ok_or("no reading from codex yet")?;
    let updated = v["updated_ms"].as_u64().ok_or("reading without time")?;
    if v["signed_in"] == false {
        return Ok((updated, Reading::SignedOut(format!("codex: {}", v["error"].as_str().unwrap_or("not signed in")))));
    }
    let windows = snapshot_windows(&v["rate_limits"]);
    if windows.is_empty() {
        return Err("codex gave no quota windows".into());
    }
    Ok((updated, Reading::Windows(windows)))
}

/// Newest full reading (Uzalka or codex), whatever it says, and its time.
fn newest_reading(state: &Path, snapshot: &Result<Value, String>, account: &Account) -> Result<(u64, Reading), String> {
    let uz = snapshot.as_ref().map_err(Clone::clone).and_then(|s| uzalka_reading(s, account));
    match (uz, probe_reading(state, account)) {
        (Ok(u), Ok(p)) => Ok(if p.0 >= u.0 { p } else { u }),
        (Ok(r), Err(_)) | (Err(_), Ok(r)) => Ok(r),
        (Err(e), Err(_)) => Err(e),
    }
}

/// Codex keeps the login in `auth.json`; without it, or without an API key and both tokens, only
/// `codex login` with that folder brings it back.
pub fn login_dead(account: &Account) -> bool {
    let Some(v) = read_json(&account.config_dir.join("auth.json")) else { return true };
    let has = |p: &str| v.pointer(p).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    !has("/OPENAI_API_KEY") && !has("/tokens/refresh_token") && !has("/tokens/access_token")
}

/// The windows of the newest data: the full reading with later live updates laid over it, or the live
/// updates alone while they are recent enough. Also returns when the full reading was taken.
fn current_windows(r: &Router, snapshot: &Result<Value, String>, account: &Account, now: u64) -> (Result<Vec<Window>, String>, u64, Option<Value>) {
    let live = read_json(&live_path(&r.state, account));
    let max_age_ms = (r.cfg.max_snapshot_age_minutes * 60_000.0) as u64;
    let live_updated = live.as_ref().and_then(|l| l["updated_ms"].as_u64()).unwrap_or(0);
    let live_fresh = now.saturating_sub(live_updated) <= max_age_ms;
    let reading = newest_reading(&r.state, snapshot, account).and_then(|(updated, rd)| {
        if now.saturating_sub(updated) > max_age_ms {
            return Err(format!("quota data is {} min old", now.saturating_sub(updated) / 60_000));
        }
        Ok((updated, rd))
    });
    let live_windows = live.as_ref().map(|l| snapshot_windows(&l["rate_limits"])).unwrap_or_default();
    let read_at = reading.as_ref().map_or(0, |x| x.0);
    let windows = match reading {
        Ok((_, Reading::SignedOut(e))) => Err(format!("auth failure: {e}")),
        Ok((updated, Reading::Windows(mut windows))) => {
            if live_updated > updated {
                for lw in live_windows {
                    windows.retain(|w| w.kind != lw.kind);
                    windows.push(lw);
                }
            }
            Ok(windows)
        }
        Err(_) if live_fresh && !live_windows.is_empty() => Ok(live_windows),
        Err(e) => Err(e),
    };
    (windows, read_at, live)
}

/// Share of quota left on this account, newest data wins; an error says why it cannot be judged or
/// cannot serve ("auth failure", "rejected").
pub fn score(r: &Router, snapshot: &Result<Value, String>, account: &Account, now: u64) -> Score {
    if login_dead(account) {
        return Err(format!("auth failure: signed out, run `codex login` with CODEX_HOME={}", account.config_dir.display()));
    }
    let (windows, read_at, live) = current_windows(r, snapshot, account, now);
    if let Some(l) = &live {
        if let Some(until) = l["rejected_until_ms"].as_u64().filter(|&u| u > now) {
            // A reading well after the refusal that shows room lifts it (resets can come early).
            let lifted = read_at > l["rejected_ms"].as_u64().unwrap_or(0) + LIFT_AFTER_MS
                && windows.as_ref().is_ok_and(|ws| !ws.is_empty() && ws.iter().all(|w| w.used < 99.5 || w.resets_ms.is_some_and(|t| t <= now)));
            if !lifted {
                return Err(format!("rejected by the API, usable again in {} min", (until - now) / 60_000));
            }
        }
        let failed = l["auth_failed_ms"].as_u64().unwrap_or(0);
        if now.saturating_sub(failed) < AUTH_BLOCK_MS && failed > l["allowed_ms"].as_u64().unwrap_or(0) {
            return Err(format!("auth failure in a turn {} min ago ({})", (now - failed) / 60_000, l["auth_error"].as_str().unwrap_or("?")));
        }
    }
    let windows = windows?;
    let (left, detail) = remaining(&windows, now).ok_or("no quota windows")?;
    Ok(Quota { left, weekly_reset_ms: next_long_reset(&windows, now), detail })
}

/// When the account can serve again (refusal or full windows), as far as the data says.
pub fn usable_at(r: &Router, snapshot: &Result<Value, String>, account: &Account, now: u64) -> Option<u64> {
    let (windows, _, live) = current_windows(r, snapshot, account, now);
    let full = windows.ok().and_then(|w| usable_again_ms(&w, now));
    let refused = live.and_then(|l| l["rejected_until_ms"].as_u64()).filter(|&u| u > now);
    match (full, refused) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// An account that will certainly fail: the API refused it, or it is signed out.
pub fn blocked(score: &Score) -> bool {
    matches!(score, Err(e) if e.starts_with("rejected") || e.contains("auth failure"))
}

fn hours_until(ms: Option<u64>, now: u64) -> String {
    ms.map(|r| format!("{:.1} h", r.saturating_sub(now) as f64 / 3_600_000.0)).unwrap_or_else(|| "unknown time".into())
}

/// Picks the account. `holder` is the account the thread lives on (None: a new thread); `active[i]` is
/// how many threads account i runs now. New threads go where the weekly quota resets soonest (it would
/// be lost otherwise), among accounts with room; resets within an hour of each other count as one time,
/// and then the account with fewer threads, then more quota, wins. A thread stays where it is while
/// there is quota, because a move costs a cache miss, unless another account's weekly quota is about to
/// reset unused.
pub fn choose(cfg: &Config, scores: &[Score], allowed: &[usize], holder: Option<usize>, forced: Option<&str>, active: &[usize], now: u64) -> (usize, String) {
    if let Some(name) = forced {
        if let Some(&i) = allowed.iter().find(|&&i| cfg.accounts[i].name == name) {
            return (i, format!("forced by force-account.txt ({name})"));
        }
    }
    let quota = |i: usize| scores[i].as_ref().ok();
    let roomy = |i: usize| quota(i).is_some_and(|q| q.left >= cfg.new_chat_min_percent && q.left >= cfg.switch_below_percent);
    let threads = |i: usize| active.get(i).copied().unwrap_or(0);
    let reset = |i: usize| quota(i).and_then(|q| q.weekly_reset_ms).unwrap_or(u64::MAX);
    let first_reset = allowed.iter().copied().filter(|&i| roomy(i)).map(reset).min();
    let soonest = first_reset.and_then(|first| {
        allowed
            .iter()
            .copied()
            .filter(|&i| roomy(i) && reset(i).saturating_sub(first) <= SAME_RESET_MS)
            .min_by(|&a, &b| threads(a).cmp(&threads(b)).then(quota(b).unwrap().left.total_cmp(&quota(a).unwrap().left)))
    });
    let holder = holder.filter(|h| allowed.contains(h));
    if let Some(h) = holder {
        match &scores[h] {
            Ok(q) if q.left >= cfg.switch_below_percent => {
                // The cache miss of a move is paid from quota that would reset unused anyway.
                if let Some(s) = soonest.filter(|&s| s != h) {
                    let qs = quota(s).unwrap();
                    let burns = qs
                        .weekly_reset_ms
                        .is_some_and(|r| r.saturating_sub(now) as f64 <= cfg.burn_soon_hours * 3_600_000.0 && q.weekly_reset_ms.is_none_or(|hr| r < hr));
                    if burns {
                        return (s, format!(
                            "moves from {}: weekly quota of {} resets in {} with {:.0}% left",
                            cfg.accounts[h].name, cfg.accounts[s].name, hours_until(qs.weekly_reset_ms, now), qs.left
                        ));
                    }
                }
                return (h, format!("stays on the thread's account, {:.0}% left", q.left));
            }
            Err(e) if !blocked(&scores[h]) => return (h, format!("stays on the thread's account, no quota data ({e})")),
            _ => {}
        }
    }
    let best = allowed.iter().filter_map(|&i| quota(i).map(|q| (i, q.left))).fold(None, |best: Option<(usize, f64)>, (i, left)| match best {
        Some((_, b)) if b >= left => best,
        _ => Some((i, left)),
    });
    // When every account is low, a move costs a cache miss for a few percent: not worth it.
    if let (Some((_, best_left)), Some(h)) = (best, holder) {
        if let Ok(q) = &scores[h] {
            if q.left >= MARGIN_FLOOR_PERCENT && best_left < q.left + MOVE_MARGIN_PERCENT {
                return (h, format!("stays on the thread's account, {:.0}% left and no account has {MOVE_MARGIN_PERCENT:.0}% more", q.left));
            }
        }
    }
    let moves = |i: usize| holder.filter(|&h| h != i).map(|h| format!("moves from {}: ", cfg.accounts[h].name)).unwrap_or_default();
    if let Some(s) = soonest {
        let q = quota(s).unwrap();
        return (s, format!("{}weekly quota resets soonest here (in {}), {:.0}% left", moves(s), hours_until(q.weekly_reset_ms, now), q.left));
    }
    match (best, holder) {
        (Some((i, left)), _) if left > 0.0 => (i, format!("{}most quota left ({left:.0}%)", moves(i))),
        (_, Some(h)) if !blocked(&scores[h]) => (h, "no account has quota left or data, stays on the thread's account".into()),
        (Some((i, _)), _) => (i, format!("{}no account has quota left", moves(i))),
        (None, _) => {
            // Everyone looks blocked: an auth error may have been passing, a refusal is not.
            let first = allowed.iter().copied().find(|&i| !blocked(&scores[i])).or(allowed.first().copied()).unwrap_or(cfg.face_account);
            (first, if allowed.is_empty() { "no account is allowed for this folder, using the face account".into() } else { "no usable quota data, first allowed account".into() })
        }
    }
}

/// Saves what codex reported about this account's limits. `full`: an `account/rateLimits/read`
/// answer (a whole reading); otherwise an `account/rateLimits/updated` notification (only the
/// fields that changed). Readings of other limits (`limitId` other than `codex`) are not the account's.
pub fn on_rate_limits(state: &Path, account: &Account, rl: &Value, full: bool) {
    if rl["limitId"].as_str().is_some_and(|id| id != "codex") {
        return;
    }
    let now = now_ms();
    if full {
        write_json(&usage_path(state, account), &json!({"updated_ms": now, "signed_in": true, "rate_limits": rl}));
        return;
    }
    let windows = snapshot_windows(rl);
    if windows.is_empty() {
        return;
    }
    update_json(&live_path(state, account), |live| {
        if !live["rate_limits"].is_object() {
            live["rate_limits"] = json!({});
        }
        for key in ["primary", "secondary", "planType", "rateLimitReachedType", "limitId"] {
            if let Some(v) = rl.get(key) {
                live["rate_limits"][key] = v.clone();
            }
        }
        live["updated_ms"] = json!(now);
        if windows.iter().all(|w| w.used < 99.5) {
            live["allowed_ms"] = json!(now);
            if now > live["rejected_ms"].as_u64().unwrap_or(0) + LIFT_AFTER_MS {
                if let Some(o) = live.as_object_mut() {
                    o.remove("rejected_until_ms");
                }
            }
        }
    });
}

/// The API refused this account (usage limit): it is out of new choices until `until`.
pub fn mark_rejected(state: &Path, account: &Account, until: u64, kind: &str) {
    update_json(&live_path(state, account), |live| {
        live["rejected_ms"] = json!(now_ms());
        live["rejected_until_ms"] = json!(until);
        live["rejected_type"] = json!(kind);
    });
}

/// A turn failed on this account's login.
pub fn mark_auth_failed(state: &Path, account: &Account, error: &str) {
    update_json(&live_path(state, account), |live| {
        live["auth_failed_ms"] = json!(now_ms());
        live["auth_error"] = json!(error.chars().take(200).collect::<String>());
    });
}

/// Asks Uzalka's local hub (port and key from its config.json next to usage.json) for a snapshot no
/// older than `max_age_ms`. Uzalka refreshes first when its data is older and writes usage.json,
/// which is what the router reads.
pub fn ask_uzalka(cfg: &Config, max_age_ms: u64) -> Result<Value, String> {
    let conf = read_json(&cfg.usage_json.with_file_name("config.json")).ok_or("cannot read uzalka config.json")?;
    let hub = &conf["hub"];
    if hub["enabled"] == false {
        return Err("uzalka hub is off".into());
    }
    let port = hub["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(8318);
    let key = hub["key"].as_str().unwrap_or("");
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| format!("uzalka is not answering on port {port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(UZALKA_TIMEOUT));
    let request = format!("GET /v0/router/usage?max_age_ms={max_age_ms} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(|e| format!("uzalka request: {e}"))?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).map_err(|e| format!("uzalka reply: {e}"))?;
    let reply = String::from_utf8_lossy(&reply);
    let (head, body) = reply.split_once("\r\n\r\n").ok_or("uzalka reply has no body")?;
    let status = head.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!("uzalka answered {status}: {}", body.chars().take(200).collect::<String>()));
    }
    serde_json::from_str(body).map_err(|e| format!("bad uzalka reply: {e}"))
}

/// Asks codex.exe for this account's limits the way T3 does: `codex app-server`, `initialize`,
/// `account/rateLimits/read`. Codex refreshes its own login token if it needs to.
pub fn probe(r: &Router, account: &Account) -> Result<(), String> {
    let mut cmd = r.command(account, &["app-server".into()]);
    cmd.env_remove("OPENAI_API_KEY").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    crate::hide_console(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start codex: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if v.get("id").is_some() && v.get("method").is_none() && tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let client = json!({"clientInfo": {"name": "codex-router", "title": null, "version": env!("CARGO_PKG_VERSION")}});
    let result = rpc(&mut stdin, &rx, deadline, 1, "initialize", client).and_then(|_| {
        let _ = writeln!(stdin, "{}", json!({"method": "initialized"}));
        rpc(&mut stdin, &rx, deadline, 2, "account/rateLimits/read", Value::Null)
    });
    let _ = child.kill();
    let _ = child.wait();
    match result {
        Ok(v) => {
            let rl = if v["rateLimitsByLimitId"]["codex"].is_object() { &v["rateLimitsByLimitId"]["codex"] } else { &v["rateLimits"] };
            on_rate_limits(&r.state, account, rl, true);
            Ok(())
        }
        Err(e) => {
            let low = e.to_lowercase();
            if ["auth", "login", "logged in", "sign in", "401", "403", "token"].iter().any(|w| low.contains(w)) {
                write_json(&usage_path(&r.state, account), &json!({"updated_ms": now_ms(), "signed_in": false, "error": e}));
            }
            Err(e)
        }
    }
}

/// One JSON-RPC request to a codex.exe and its answer (`result`, or the error's message).
fn rpc(stdin: &mut impl Write, rx: &mpsc::Receiver<Value>, deadline: Instant, id: u64, method: &str, params: Value) -> Result<Value, String> {
    writeln!(stdin, "{}", json!({"id": id, "method": method, "params": params})).map_err(|e| format!("codex input: {e}"))?;
    loop {
        let wait = deadline.checked_duration_since(Instant::now()).ok_or("codex gave no answer in time")?;
        let v = rx.recv_timeout(wait).map_err(|_| "codex gave no answer in time".to_string())?;
        if v["id"] == id {
            return match v.get("error") {
                Some(e) => Err(e["message"].as_str().unwrap_or("error").to_string()),
                None => Ok(v["result"].clone()),
            };
        }
    }
}

/// Makes the usage data of these accounts no older than `max_age_ms`: Uzalka first (one request
/// refreshes every account), then codex.exe itself for the accounts Uzalka could not help with. A dead
/// login is not asked about. If another router is already asking codex, waits for it instead.
pub fn refresh_stale(r: &Router, which: &[usize], max_age_ms: u64) -> bool {
    let stale = |snapshot: &Result<Value, String>| -> Vec<usize> {
        let now = now_ms();
        which
            .iter()
            .copied()
            .filter(|&i| {
                let a = &r.cfg.accounts[i];
                if login_dead(a) {
                    return false;
                }
                let read = newest_reading(&r.state, snapshot, a).map(|x| x.0).unwrap_or(0);
                let live = read_json(&live_path(&r.state, a)).and_then(|l| l["updated_ms"].as_u64()).unwrap_or(0);
                now.saturating_sub(read.max(live)) > max_age_ms
            })
            .collect()
    };
    if stale(&read_snapshot(&r.cfg)).is_empty() {
        return false;
    }
    let started = Instant::now();
    match ask_uzalka(&r.cfg, max_age_ms) {
        Ok(v) => r.log.write(json!({"event": "uzalka_refreshed", "ms": started.elapsed().as_millis() as u64, "refreshed": v["refreshed"], "paused": v["paused"]})),
        Err(e) => r.log.write(json!({"event": "uzalka_refresh_failed", "ms": started.elapsed().as_millis() as u64, "error": e})),
    }
    let left = stale(&read_snapshot(&r.cfg));
    if left.is_empty() {
        return true;
    }
    let lock = r.state.join("usage").join("refresh.lock");
    let take = || fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_ok();
    let mut taken = take();
    if !taken && fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(60)) {
        let _ = fs::remove_file(&lock);
        taken = take();
    }
    if !taken {
        let until = Instant::now() + PROBE_TIMEOUT + Duration::from_secs(5);
        while lock.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(250));
        }
        return true;
    }
    std::thread::scope(|s| {
        for &i in &left {
            s.spawn(move || {
                let a = &r.cfg.accounts[i];
                let started = Instant::now();
                match probe(r, a) {
                    Ok(()) => r.log.write(json!({"event": "usage_probed", "account": a.name, "ms": started.elapsed().as_millis() as u64})),
                    Err(e) => r.log.write(json!({"event": "usage_probe_failed", "account": a.name, "error": e})),
                }
            });
        }
    });
    let _ = fs::remove_file(&lock);
    true
}

/// Where the account's data came from and how old it is, for `--router-explain`.
pub fn sources(r: &Router, snapshot: &Result<Value, String>, account: &Account, now: u64) -> Value {
    let age = |t: u64| (now.saturating_sub(t) as f64 / 6_000.0).round() / 10.0;
    let reading = |x: Result<(u64, Reading), String>| match x {
        Ok((t, Reading::Windows(w))) => json!({"age_min": age(t), "windows": w.iter().map(|w| format!("{} {:.0}% used", w.kind, w.used)).collect::<Vec<_>>()}),
        Ok((t, Reading::SignedOut(e))) => json!({"age_min": age(t), "signed_out": e}),
        Err(e) => json!({"error": e}),
    };
    let live = read_json(&live_path(&r.state, account)).unwrap_or(Value::Null);
    json!({
        "uzalka": reading(snapshot.as_ref().map_err(Clone::clone).and_then(|s| uzalka_reading(s, account))),
        "codex": reading(probe_reading(&r.state, account)),
        "live": if live.is_null() { Value::Null } else { json!({
            "age_min": live["updated_ms"].as_u64().map(age),
            "windows": snapshot_windows(&live["rate_limits"]).iter().map(|w| format!("{} {:.0}% used", w.kind, w.used)).collect::<Vec<_>>(),
            "rejected_until_in_min": live["rejected_until_ms"].as_u64().filter(|&u| u > now).map(|u| (u - now) / 60_000),
            "auth_failed_min_ago": live["auth_failed_ms"].as_u64().map(|t| now.saturating_sub(t) / 60_000),
        })},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{account, config};

    const H: u64 = 3_600_000;

    fn q(left: f64, reset_h: u64) -> Score {
        Ok(Quota { left, weekly_reset_ms: Some(reset_h * H), detail: String::new() })
    }

    #[test]
    fn parses_time_in_every_form() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-10-04T09:40:00+02:00"), Some(1_791_099_600_000));
        assert_eq!(parse_time_ms(&json!(1796887730)), Some(1_796_887_730_000));
        assert_eq!(parse_time_ms(&json!(1796887730123u64)), Some(1_796_887_730_123));
        assert_eq!(parse_time_ms(&json!("1796887730")), Some(1_796_887_730_000));
        assert_eq!(parse_time_ms(&Value::Null), None);
    }

    #[test]
    fn window_kinds_from_codex_and_uzalka() {
        let rl = json!({"primary": {"usedPercent": 57, "windowDurationMins": 10080, "resetsAt": 1796887730}, "secondary": null});
        assert_eq!(snapshot_windows(&rl), vec![Window { kind: "weekly_all".into(), used: 57.0, resets_ms: Some(1_796_887_730_000) }]);
        let two = json!({"primary": {"usedPercent": 5, "windowDurationMins": 300}, "secondary": {"usedPercent": 9, "windowDurationMins": 43200}});
        assert_eq!(snapshot_windows(&two).iter().map(|w| w.kind.as_str()).collect::<Vec<_>>(), ["session", "monthly"]);
        assert_eq!(uzalka_kind(&json!({"label": "Weekly", "kind": null})), "weekly_all");
        assert_eq!(uzalka_kind(&json!({"label": "Session (5h)"})), "session");
        assert_eq!(uzalka_kind(&json!({"label": "Monthly"})), "monthly");
        assert_eq!(uzalka_kind(&json!({"label": "Weekly", "kind": "monthly"})), "monthly");
    }

    #[test]
    fn uzalka_codex_entry_and_twins() {
        let mut work = account("work", &[], &[]);
        work.config_dir = PathBuf::from(r"C:\Users\me\.codex-work");
        let snapshot = json!({"accounts": [
            {"kind": "claude", "path": "C:\\Users\\me\\.codex-work", "account_key": "x", "updated_ms": 5, "windows": [{"label": "Weekly", "percent": 99}]},
            {"kind": "codex", "path": "C:\\Users\\me\\.codex-twin", "account_key": "codex:k", "updated_ms": 1000,
             "windows": [{"label": "Weekly", "percent": 4, "kind": null, "resets_at": 1796887730}]},
            {"kind": "codex", "path": "c:/users/me/.codex-work/", "account_key": "codex:k", "updated_ms": null, "windows": []}
        ]});
        let (updated, reading) = uzalka_reading(&snapshot, &work).unwrap();
        let Reading::Windows(w) = reading else { panic!("expected windows") };
        assert_eq!((updated, w[0].kind.as_str(), w[0].used, w[0].resets_ms), (1000, "weekly_all", 4.0, Some(1_796_887_730_000)));
        let dead = json!({"accounts": [{"kind": "codex", "path": "C:\\Users\\me\\.codex-work", "account_key": "codex:k", "updated_ms": 7,
            "windows": [], "error": "usage: HTTP 401 — sign in to Codex with this account"}]});
        assert!(matches!(uzalka_reading(&dead, &work), Ok((7, Reading::SignedOut(_)))));
    }

    #[test]
    fn long_reset_and_usable_again() {
        let w = |kind: &str, used: f64, r: Option<u64>| Window { kind: kind.into(), used, resets_ms: r };
        let ws = [w("session", 100.0, Some(2 * H)), w("weekly_all", 40.0, Some(50 * H))];
        assert_eq!(next_long_reset(&ws, 0), Some(50 * H));
        assert_eq!(next_long_reset(&ws, 51 * H), Some(50 * H + 7 * 24 * H));
        assert_eq!(usable_again_ms(&ws, 0), Some(2 * H));
        assert_eq!(usable_again_ms(&ws, 3 * H), None);
        assert_eq!(remaining(&ws, 0).map(|x| x.0), Some(0.0));
        assert_eq!(remaining(&ws, 3 * H).map(|x| x.0), Some(60.0));
        assert_eq!(next_long_reset(&[w("monthly", 1.0, Some(H))], 2 * H), Some(H + 30 * 24 * H));
    }

    #[test]
    fn new_thread_burns_the_quota_that_resets_first() {
        let cfg = config(vec![account("a", &[], &[]), account("b", &[], &[]), account("c", &[], &[])]);
        let all = [0, 1, 2];
        assert_eq!(choose(&cfg, &[q(80.0, 100), q(30.0, 20), q(90.0, 50)], &all, None, None, &[], 0).0, 1);
        // Below new_chat_min_percent it does not count, however soon it resets.
        assert_eq!(choose(&cfg, &[q(80.0, 100), q(15.0, 20), q(90.0, 50)], &all, None, None, &[], 0).0, 2);
        // Nobody has 20%: most quota left.
        assert_eq!(choose(&cfg, &[q(5.0, 100), q(15.0, 20), q(9.0, 50)], &all, None, None, &[], 0).0, 1);
        // Resets within an hour of each other: fewer threads first, then more quota.
        assert_eq!(choose(&cfg, &[q(40.0, 20), q(30.0, 20), q(90.0, 50)], &all, None, None, &[3, 1, 0], 0).0, 1);
        assert_eq!(choose(&cfg, &[q(40.0, 20), q(60.0, 20), q(90.0, 50)], &all, None, None, &[1, 1, 0], 0).0, 1);
        // Blocked and unknown accounts are skipped; forced wins.
        let s = [Err("auth failure: x".to_string()), q(30.0, 90), Err("no data".to_string())];
        assert_eq!(choose(&cfg, &s, &all, None, None, &[], 0).0, 1);
        assert_eq!(choose(&cfg, &s, &all, None, Some("c"), &[], 0).0, 2);
    }

    #[test]
    fn thread_stays_unless_quota_burns_or_runs_out() {
        let cfg = config(vec![account("a", &[], &[]), account("b", &[], &[])]);
        let all = [0, 1];
        // Stays with room, even though b resets sooner (not within burn_soon_hours).
        assert_eq!(choose(&cfg, &[q(50.0, 100), q(90.0, 20)], &all, Some(0), None, &[], 0).0, 0);
        // b's weekly quota resets in 3 h with room: move and burn it.
        let (i, why) = choose(&cfg, &[q(50.0, 100), q(90.0, 3)], &all, Some(0), None, &[], 0);
        assert_eq!(i, 1, "{why}");
        // Below switch_below_percent: moves to an account with 5% more.
        assert_eq!(choose(&cfg, &[q(8.0, 100), q(60.0, 90)], &all, Some(0), None, &[], 0).0, 1);
        assert_eq!(choose(&cfg, &[q(8.0, 100), q(12.0, 90)], &all, Some(0), None, &[], 0).0, 0);
        // Under 2% any account with more wins.
        assert_eq!(choose(&cfg, &[q(1.0, 100), q(4.0, 90)], &all, Some(0), None, &[], 0).0, 1);
        // A refused or signed-out account is left.
        assert_eq!(choose(&cfg, &[Err("rejected by the API".into()), q(30.0, 90)], &all, Some(0), None, &[], 0).0, 1);
        // No data but not blocked: stays.
        assert_eq!(choose(&cfg, &[Err("no data".into()), q(30.0, 90)], &all, Some(0), None, &[], 0).0, 0);
        // A folder the account may not serve.
        assert_eq!(choose(&cfg, &[q(50.0, 100), q(30.0, 90)], &[1], Some(0), None, &[], 0).0, 1);
    }

    #[test]
    fn dead_login_from_auth_json() {
        let dir = std::env::temp_dir().join(format!("codex-router-auth-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut a = account("a", &[], &[]);
        a.config_dir = dir.clone();
        let _ = fs::remove_file(dir.join("auth.json"));
        assert!(login_dead(&a), "no auth.json");
        fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY": null, "tokens": {"access_token": "", "refresh_token": ""}}"#).unwrap();
        assert!(login_dead(&a));
        fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY": null, "tokens": {"access_token": "x", "refresh_token": "y"}}"#).unwrap();
        assert!(!login_dead(&a));
        fs::write(dir.join("auth.json"), r#"{"OPENAI_API_KEY": "sk-1"}"#).unwrap();
        assert!(!login_dead(&a));
        let _ = fs::remove_dir_all(&dir);
    }
}
