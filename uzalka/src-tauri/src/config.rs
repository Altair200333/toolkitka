use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub custom_paths: Vec<String>,
    #[serde(default)]
    pub hidden: Vec<String>,
    #[serde(default = "default_poll")]
    pub poll_seconds: u64,
    /// Local endpoint that T3 Code polls as a "CLIProxyAPI hub" (see hub.rs).
    #[serde(default)]
    pub hub: HubConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            custom_paths: Vec::new(),
            hidden: Vec::new(),
            poll_seconds: default_poll(),
            hub: HubConfig::default(),
        }
    }
}

fn default_poll() -> u64 {
    1800
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubConfig {
    #[serde(default = "default_hub_enabled")]
    pub enabled: bool,
    /// Bound on 127.0.0.1 only.
    #[serde(default = "default_hub_port")]
    pub port: u16,
    /// Management key T3 must present; generated on first start when empty.
    #[serde(default)]
    pub key: String,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            enabled: default_hub_enabled(),
            port: default_hub_port(),
            key: String::new(),
        }
    }
}

fn default_hub_enabled() -> bool {
    true
}

fn default_hub_port() -> u16 {
    8318
}

fn config_file() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("uzalka").join("config.json")
}

pub fn load_config() -> AppConfig {
    let path = config_file();
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_file();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Claude,
    Codex,
    Antigravity,
}

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    pub id: String,
    /// Stable provider identity shared by config-dir aliases; never a token.
    pub account_key: Option<String>,
    pub path: String,
    pub kind: Kind,
    pub name: String,
    pub custom: bool,
    pub hidden: bool,
    /// Set when this config dir is signed in to the same provider account as
    /// another entry (value = that entry's name).
    pub duplicate_of: Option<String>,
    /// Visible twins of a primary entry (same provider account), tried in
    /// order when fetching through the primary's own dir fails.
    pub fallbacks: Vec<String>,
    /// Antigravity: the `agy` binary set in the T3 instance (`config.binaryPath`).
    #[serde(skip)]
    pub binary_path: Option<PathBuf>,
    /// Antigravity: the T3 instance's `environment` (e.g. HTTPS_PROXY on a laptop).
    #[serde(skip)]
    pub env: Vec<(String, String)>,
}

pub fn detect_kind(dir: &Path) -> Option<Kind> {
    if dir.join(".credentials.json").is_file() {
        Some(Kind::Claude)
    } else if dir.join("auth.json").is_file() {
        Some(Kind::Codex)
    } else if antigravity_token(dir).is_some() {
        Some(Kind::Antigravity)
    } else {
        None
    }
}

/// The Antigravity OAuth token of a profile dir: T3 keeps it in `antigravity-acp/`,
/// the standalone CLI (`~/.gemini/antigravity-cli`) right in the dir.
pub fn antigravity_token(dir: &Path) -> Option<PathBuf> {
    [dir.join("antigravity-acp").join("antigravity-oauth-token"), dir.join("antigravity-oauth-token")]
        .into_iter()
        .find(|p| p.is_file())
}

/// An Antigravity provider instance of T3 Code (`providerInstances` in its settings.json).
struct T3Instance {
    profile: PathBuf,
    enabled: bool,
    name: String,
    binary: Option<PathBuf>,
    env: Vec<(String, String)>,
}

/// Antigravity instances of T3 Code; T3 names an instance's profile dir by the SHA-256
/// of its id.
fn t3_antigravity_instances(home: &Path) -> Vec<T3Instance> {
    let Some(v) = fs::read_to_string(home.join(".t3").join("userdata").join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    else {
        return Vec::new();
    };
    let Some(instances) = v.get("providerInstances").and_then(Value::as_object) else {
        return Vec::new();
    };
    let profiles = home.join(".t3").join("userdata").join("providers").join("antigravity");
    instances
        .iter()
        .filter(|(id, inst)| inst.get("driver").and_then(Value::as_str).unwrap_or(id) == "antigravity")
        .map(|(id, inst)| {
            let text = |ptr: &str| inst.pointer(ptr).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let env = match inst.get("environment") {
                Some(Value::Object(m)) => m
                    .iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|e| {
                        let key = e.get("name").or_else(|| e.get("key"))?.as_str()?;
                        Some((key.to_string(), e.get("value")?.as_str()?.to_string()))
                    })
                    .collect(),
                _ => Vec::new(),
            };
            T3Instance {
                profile: profiles.join(sha256_hex(id.as_bytes())),
                enabled: inst.get("enabled").and_then(Value::as_bool) != Some(false),
                name: text("/displayName").unwrap_or(id).to_string(),
                binary: text("/config/binaryPath").map(PathBuf::from),
                env,
            }
        })
        .collect()
}

/// SHA-256 (FIPS 180-4) as lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut s = h;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, hh] = s;
            let t1 = hh
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22)).wrapping_add((a & b) ^ (a & c) ^ (b & c));
            s = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (x, y) in h.iter_mut().zip(s) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

fn account_id(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

fn account_name(path: &Path) -> String {
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());
    base.trim_start_matches('.').to_string()
}

/// Discovered (default-path) accounts + custom-path accounts from config.
pub fn list_accounts(cfg: &AppConfig) -> Vec<Account> {
    list_accounts_in(cfg, dirs::home_dir().as_deref())
}

fn list_accounts_in(cfg: &AppConfig, home: Option<&Path>) -> Vec<Account> {
    let mut out: Vec<Account> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    // true when a new account was added (it is then `out.last()`)
    let push = |dir: PathBuf, custom: bool, out: &mut Vec<Account>, seen: &mut Vec<String>| -> bool {
        let Some(kind) = detect_kind(&dir) else { return false };
        let id = account_id(&dir);
        if seen.contains(&id) {
            return false;
        }
        seen.push(id.clone());
        out.push(Account {
            account_key: account_key(&dir, kind),
            hidden: cfg.hidden.contains(&id),
            name: account_name(&dir),
            path: dir.to_string_lossy().to_string(),
            id,
            kind,
            custom,
            duplicate_of: None,
            fallbacks: Vec::new(),
            binary_path: None,
            env: Vec::new(),
        });
        true
    };

    if let Some(home) = home {
        if let Ok(entries) = fs::read_dir(home) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .map(|n| {
                                let n = n.to_string_lossy();
                                n.starts_with(".claude") || n.starts_with(".codex")
                            })
                            .unwrap_or(false)
                })
                .collect();
            dirs.sort();
            for d in dirs {
                push(d, false, &mut out, &mut seen);
            }
        }

        // Antigravity, in the order twins pick their primary: the named T3 instances,
        // then T3 profiles settings.json no longer lists, then the standalone CLI.
        // A profile of an instance disabled in T3 stays out.
        let instances = t3_antigravity_instances(home);
        let known: Vec<String> = instances.iter().map(|i| account_id(&i.profile)).collect();
        for inst in instances.into_iter().filter(|i| i.enabled) {
            if antigravity_token(&inst.profile).is_some() && push(inst.profile, false, &mut out, &mut seen) {
                let acc = out.last_mut().expect("just pushed");
                acc.name = inst.name;
                acc.binary_path = inst.binary;
                acc.env = inst.env;
            }
        }
        let profiles = home.join(".t3").join("userdata").join("providers").join("antigravity");
        if let Ok(entries) = fs::read_dir(&profiles) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| antigravity_token(p).is_some() && !known.contains(&account_id(p)))
                .collect();
            dirs.sort();
            for d in dirs {
                let short: String = account_name(&d).chars().take(8).collect();
                if push(d, false, &mut out, &mut seen) {
                    out.last_mut().expect("just pushed").name = format!("Antigravity {short}");
                }
            }
        }
        let cli = home.join(".gemini").join("antigravity-cli");
        if antigravity_token(&cli).is_some() && push(cli, false, &mut out, &mut seen) {
            out.last_mut().expect("just pushed").name = "Antigravity CLI".into();
        }
    }

    for p in &cfg.custom_paths {
        push(PathBuf::from(p), true, &mut out, &mut seen);
    }

    // Group entries signed in to the same provider account. One entry per
    // group is the primary (the card that is shown and fetched): the first
    // visible one in path order, so hiding an entry in settings hands the
    // card to its twin. The other visible twins become fallbacks.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, acc) in out.iter().enumerate() {
        let Some(key) = &acc.account_key else {
            continue;
        };
        groups.entry(key.clone()).or_default().push(i);
    }
    for members in groups.values() {
        if members.len() < 2 {
            continue;
        }
        let primary = members
            .iter()
            .copied()
            .find(|&i| !out[i].hidden)
            .unwrap_or(members[0]);
        let primary_name = out[primary].name.clone();
        for &i in members {
            if i == primary {
                continue;
            }
            out[i].duplicate_of = Some(primary_name.clone());
            if !out[i].hidden {
                let twin = out[i].path.clone();
                out[primary].fallbacks.push(twin);
            }
        }
    }

    out
}

/// Path to the `.claude.json` for a Claude config dir. The default `~/.claude`
/// install keeps it next to the dir (`~/.claude.json`); CLAUDE_CONFIG_DIR
/// setups keep it inside.
pub fn claude_config_json(dir: &Path) -> Option<PathBuf> {
    let inside = dir.join(".claude.json");
    if inside.is_file() {
        return Some(inside);
    }
    if dir.file_name().is_some_and(|n| n == ".claude") {
        let sibling = dir.parent()?.join(".claude.json");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

/// Stable identity of the signed-in account (not the config dir).
pub fn account_key(dir: &Path, kind: Kind) -> Option<String> {
    let identity = account_identity(dir, kind)?;
    if identity.trim().is_empty() {
        return None;
    }
    let provider = match kind {
        Kind::Claude => "claude",
        Kind::Codex => "codex",
        Kind::Antigravity => "antigravity",
    };
    Some(format!("{provider}:{identity}"))
}

fn account_identity(dir: &Path, kind: Kind) -> Option<String> {
    match kind {
        Kind::Claude => {
            let v: Value =
                serde_json::from_str(&fs::read_to_string(claude_config_json(dir)?).ok()?).ok()?;
            let user = v
                .pointer("/oauthAccount/accountUuid")
                .and_then(Value::as_str)
                .or_else(|| v.pointer("/oauthAccount/emailAddress").and_then(Value::as_str))?;
            if user.trim().is_empty() {
                return None;
            }
            // One login can sit in several organizations (a personal Max and a
            // company Team on the same email); each one has its own limits.
            match v.pointer("/oauthAccount/organizationUuid").and_then(Value::as_str) {
                Some(org) if !org.trim().is_empty() => Some(format!("{user}/{org}")),
                _ => Some(user.to_string()),
            }
        }
        Kind::Codex => {
            let v: Value =
                serde_json::from_str(&fs::read_to_string(dir.join("auth.json")).ok()?).ok()?;
            let account = v.pointer("/tokens/account_id").and_then(Value::as_str)?;
            // Two seats of one Team/Business workspace share the account id; each one has its own limits.
            let user = v.pointer("/tokens/id_token").and_then(Value::as_str).and_then(codex_user_id);
            match user {
                Some(user) if !account.trim().is_empty() && !user.trim().is_empty() => Some(format!("{account}/{user}")),
                _ => Some(account.to_string()),
            }
        }
        // One Google account per email; each one has its own quota.
        Kind::Antigravity => {
            let v: Value = serde_json::from_str(&fs::read_to_string(antigravity_token(dir)?).ok()?).ok()?;
            let email = v.get("id_token_email").and_then(Value::as_str)?.trim().to_lowercase();
            (!email.is_empty()).then_some(email)
        }
    }
}

/// The ChatGPT user id in a Codex `id_token` (a JWT; the signature is not checked, only read).
fn codex_user_id(jwt: &str) -> Option<String> {
    use base64::Engine;
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let auth = v.get("https://api.openai.com/auth")?;
    auth.get("chatgpt_user_id").or_else(|| auth.get("user_id")).and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A Claude config dir with only `.claude.json` in it.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(oauth_account: Value) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "uzalka-config-{}-{}-{}", std::process::id(), crate::now_ms(), NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let body = serde_json::json!({ "oauthAccount": oauth_account });
            fs::write(dir.join(".claude.json"), body.to_string()).unwrap();
            Self(dir)
        }

        fn key(&self) -> Option<String> {
            account_key(&self.0, Kind::Claude)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A Codex home with only `auth.json` in it.
    fn codex_dir(account_id: &str, id_token: Option<Value>) -> TestDir {
        let dir = std::env::temp_dir().join(format!(
            "uzalka-codex-{}-{}-{}", std::process::id(), crate::now_ms(), NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        use base64::Engine;
        let jwt = id_token.map(|p| {
            let enc = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
            format!("{}.{}.sig", enc(r#"{"alg":"RS256"}"#), enc(&p.to_string()))
        });
        let body = serde_json::json!({ "tokens": { "account_id": account_id, "id_token": jwt } });
        fs::write(dir.join("auth.json"), body.to_string()).unwrap();
        TestDir(dir)
    }

    #[test]
    fn codex_seats_of_one_workspace_are_two_accounts() {
        let claims = |user: &str| serde_json::json!({ "https://api.openai.com/auth": { "chatgpt_user_id": user, "chatgpt_account_id": "ws" } });
        let a = codex_dir("ws", Some(claims("user-a")));
        let b = codex_dir("ws", Some(claims("user-b")));
        assert_eq!(account_key(&a.0, Kind::Codex).as_deref(), Some("codex:ws/user-a"));
        assert_eq!(account_key(&b.0, Kind::Codex).as_deref(), Some("codex:ws/user-b"));
        let legacy = codex_dir("ws", Some(serde_json::json!({ "https://api.openai.com/auth": { "user_id": "u9" } })));
        assert_eq!(account_key(&legacy.0, Kind::Codex).as_deref(), Some("codex:ws/u9"));
    }

    #[test]
    fn codex_key_falls_back_to_the_account_id() {
        let no_token = codex_dir("ws", None);
        assert_eq!(account_key(&no_token.0, Kind::Codex).as_deref(), Some("codex:ws"));
        let bad = codex_dir("ws", None);
        fs::write(bad.0.join("auth.json"), r#"{"tokens":{"account_id":"ws","id_token":"not.a-jwt!.x"}}"#).unwrap();
        assert_eq!(account_key(&bad.0, Kind::Codex).as_deref(), Some("codex:ws"));
        let no_user = codex_dir("ws", Some(serde_json::json!({ "email": "a@b.c" })));
        assert_eq!(account_key(&no_user.0, Kind::Codex).as_deref(), Some("codex:ws"));
    }

    #[test]
    fn same_login_in_two_organizations_is_two_accounts() {
        let personal = TestDir::new(serde_json::json!({ "accountUuid": "u1", "organizationUuid": "org-max" }));
        let team = TestDir::new(serde_json::json!({ "accountUuid": "u1", "organizationUuid": "org-team" }));
        assert_eq!(personal.key().as_deref(), Some("claude:u1/org-max"));
        assert_eq!(team.key().as_deref(), Some("claude:u1/org-team"));
    }

    #[test]
    fn same_login_and_organization_is_one_account() {
        let a = TestDir::new(serde_json::json!({ "accountUuid": "u1", "organizationUuid": "org" }));
        let b = TestDir::new(serde_json::json!({ "accountUuid": "u1", "organizationUuid": "org" }));
        assert_eq!(a.key().as_deref(), Some("claude:u1/org"));
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn without_organization_the_key_is_the_login() {
        let no_org = TestDir::new(serde_json::json!({ "accountUuid": "u1" }));
        let empty_org = TestDir::new(serde_json::json!({ "accountUuid": "u1", "organizationUuid": "" }));
        let email_only = TestDir::new(serde_json::json!({ "emailAddress": "a@b.c", "organizationUuid": "org" }));
        let no_login = TestDir::new(serde_json::json!({ "accountUuid": " ", "organizationUuid": "org" }));
        assert_eq!(no_org.key().as_deref(), Some("claude:u1"));
        assert_eq!(empty_org.key().as_deref(), Some("claude:u1"));
        assert_eq!(email_only.key().as_deref(), Some("claude:a@b.c/org"));
        assert_eq!(no_login.key(), None);
    }

    #[test]
    fn sha256_names_t3_profile_dirs() {
        assert_eq!(sha256_hex(b"antigravity"), "ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32");
        assert_eq!(
            sha256_hex(b"antigravity_antigravity_literal"),
            "0eb7616e7f2d8a42c56ef438c9bd54993a8189cb4947e21587fb269a3be42f86"
        );
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        // two-block message (56+ bytes)
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    /// A fake home dir with T3 Code's Antigravity layout.
    fn ag_home() -> TestDir {
        let dir = std::env::temp_dir().join(format!(
            "uzalka-home-{}-{}-{}", std::process::id(), crate::now_ms(), NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }

    fn ag_profile(dir: &Path, email: &str, inside_acp: bool) {
        let at = if inside_acp { dir.join("antigravity-acp") } else { dir.to_path_buf() };
        fs::create_dir_all(&at).unwrap();
        let body = serde_json::json!({ "token": { "access_token": "x" }, "id_token_email": email });
        fs::write(at.join("antigravity-oauth-token"), body.to_string()).unwrap();
    }

    fn t3_profile(home: &Path, instance: &str) -> PathBuf {
        home.join(".t3/userdata/providers/antigravity").join(sha256_hex(instance.as_bytes()))
    }

    fn write_settings(home: &Path) {
        let settings = serde_json::json!({ "providerInstances": {
            "antigravity": { "driver": "antigravity", "displayName": "Antigravity Softmax", "enabled": true, "config": { "binaryPath": "" } },
            "antigravity_antigravity_literal": {
                "driver": "antigravity", "displayName": "Antigravity Literal",
                "config": { "binaryPath": "C:\\agy\\agy.exe" },
                "environment": { "HTTPS_PROXY": "http://192.168.0.10:8733" }
            },
            "antigravity_off": { "driver": "antigravity", "displayName": "Off", "enabled": false },
            "codex": { "driver": "codex" }
        }});
        fs::create_dir_all(home.join(".t3/userdata")).unwrap();
        fs::write(home.join(".t3/userdata/settings.json"), settings.to_string()).unwrap();
    }

    #[test]
    fn t3_antigravity_instances_are_discovered_with_name_binary_and_env() {
        let home = ag_home();
        write_settings(&home.0);
        ag_profile(&t3_profile(&home.0, "antigravity"), "M.User@Gmail.com ", true);
        ag_profile(&t3_profile(&home.0, "antigravity_antigravity_literal"), "n.user@gmail.com", true);
        ag_profile(&t3_profile(&home.0, "antigravity_off"), "off@gmail.com", true);

        let accounts = list_accounts_in(&AppConfig::default(), Some(&home.0));
        assert_eq!(accounts.len(), 2, "the disabled instance stays out");
        let (soft, lit) = (&accounts[0], &accounts[1]);
        assert_eq!((soft.kind, soft.name.as_str()), (Kind::Antigravity, "Antigravity Softmax"));
        assert_eq!(soft.account_key.as_deref(), Some("antigravity:m.user@gmail.com"));
        assert_eq!(soft.binary_path, None);
        assert!(soft.env.is_empty());
        assert_eq!(lit.name, "Antigravity Literal");
        assert_eq!(lit.account_key.as_deref(), Some("antigravity:n.user@gmail.com"));
        assert_eq!(lit.binary_path.as_deref(), Some(Path::new("C:\\agy\\agy.exe")));
        assert_eq!(lit.env, vec![("HTTPS_PROXY".to_string(), "http://192.168.0.10:8733".to_string())]);
        assert!(accounts.iter().all(|a| a.duplicate_of.is_none() && !a.hidden));
    }

    #[test]
    fn named_t3_instance_wins_over_its_unnamed_twins() {
        let home = ag_home();
        write_settings(&home.0);
        ag_profile(&t3_profile(&home.0, "antigravity"), "m.user@gmail.com", true);
        // the same Google account in a stale T3 profile and in the standalone CLI
        ag_profile(&home.0.join(".t3/userdata/providers/antigravity/0000aaaa"), "M.USER@gmail.com", false);
        ag_profile(&home.0.join(".gemini/antigravity-cli"), "m.user@gmail.com", false);

        let accounts = list_accounts_in(&AppConfig::default(), Some(&home.0));
        assert_eq!(accounts.len(), 3);
        assert_eq!(accounts[0].name, "Antigravity Softmax");
        assert_eq!(accounts[0].duplicate_of, None);
        assert_eq!(accounts[1].name, "Antigravity 0000aaaa");
        assert_eq!(accounts[2].name, "Antigravity CLI");
        for twin in &accounts[1..] {
            assert_eq!(twin.duplicate_of.as_deref(), Some("Antigravity Softmax"));
        }
        assert_eq!(accounts[0].fallbacks.len(), 2);
    }

    #[test]
    fn hiding_one_antigravity_account_keeps_the_other() {
        let home = ag_home();
        write_settings(&home.0);
        ag_profile(&t3_profile(&home.0, "antigravity"), "m.user@gmail.com", true);
        ag_profile(&t3_profile(&home.0, "antigravity_antigravity_literal"), "n.user@gmail.com", true);
        let all = list_accounts_in(&AppConfig::default(), Some(&home.0));
        let cfg = AppConfig { hidden: vec![all[1].id.clone()], ..AppConfig::default() };

        let accounts = list_accounts_in(&cfg, Some(&home.0));
        assert!(!accounts[0].hidden);
        assert!(accounts[1].hidden);
        assert!(accounts.iter().all(|a| a.duplicate_of.is_none()), "two Google accounts are never twins");
        assert!(accounts[0].fallbacks.is_empty());
        assert_eq!(detect_kind(&t3_profile(&home.0, "antigravity")), Some(Kind::Antigravity));
    }
}
