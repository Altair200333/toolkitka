use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageWindow {
    pub label: String,
    pub percent: f64,
    pub kind: Option<String>,
    pub scope: Option<Value>,
    /// ISO string (Claude) or unix seconds (Codex); frontend normalizes.
    pub resets_at: Value,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ProviderUsage {
    pub email: Option<String>,
    pub plan: Option<String>,
    pub credits: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// The provider's usage response as received (no tokens in it); the T3
    /// hub hands it out verbatim.
    pub raw: Value,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension("json.uzalka-tmp");
    fs::write(&tmp, content).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- Claude ----

pub async fn fetch_claude(client: &reqwest::Client, dir: &Path) -> Result<ProviderUsage, String> {
    let cred_path = dir.join(".credentials.json");
    let raw = fs::read_to_string(&cred_path).map_err(|e| format!("credentials: {e}"))?;
    let mut creds: Value = serde_json::from_str(&raw).map_err(|e| format!("credentials: {e}"))?;

    let oauth = creds
        .get("claudeAiOauth")
        .ok_or("credentials: no claudeAiOauth")?;
    let mut access = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or("credentials: no accessToken")?
        .to_string();
    let expires_at = oauth.get("expiresAt").and_then(Value::as_u64).unwrap_or(0);

    if expires_at < now_ms() + 60_000 {
        // Claude Code blanks both tokens when it signs out or a refresh fails
        let refresh = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if refresh.is_empty() {
            return Err("signed out — run /login in Claude Code with this account".into());
        }
        let resp = client
            .post("https://console.anthropic.com/v1/oauth/token")
            .json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh,
                "client_id": CLAUDE_CLIENT_ID,
            }))
            .send()
            .await
            .map_err(|e| format!("refresh: {e}"))?;
        if !resp.status().is_success() {
            // main.rs keys its 15-minute backoff on "refresh failed"
            return Err(format!(
                "login expired, token refresh failed (HTTP {}) — run /login in Claude Code with this account",
                resp.status().as_u16()
            ));
        }
        let tok: Value = resp.json().await.map_err(|e| format!("refresh: {e}"))?;
        let new_access = tok
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("refresh: no access_token")?
            .to_string();
        let o = creds
            .get_mut("claudeAiOauth")
            .and_then(Value::as_object_mut)
            .unwrap();
        o.insert("accessToken".into(), json!(new_access));
        if let Some(rt) = tok.get("refresh_token").and_then(Value::as_str) {
            o.insert("refreshToken".into(), json!(rt));
        }
        if let Some(exp) = tok.get("expires_in").and_then(Value::as_u64) {
            o.insert("expiresAt".into(), json!(now_ms() + exp * 1000));
        }
        atomic_write(
            &cred_path,
            &serde_json::to_string_pretty(&creds).map_err(|e| e.to_string())?,
        )?;
        access = new_access;
    }

    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth(&access)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .map_err(|e| format!("usage: {e}"))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        return Err(match code {
            401 | 403 => {
                format!("token rejected (HTTP {code}) — run /login in Claude Code with this account")
            }
            429 => "usage API rate limited (HTTP 429)".to_string(),
            _ => format!("usage: HTTP {code}"),
        });
    }
    let data: Value = resp.json().await.map_err(|e| format!("usage: {e}"))?;

    let windows = claude_windows(&data);

    // email from .claude.json (inside the dir, or ~/.claude.json for the
    // default install), plan from credentials tier
    let email = crate::config::claude_config_json(dir)
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v.pointer("/oauthAccount/emailAddress")
                .and_then(Value::as_str)
                .map(String::from)
        });
    let tier = creds
        .pointer("/claudeAiOauth/rateLimitTier")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sub = creds
        .pointer("/claudeAiOauth/subscriptionType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = if tier.contains("max_20x") {
        Some("Max 20x".to_string())
    } else if tier.contains("max_5x") {
        Some("Max 5x".to_string())
    } else if !sub.is_empty() {
        let mut c = sub.chars();
        Some(c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default())
    } else {
        None
    };

    Ok(ProviderUsage { email, plan, credits: None, windows, raw: data })
}

fn valid_percent(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|p| p.is_finite() && *p >= 0.0)
}

fn claude_windows(data: &Value) -> Vec<UsageWindow> {
    let mut windows = Vec::new();
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for limit in limits {
            let Some(percent) = valid_percent(limit.get("percent")) else {
                continue;
            };
            let kind = limit.get("kind").and_then(Value::as_str);
            let label = match kind.unwrap_or("") {
                "session" => "Session (5h)".to_string(),
                "weekly_all" => "Weekly".to_string(),
                "weekly_scoped" => {
                    let model = limit
                        .pointer("/scope/model/display_name")
                        .and_then(Value::as_str)
                        .unwrap_or("model");
                    format!("Weekly · {model}")
                }
                other => other.to_string(),
            };
            windows.push(UsageWindow {
                label,
                percent,
                kind: kind.map(str::to_string),
                scope: limit.get("scope").filter(|v| !v.is_null()).cloned(),
                resets_at: limit.get("resets_at").cloned().unwrap_or(Value::Null),
            });
        }
    } else {
        // fallback for older response shape
        for (key, label, kind) in [
            ("five_hour", "Session (5h)", "session"),
            ("seven_day", "Weekly", "weekly_all"),
        ] {
            if let Some(window) = data.get(key) {
                let Some(percent) = valid_percent(window.get("utilization")) else {
                    continue;
                };
                windows.push(UsageWindow {
                    label: label.to_string(),
                    percent,
                    kind: Some(kind.to_string()),
                    scope: None,
                    resets_at: window.get("resets_at").cloned().unwrap_or(Value::Null),
                });
            }
        }
    }
    windows
}

// ----------------------------------------------------------------- Codex ----

fn jwt_exp_seconds(token: &str) -> Option<u64> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get("exp").and_then(Value::as_u64)
}

fn window_label(seconds: u64, prefix: &str) -> String {
    if seconds <= 6 * 3600 {
        format!("{prefix}Session (5h)")
    } else if seconds >= 25 * 86400 {
        // Free plans get a 30-day window.
        format!("{prefix}Monthly")
    } else if seconds >= 6 * 86400 {
        format!("{prefix}Weekly")
    } else {
        format!("{prefix}{}h", seconds / 3600)
    }
}

/// The window kind routers read (`session`, `weekly_all`, `monthly`), by its length.
fn codex_window_kind(seconds: u64) -> Option<String> {
    if seconds <= 6 * 3600 {
        Some("session".into())
    } else if seconds >= 25 * 86400 {
        Some("monthly".into())
    } else if seconds >= 6 * 86400 {
        Some("weekly_all".into())
    } else {
        None
    }
}

/// `plan_type` of the ChatGPT usage answer as a badge: `self_serve_business_prolite` -> `Business ProLite`.
fn codex_plan_name(plan: &str) -> String {
    match plan {
        "self_serve_business_prolite" => "Business ProLite".into(),
        "business" => "Business".into(),
        "enterprise" => "Enterprise".into(),
        "team" => "Team".into(),
        "pro" => "Pro".into(),
        "plus" => "Plus".into(),
        "free" => "Free".into(),
        other => other
            .split('_')
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// A refused token means this dir's login is dead: said so in the words `login_error` and the routers know.
fn usage_http_error(status: u16) -> String {
    if status == 401 || status == 403 {
        format!("usage: HTTP {status} — sign in to Codex with this account")
    } else {
        format!("usage: HTTP {status}")
    }
}

pub async fn fetch_codex(client: &reqwest::Client, dir: &Path) -> Result<ProviderUsage, String> {
    let auth_path = dir.join("auth.json");
    let raw = fs::read_to_string(&auth_path).map_err(|e| format!("auth.json: {e}"))?;
    let mut auth: Value = serde_json::from_str(&raw).map_err(|e| format!("auth.json: {e}"))?;

    let tokens = auth.get("tokens").ok_or("auth.json: no tokens")?;
    let mut access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("auth.json: no access_token")?
        .to_string();
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let exp = jwt_exp_seconds(&access).unwrap_or(0);
    if exp * 1000 < now_ms() + 60_000 {
        let refresh = tokens
            .get("refresh_token")
            .and_then(Value::as_str)
            .ok_or("token expired, no refresh token — sign in to Codex with this account")?
            .to_string();
        let resp = client
            .post("https://auth.openai.com/oauth/token")
            .json(&json!({
                "client_id": CODEX_CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": refresh,
                "scope": "openid profile email",
            }))
            .send()
            .await
            .map_err(|e| format!("refresh: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "token refresh failed (HTTP {}) — sign in to Codex with this account",
                resp.status().as_u16()
            ));
        }
        let tok: Value = resp.json().await.map_err(|e| format!("refresh: {e}"))?;
        let new_access = tok
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("refresh: no access_token")?
            .to_string();
        let t = auth
            .get_mut("tokens")
            .and_then(Value::as_object_mut)
            .unwrap();
        t.insert("access_token".into(), json!(new_access));
        for key in ["refresh_token", "id_token"] {
            if let Some(v) = tok.get(key).and_then(Value::as_str) {
                t.insert(key.into(), json!(v));
            }
        }
        atomic_write(
            &auth_path,
            &serde_json::to_string_pretty(&auth).map_err(|e| e.to_string())?,
        )?;
        access = new_access;
    }

    let mut req = client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .bearer_auth(&access);
    if !account_id.is_empty() {
        req = req.header("chatgpt-account-id", &account_id);
    }
    let resp = req.send().await.map_err(|e| format!("usage: {e}"))?;
    if !resp.status().is_success() {
        return Err(usage_http_error(resp.status().as_u16()));
    }
    let data: Value = resp.json().await.map_err(|e| format!("usage: {e}"))?;

    let mut windows = Vec::new();
    let mut push_window = |w: &Value, prefix: &str| {
        let Some(w) = w.as_object().filter(|_| !w.is_null()) else { return };
        let Some(percent) = valid_percent(w.get("used_percent")) else {
            return;
        };
        let secs = w
            .get("limit_window_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        windows.push(UsageWindow {
            label: window_label(secs, prefix),
            percent,
            kind: codex_window_kind(secs),
            scope: None,
            resets_at: w.get("reset_at").cloned().unwrap_or(Value::Null),
        });
    };

    // only the global windows; per-model additional_rate_limits are noise
    if let Some(rl) = data.get("rate_limit") {
        if let Some(p) = rl.get("primary_window") {
            push_window(p, "");
        }
        if let Some(s) = rl.get("secondary_window") {
            push_window(s, "");
        }
    }

    let email = data.get("email").and_then(Value::as_str).map(String::from);
    let plan = data.get("plan_type").and_then(Value::as_str).map(codex_plan_name);
    let credits = data
        .pointer("/credits/balance")
        .and_then(Value::as_str)
        .and_then(|b| b.parse::<f64>().ok())
        .filter(|b| *b > 0.0)
        .map(|b| format!("{b:.0}"));

    Ok(ProviderUsage { email, plan, credits, windows, raw: data })
}

// ----------------------------------------------------------- Antigravity ----

const AGY_TIMEOUT: Duration = Duration::from_secs(25);
const LOAD_CODE_ASSIST: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
/// What `agy` reads from the parent env and must not see (same list as T3 Code's usage probe).
const AGY_SCRUBBED_ENV: [&str; 18] = [
    "GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION", "GOOGLE_CLOUD_QUOTA_PROJECT", "GOOGLE_GENAI_USE_VERTEXAI", "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT", "AGY_ACP_CCPA_PROJECT", "AGY_ACP_ENABLE_OAUTH", "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE", "AGY_CLI_DISABLE_AUTO_UPDATE", "BROWSER", "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE", "CHROME_CRASHPAD_PIPE_NAME",
];
const RETRIEVE_USER_QUOTA: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota";
const AGY_USER_AGENT: &str = "antigravity/1.5.26 windows/amd64";
/// The Gemini buckets of `agy usage --json`, in card order: (bucket id, label, kind).
/// Only Gemini: the "Claude and GPT models" buckets are left out of Antigravity cards.
const AGY_WINDOWS: [(&str, &str, &str); 2] = [
    ("gemini-5h", "Session (5h)", "session"),
    ("gemini-weekly", "Weekly", "weekly_all"),
];
/// A Gemini quota resetting later than this is the weekly window, else the 5-hour one.
const SESSION_MAX_SECS: i64 = 6 * 3600;

/// The isolated HOME one `agy usage` runs in; removed even when the run fails or times out.
struct AgyHome(std::path::PathBuf);

impl Drop for AgyHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const AGY_EXE: &str = if cfg!(windows) { "agy.exe" } else { "agy" };

/// T3 pins an ACP build. Its 1.5.26 rejects some paid accounts on the free-tier
/// check, while standalone 1.6.6 reports both windows for the same profile.
fn agy_order(
    configured: Option<&Path>,
    standalone: Option<&Path>,
    bundled: Option<&Path>,
) -> (PathBuf, Option<PathBuf>) {
    if let Some(pinned) = configured {
        return (pinned.to_owned(), None);
    }
    if let Some(installed) = standalone {
        return (installed.to_owned(), bundled.filter(|&p| p != installed).map(Path::to_owned));
    }
    (bundled.unwrap_or(Path::new(AGY_EXE)).to_owned(), None)
}

fn find_agy(configured: Option<&Path>) -> (PathBuf, Option<PathBuf>) {
    let standalone = if cfg!(windows) {
        dirs::data_local_dir().map(|d| d.join("agy").join("bin").join(AGY_EXE))
    } else {
        dirs::home_dir().map(|h| h.join(".local").join("bin").join(AGY_EXE))
    };
    agy_order(
        configured.filter(|p| p.is_file()),
        standalone.as_deref().filter(|p| p.is_file()),
        bundled_agy().as_deref(),
    )
}

fn bundled_agy() -> Option<PathBuf> {
    let subdirs = |dir: PathBuf| -> Vec<PathBuf> {
        fs::read_dir(dir).map(|it| it.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    if let Some(home) = dirs::home_dir() {
        let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
        for platform in subdirs(home.join(".t3").join("tools").join("antigravity-acp")) {
            let active = fs::read_to_string(platform.join("active.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("releaseId").and_then(Value::as_str).map(str::to_string));
            if let Some(bin) = active.map(|id| platform.join("versions").join(id).join(AGY_EXE)).filter(|p| p.is_file()) {
                return Some(bin);
            }
            for version in subdirs(platform.join("versions")) {
                let bin = version.join(AGY_EXE);
                if let Ok(modified) = fs::metadata(&bin).and_then(|m| m.modified()) {
                    found.push((modified, bin));
                }
            }
        }
        if let Some((_, bin)) = found.into_iter().max_by_key(|(t, _)| *t) {
            return Some(bin);
        }
    }
    None
}

/// A failed `agy usage`, in words `login_error` (main.rs) knows when it is a dead login.
fn agy_error(output: &str) -> String {
    let low = output.to_lowercase();
    if ["not logged in", "unauthenticated", "invalid_grant", "sign in", "oauth token"].iter().any(|k| low.contains(k)) {
        return "not signed in — connect account in T3 Code".into();
    }
    if low.contains("not currently available in your location") {
        return "Antigravity refused this account: not available in your location".into();
    }
    let line = output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
    let line = line.strip_prefix("Error: ").unwrap_or(line);
    let short: String = line.chars().take(160).collect();
    format!("agy usage: {short}")
}

/// Windows of `agy usage --json`. A bucket nobody used yet reports `reset_time`
/// 1970-01-01 — that is "no reset scheduled", not "resets now".
fn antigravity_windows(data: &Value) -> Vec<UsageWindow> {
    let buckets: Vec<&Value> = data
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("buckets").and_then(Value::as_array))
        .flatten()
        .collect();
    AGY_WINDOWS
        .iter()
        .filter_map(|&(id, label, kind)| {
            let bucket = buckets.iter().find(|b| b.get("id").and_then(Value::as_str) == Some(id))?;
            let reset = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty() && !t.starts_with("1970-"));
            // proto3 JSON drops a zero `remaining_fraction`: a used-up bucket (it has a reset time)
            let remaining = match bucket.get("remaining_fraction").and_then(Value::as_f64) {
                Some(f) if f.is_finite() => f,
                None if reset.is_some() => 0.0,
                _ => return None,
            };
            Some(gemini_window(label, kind, remaining, reset))
        })
        .collect()
}

fn gemini_window(label: &str, kind: &str, remaining: f64, reset: Option<&str>) -> UsageWindow {
    UsageWindow {
        label: label.into(),
        percent: (((1.0 - remaining) * 100.0).clamp(0.0, 100.0) * 10.0).round() / 10.0,
        kind: Some(kind.into()),
        scope: Some(json!("gemini")),
        resets_at: reset.map_or(Value::Null, |t| json!(t)),
    }
}

/// Unix seconds of an RFC 3339 time (`2026-12-13T03:10:09Z`, fractions and offsets allowed).
fn rfc3339_secs(t: &str) -> Option<i64> {
    let num = |s: &str| s.parse::<i64>().ok();
    let (date, rest) = t.split_once('T')?;
    let mut d = date.splitn(3, '-');
    let (y, m, day) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    let (clock, offset) = match rest.find(['Z', 'z', '+', '-']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let mut c = clock.split('.').next()?.splitn(3, ':');
    let (hh, mm, ss) = (num(c.next()?)?, num(c.next()?)?, num(c.next()?)?);
    let offset = match offset.chars().next() {
        Some(sign @ ('+' | '-')) => {
            let (oh, om) = offset[1..].split_once(':')?;
            (num(oh)? * 3600 + num(om)? * 60) * if sign == '-' { -1 } else { 1 }
        }
        _ => 0,
    };
    // days since 1970-01-01 (Howard Hinnant's days_from_civil)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss - offset)
}

/// The Gemini window of a `retrieveUserQuota` answer. It has one bucket per model with
/// only the limit that binds now, so this is either the 5-hour or the weekly window,
/// told apart by how far away its reset is. All Gemini models share one bucket; the
/// most used one is taken in case they ever differ.
fn quota_gemini_window(v: &Value, now_secs: i64) -> Option<UsageWindow> {
    let (remaining, reset) = v
        .get("buckets")
        .and_then(Value::as_array)?
        .iter()
        .filter(|b| b.get("modelId").and_then(Value::as_str).is_some_and(|m| m.starts_with("gemini-")))
        .filter_map(|b| {
            let reset = b
                .get("resetTime")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty() && !t.starts_with("1970-"));
            // proto3 JSON drops a zero fraction: used up when it has a reset time
            let remaining = match b.get("remainingFraction").and_then(Value::as_f64) {
                Some(f) if f.is_finite() => f,
                None if reset.is_some() => 0.0,
                _ => return None,
            };
            Some((remaining, reset))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))?;
    let session = reset.and_then(rfc3339_secs).is_some_and(|at| at - now_secs <= SESSION_MAX_SECS);
    Some(if session {
        gemini_window("Session (5h)", "session", remaining, reset)
    } else {
        gemini_window("Weekly", "weekly_all", remaining, reset)
    })
}

/// Plan badge from a `loadCodeAssist` answer: the paid Google AI tier, else the current one.
fn antigravity_plan(v: &Value) -> Option<String> {
    let tier = |key: &str| {
        let t = v.get(key).filter(|t| t.is_object())?;
        let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let name = t.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        (!id.is_empty() || !name.is_empty()).then_some((id, name))
    };
    if let Some((id, name)) = tier("paidTier") {
        if id.contains("ultra") || name.contains("Ultra") {
            return Some("Ultra".into());
        }
        if id.contains("pro") || name.contains("Pro") {
            return Some("Pro".into());
        }
        if !name.is_empty() {
            return Some(name);
        }
    }
    let (id, name) = tier("currentTier")?;
    if id == "free-tier" {
        Some("Free".into())
    } else {
        (!name.is_empty()).then_some(name)
    }
}

/// A client through the instance's own proxy (T3 `environment`), else the shared one.
fn agy_client(client: &reqwest::Client, env: &[(String, String)]) -> reqwest::Client {
    let proxy = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
        .iter()
        .find_map(|key| env.iter().find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty()))
        .map(|(_, v)| v.trim());
    proxy
        .and_then(|url| reqwest::Proxy::all(url).ok())
        .and_then(|p| reqwest::Client::builder().proxy(p).timeout(Duration::from_secs(20)).build().ok())
        .unwrap_or_else(|| client.clone())
}

static AGY_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Quota from `agy usage --json` run against a copy of the profile's token (so it never
/// races the `agy --acp` T3 is running on the same profile), plan from `loadCodeAssist`.
pub async fn fetch_antigravity(
    client: &reqwest::Client,
    dir: &Path,
    binary: Option<&Path>,
    env: &[(String, String)],
) -> Result<ProviderUsage, String> {
    let token_path = crate::config::antigravity_token(dir).ok_or("oauth token not found — connect account in T3 Code")?;
    let original = fs::read_to_string(&token_path).map_err(|e| format!("oauth token: {e}"))?;
    let token: Value = serde_json::from_str(&original).map_err(|e| format!("oauth token: {e}"))?;
    let email = token.get("id_token_email").and_then(Value::as_str).map(str::to_string);

    let home = AgyHome(std::env::temp_dir().join(format!(
        "uzalka-agy-{}-{}",
        std::process::id(),
        AGY_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    let cli = home.0.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&cli).map_err(|e| format!("agy home: {e}"))?;
    let copy = cli.join("antigravity-oauth-token");
    fs::write(&copy, &original).map_err(|e| format!("agy home: {e}"))?;

    let (primary, backup) = find_agy(binary);
    let first = agy_usage(&primary, &home, env).await;
    let usage = match backup {
        Some(other) => with_agy_backup(first, agy_usage(&other, &home, env)).await,
        None => first,
    };

    // agy refreshes an expired token in the copy; the T3 file stays as T3 left it
    let access = fs::read_to_string(&copy)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .as_ref()
        .or(Some(&token))
        .and_then(|t| t.pointer("/token/access_token").and_then(Value::as_str).map(str::to_string))
        .filter(|a| !a.is_empty());
    drop(home);

    let api = agy_client(client, env);
    let code_assist = load_code_assist(&api, access.as_deref()).await;
    let plan = code_assist.as_ref().and_then(antigravity_plan);

    let agy_failed = match usage {
        Ok(result) => return Ok(ProviderUsage { email, plan, ..result }),
        Err(error) => error,
    };

    // The per-model API can only supply one window. Use it as a last resort.
    let (Some(access), Some(lca)) = (access, code_assist) else {
        return Err(agy_failed);
    };
    if ["currentTier", "paidTier"].iter().all(|k| lca.get(*k).map_or(true, Value::is_null)) {
        return Err(agy_failed);
    }
    let project = lca
        .get("cloudaicompanionProject")
        .and_then(|p| p.as_str().or_else(|| p.get("id").and_then(Value::as_str)))
        .filter(|p| !p.is_empty())
        .unwrap_or("aicode-consumers");
    let Some(quota) = code_assist_call(&api, &access, RETRIEVE_USER_QUOTA, json!({ "project": project })).await else {
        return Err(agy_failed);
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let Some(window) = quota_gemini_window(&quota, now) else {
        return Err(agy_failed);
    };
    Ok(ProviderUsage { email, plan, credits: None, windows: vec![window], raw: quota })
}

/// Poll the second CLI only for missing windows or a client failure. Keep the
/// windows and raw data from one response, even if neither client has both.
async fn with_agy_backup(
    first: Result<ProviderUsage, String>,
    backup: impl std::future::Future<Output = Result<ProviderUsage, String>>,
) -> Result<ProviderUsage, String> {
    let count = match &first {
        Ok(usage) if usage.windows.len() == AGY_WINDOWS.len() => return first,
        Ok(usage) => usage.windows.len(),
        Err(error) => {
            let lower = error.to_lowercase();
            if ["not signed in", "429", "rate limit"].iter().any(|s| lower.contains(s)) {
                return first;
            }
            0
        }
    };
    match backup.await {
        Ok(usage) if usage.windows.len() > count => Ok(usage),
        _ => first,
    }
}

async fn agy_usage(binary: &Path, home: &AgyHome, env: &[(String, String)]) -> Result<ProviderUsage, String> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(["usage", "--json"]);
    for key in AGY_SCRUBBED_ENV {
        cmd.env_remove(key);
    }
    cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .env("HOME", &home.0)
        .env("USERPROFILE", &home.0)
        .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let child = cmd.spawn().map_err(|e| format!("agy: {e} — install Antigravity in T3 Code"))?;
    let out = tokio::time::timeout(AGY_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "agy usage timed out (25 s)".to_string())?
        .map_err(|e| format!("agy: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    parse_agy_usage(&stdout, &stderr)
}

fn parse_agy_usage(stdout: &str, stderr: &str) -> Result<ProviderUsage, String> {
    let data = stdout
        .find('{')
        .and_then(|at| serde_json::from_str::<Value>(stdout[at..].trim()).ok())
        .filter(|v| v.get("status").and_then(Value::as_str) == Some("SUCCESS"));
    if let Some(data) = data {
        let windows = antigravity_windows(&data);
        if windows.is_empty() {
            return Err("agy usage: no quota buckets in the answer".into());
        }
        let raw = data.pointer("/command/data").cloned().unwrap_or(Value::Null);
        return Ok(ProviderUsage { windows, raw, ..ProviderUsage::default() });
    }
    Err(agy_error(if stderr.trim().is_empty() { stdout } else { stderr }))
}

/// `loadCodeAssist`: the account's tiers and Code Assist project (best effort).
async fn load_code_assist(api: &reqwest::Client, access: Option<&str>) -> Option<Value> {
    code_assist_call(api, access?, LOAD_CODE_ASSIST, json!({ "metadata": { "ideType": "ANTIGRAVITY" } })).await
}

/// Generous: behind a slow Antigravity unlocker route one call takes 7-8 s.
const CODE_ASSIST_TIMEOUT: Duration = Duration::from_secs(15);

async fn code_assist_call(api: &reqwest::Client, access: &str, url: &str, body: Value) -> Option<Value> {
    let resp = api
        .post(url)
        .bearer_auth(access)
        .header("User-Agent", AGY_USER_AGENT)
        .timeout(CODE_ASSIST_TIMEOUT)
        .json(&body)
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success())?;
    resp.json::<Value>().await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_limits_preserve_kind_scope_and_ignore_invalid_percent() {
        let scope = json!({"model": {"id": null, "display_name": "Fable"}, "surface": null});
        let windows = claude_windows(&json!({"limits": [
            {"kind": "session", "percent": 0, "resets_at": null, "scope": null},
            {"kind": "weekly_all", "percent": 2, "resets_at": "2026-09-10T00:00:00Z", "scope": null},
            {"kind": "weekly_scoped", "percent": 4, "scope": scope},
            {"kind": "weekly_scoped", "percent": null},
            {"kind": "weekly_scoped"},
            {"kind": "weekly_scoped", "percent": "0"},
            {"kind": "weekly_scoped", "percent": -1}
        ]}));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].percent, 0.0);
        assert_eq!(windows[0].kind.as_deref(), Some("session"));
        assert_eq!(windows[1].kind.as_deref(), Some("weekly_all"));
        assert_eq!(windows[2].kind.as_deref(), Some("weekly_scoped"));
        assert_eq!(windows[2].scope.as_ref(), Some(&scope));
    }

    #[test]
    fn codex_window_labels_and_kinds_by_length() {
        assert_eq!(window_label(5 * 3600, ""), "Session (5h)");
        assert_eq!(window_label(604_800, ""), "Weekly");
        assert_eq!(window_label(30 * 86400, ""), "Monthly");
        assert_eq!(window_label(24 * 3600, "x "), "x 24h");
        assert_eq!(codex_window_kind(5 * 3600).as_deref(), Some("session"));
        assert_eq!(codex_window_kind(604_800).as_deref(), Some("weekly_all"));
        assert_eq!(codex_window_kind(30 * 86400).as_deref(), Some("monthly"));
        assert_eq!(codex_window_kind(24 * 3600), None);
    }

    #[test]
    fn codex_plan_badges() {
        assert_eq!(codex_plan_name("self_serve_business_prolite"), "Business ProLite");
        assert_eq!(codex_plan_name("pro"), "Pro");
        assert_eq!(codex_plan_name("enterprise"), "Enterprise");
        assert_eq!(codex_plan_name("free"), "Free");
        assert_eq!(codex_plan_name("edu_plus_trial"), "Edu Plus Trial");
    }

    #[test]
    fn codex_refused_token_reads_as_dead_login() {
        assert!(usage_http_error(401).contains("sign in to Codex"));
        assert!(usage_http_error(403).contains("sign in to Codex"));
        assert_eq!(usage_http_error(500), "usage: HTTP 500");
    }

    #[test]
    fn legacy_claude_limits_have_kinds_without_fabricated_zero() {
        let windows = claude_windows(&json!({
            "five_hour": {"utilization": 5},
            "seven_day": {"utilization": 10}
        }));
        assert_eq!(windows[0].kind.as_deref(), Some("session"));
        assert_eq!(windows[1].kind.as_deref(), Some("weekly_all"));
        assert!(claude_windows(&json!({"five_hour": {}, "seven_day": {"utilization": null}})).is_empty());
    }

    #[test]
    fn agy_prefers_standalone_for_quotas_but_respects_explicit_binary() {
        let bundled = Path::new("t3/agy");
        let installed = Path::new("standalone/agy");
        let explicit = Path::new("custom/agy");
        assert_eq!(
            agy_order(None, Some(installed), Some(bundled)),
            (installed.to_owned(), Some(bundled.to_owned()))
        );
        assert_eq!(
            agy_order(Some(explicit), Some(installed), Some(bundled)),
            (explicit.to_owned(), None)
        );
        assert_eq!(agy_order(None, None, Some(bundled)), (bundled.to_owned(), None));
        assert_eq!(agy_order(None, Some(installed), None), (installed.to_owned(), None));
        assert_eq!(agy_order(None, None, None), (AGY_EXE.into(), None));
    }

    /// `agy usage --json` as received on 2026-12-09 (description texts shortened).
    const AGY_USAGE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t85%\n","duration_seconds":0,"num_turns":0,"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.8511307835578918,"reset_time":"2026-12-15T12:12:17Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.8215133547782898,"reset_time":"2026-12-08T22:12:17Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

    #[tokio::test]
    async fn agy_recovers_both_gemini_windows_before_using_per_model_quota() {
        let failed = parse_agy_usage("", "Error: Eligibility check failed: not currently available in your location");
        let answer = with_agy_backup(failed, async { parse_agy_usage(AGY_USAGE, "") }).await.unwrap();
        assert_eq!(answer.windows.len(), 2);
        assert_eq!(answer.windows[1].kind.as_deref(), Some("weekly_all"));
        assert_eq!(answer.raw["groups"][0]["buckets"][0]["id"], "gemini-weekly");

        let partial = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"id":"gemini-5h","remaining_fraction":0.86}]}]}}}"#;
        let retry = with_agy_backup(parse_agy_usage(partial, ""), async { parse_agy_usage(AGY_USAGE, "") }).await;
        assert_eq!(retry.unwrap().windows.len(), 2);
        let kept = with_agy_backup(parse_agy_usage(partial, ""), async { Err("timeout".into()) }).await;
        assert_eq!(kept.unwrap().windows[0].percent, 14.0);
    }

    #[tokio::test]
    async fn agy_skips_backup_for_complete_answers_login_errors_and_rate_limits() {
        let complete = parse_agy_usage(AGY_USAGE, "");
        let result = with_agy_backup(complete, async { panic!("duplicate request") }).await.unwrap();
        assert_eq!(result.windows.len(), 2);
        for error in ["Error: not logged in", "Error: 429", "Rate limit exceeded"] {
            let failed = parse_agy_usage("", error);
            let result = with_agy_backup(failed, async { panic!("unexpected retry") }).await;
            assert_eq!(result.unwrap_err(), agy_error(error));
        }
    }

    #[test]
    fn antigravity_usage_is_the_two_gemini_windows_only() {
        let windows = antigravity_windows(&serde_json::from_str(AGY_USAGE).unwrap());
        let labels: Vec<&str> = windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["Session (5h)", "Weekly"], "no Claude/GPT buckets");
        let kinds: Vec<&str> = windows.iter().map(|w| w.kind.as_deref().unwrap()).collect();
        assert_eq!(kinds, ["session", "weekly_all"]);
        assert_eq!(windows[0].percent, 17.8);
        assert_eq!(windows[1].percent, 14.9);
        assert_eq!(windows[0].resets_at, json!("2026-12-08T22:12:17Z"));
        assert!(windows.iter().all(|w| w.scope == Some(json!("gemini"))));
    }

    #[test]
    fn antigravity_used_up_and_broken_buckets() {
        let data = json!({"command": {"data": {"groups": [{"buckets": [
            {"id": "gemini-5h", "reset_time": "2026-12-09T03:00:00Z"},
            {"id": "gemini-weekly", "reset_time": "1970-01-01T00:00:00Z"},
            {"id": "3p-5h", "remaining_fraction": 0.5, "reset_time": "2026-12-09T03:00:00Z"}
        ]}]}}});
        let windows = antigravity_windows(&data);
        assert_eq!(windows.len(), 1, "no fraction and no reset time: nothing to show");
        assert_eq!((windows[0].label.as_str(), windows[0].percent), ("Session (5h)", 100.0));
        assert!(antigravity_windows(&json!({"status": "SUCCESS"})).is_empty());
    }

    #[test]
    fn rfc3339_to_unix_seconds() {
        assert_eq!(rfc3339_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_secs("2026-12-13T03:10:09Z"), Some(1_797_131_409));
        assert_eq!(rfc3339_secs("2026-12-13T10:10:09.25+07:00"), Some(1_797_131_409));
        assert_eq!(rfc3339_secs("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        assert_eq!(rfc3339_secs("soon"), None);
    }

    /// `retrieveUserQuota` for Antigravity Softmax on 2026-12-09 (one bucket per model).
    fn softmax_quota(fraction: Value, reset: &str) -> Value {
        json!({"buckets": [
            {"resetTime": "2026-12-09T01:03:55Z", "tokenType": "WTUS", "modelId": "claude-opus-5-5-high", "remainingFraction": 0.01},
            {"resetTime": reset, "tokenType": "WTUS", "modelId": "gemini-3-flash", "remainingFraction": fraction},
            {"resetTime": reset, "tokenType": "WTUS", "modelId": "gemini-4-hydrogen-sonar", "remainingFraction": fraction},
            {"tokenType": "WTUS", "modelId": "tab_flash_lite_preview", "remainingFraction": 1}
        ]})
    }

    #[test]
    fn quota_fallback_reads_the_gemini_window_by_its_reset() {
        let now = rfc3339_secs("2026-12-08T19:40:00Z").unwrap();
        let weekly = quota_gemini_window(&softmax_quota(json!(0.0656), "2026-12-13T03:10:09Z"), now).unwrap();
        assert_eq!((weekly.label.as_str(), weekly.kind.as_deref(), weekly.percent), ("Weekly", Some("weekly_all"), 93.4));
        assert_eq!(weekly.resets_at, json!("2026-12-13T03:10:09Z"));
        assert_eq!(weekly.scope, Some(json!("gemini")), "Claude buckets are ignored");

        let session = quota_gemini_window(&softmax_quota(json!(0.7328116), "2026-12-08T22:12:17Z"), now).unwrap();
        assert_eq!((session.label.as_str(), session.kind.as_deref(), session.percent), ("Session (5h)", Some("session"), 26.7));

        let untouched = quota_gemini_window(&softmax_quota(json!(1), "1970-01-01T00:00:00Z"), now).unwrap();
        assert_eq!((untouched.label.as_str(), untouched.percent, untouched.resets_at.clone()), ("Weekly", 0.0, Value::Null));

        let used_up = json!({"buckets": [{"modelId": "gemini-3-flash", "resetTime": "2026-12-13T03:10:09Z"}]});
        assert_eq!(quota_gemini_window(&used_up, now).unwrap().percent, 100.0);
        assert!(quota_gemini_window(&json!({"buckets": [{"modelId": "claude-opus-5-5-high", "remainingFraction": 0.5}]}), now).is_none());
        assert!(quota_gemini_window(&json!({"error": {"code": 403}}), now).is_none());
    }

    #[test]
    fn antigravity_plan_badges() {
        let ultra = json!({"currentTier": {"id": "free-tier", "name": "Antigravity"},
                           "paidTier": {"id": "g1-ultra-tier", "name": "Google AI Ultra"}});
        assert_eq!(antigravity_plan(&ultra).as_deref(), Some("Ultra"));
        let pro = json!({"currentTier": {"id": "standard-tier"}, "paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"}});
        assert_eq!(antigravity_plan(&pro).as_deref(), Some("Pro"));
        let free = json!({"currentTier": {"id": "free-tier", "name": "Antigravity"}, "paidTier": null});
        assert_eq!(antigravity_plan(&free).as_deref(), Some("Free"));
        let empty_paid = json!({"currentTier": {"id": "free-tier"}, "paidTier": {}});
        assert_eq!(antigravity_plan(&empty_paid).as_deref(), Some("Free"));
        let other = json!({"currentTier": {"id": "standard-tier", "name": "Antigravity Standard"}});
        assert_eq!(antigravity_plan(&other).as_deref(), Some("Antigravity Standard"));
        assert_eq!(antigravity_plan(&json!({})), None);
    }

    #[test]
    fn antigravity_errors_read_as_dead_login_or_short_reason() {
        assert_eq!(agy_error("Error: not logged in"), "not signed in — connect account in T3 Code");
        assert_eq!(agy_error("oauth2: \"invalid_grant\""), "not signed in — connect account in T3 Code");
        assert!(agy_error("Error: Eligibility check failed: ... because it is not currently available in your location.")
            .contains("not available in your location"));
        assert_eq!(agy_error("\n  Error: boom\nmore"), "agy usage: boom");
        assert_eq!(agy_error(""), "agy usage: no output");
    }
}
