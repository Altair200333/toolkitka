# codex-router

A drop-in `codex.exe` that switches between your Codex (ChatGPT) accounts automatically.
Your app (T3 Code, a terminal, a script) starts it exactly like the Codex CLI. The router decides which
account should run this thread, then runs the real `codex.exe` with `CODEX_HOME` set to that account.

T3 Code keeps one `codex app-server` running for all its threads, so in that mode the router is the
app server: it starts one real app server per account when first needed and passes each JSON-RPC
message to the one that holds the thread.

```text
T3 ── JSON-RPC (stdin/stdout) ──▶ codex-router app-server
                                    │ instance-level requests (account/*, model/list, config/*)
                                    ├──▶ codex app-server  CODEX_HOME = face account
                                    │ thread/start, thread/resume, turn/start ... by threadId
                                    └──▶ codex app-server  CODEX_HOME = other account (started lazily)

a terminal ── codex exec / resume <id> ──▶ codex-router ──▶ codex.exe  CODEX_HOME = chosen account
```

## What it does

- **New thread** goes to the account whose weekly limit resets soonest, among accounts with at
  least `new_chat_min_percent` left, so that quota is not wasted. Resets less than an hour apart count
  as a tie: fewer threads open there wins, then more left.
- **A thread stays on its account** while it has `switch_below_percent` or more left (moving costs a
  prompt-cache miss), unless that account can't serve (dead login, refused, auth errors) or another
  account's unused weekly quota resets within `burn_soon_hours`.
- **Moves happen between turns, never mid-answer.** On `turn/start` with a better account, the
  router unsubscribes the thread on the old app server, copies its rollout file over byte for byte,
  `thread/resume`s it on the new one with the thread's settings, and starts the turn there. If any
  step fails the thread is loaded back where it was and the turn runs there.
- **Hit a usage limit mid-turn?** If another account has room, T3 is told (in an
  `account/rateLimits/updated` sent right before the failed `turn/completed`) that the limit resets
  in 15 s. T3's auto-resume of limited threads (`autoResumeLimitedThreads`) then sends "Continue",
  and that turn moves the thread. When no account has room, T3 hears the earliest real reset.
- **Request ids are rewritten both ways.** T3's ids map to per-backend ids and back; requests an app
  server sends T3 (approvals, user input, elicitation) get ids from 1 000 000 000 up, so two accounts'
  `id: 0` never collide, and `serverRequest/resolved` carries the id T3 knows.
- **What T3 shows stays one account.** `account/*` and other app-wide notifications come only from
  the face account; thread notifications come from wherever the thread runs. Subagent threads
  (`thread/started`) stay bound to the app server that spawned them.
- **MCP settings fit the account.** T3 lists the MCP servers on the face account (`mcp list`) and
  sends settings for each of them with every thread (`mcp_servers.<name>...` in the `config` of
  `thread/start`, `-c` for `exec`, the app server's own `-c`). Codex refuses a config with settings
  for a server it does not define (`invalid transport in mcp_servers.<name>`), so on the way to
  another account the settings of servers that account does not have are dropped
  (`mcp_settings_dropped` in the log). Servers that only the face account's `config.toml` defines
  are found by comparing the two files. What the files do not show (a server of a project only the
  face account trusts, of a plugin, of a profile, one the account defines with another transport)
  codex tells: when an app server refuses a request over a server (`... in mcp_servers.<name>`),
  the request is sent again without that server's settings; before a direct run (`exec`...) the
  account's own `mcp list` is asked, in the run's folder and profile. A thread there runs
  without that server; add the server to that account's `config.toml` (or trust the project there)
  to have it on both.
- **The rollout is copied, not moved.** The newest copy wins. A copy that went on by itself is never
  overwritten unless its account can't serve; overwritten copies go to `state\backups\` first.
- **Broken login.** An account without a usable `auth.json` is skipped; auth errors mid-turn keep it
  out for 10 minutes. `codex login` with `CODEX_HOME` set to that folder brings it back.
- **Direct CLI too.** `exec`, `resume`, `fork`, `review` and the TUI choose an account (with the
  rollout copied over for `resume <id>`/`fork <id>`); `login`, `mcp`, `--version`, `--help` run on the
  face account. `archive <id>` and friends run where the thread lives.
- **Nested `codex`** started from inside a thread goes through the router too (`route_nested`).

Limits come from Uzalka (its `usage.json`, refreshed through its local hub when stale), from what
the app servers report live (`account/rateLimits/updated`, merged as T3 merges them), and, for
accounts Uzalka can't help with, from asking `codex app-server` directly (`account/rateLimits/read`).

## Setup

Windows only (it uses Job Objects to keep child processes in check).

```powershell
cargo build --release
mkdir bin
copy target\release\codex-router.exe bin\codex.exe     # the name must be codex.exe
copy router.example.json bin\router.json                # then edit it
bin\codex.exe --router-explain                          # which account it would pick and why
```

The first run writes `bin\codex.cmd` (`@"%~dp0codex.exe" %*`) so that tools that look for
`codex.cmd` on `PATH` find the router too.

Then point your app at `bin\codex.exe` instead of the Codex CLI's own one (T3 Code: the Codex
provider's binary path, with its home set to the face account's folder).

## Config: `bin\router.json`

| Key | Meaning |
|---|---|
| `codex_exe` | the real native `codex.exe` (`...\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe`), not the npm `codex.cmd` shim |
| `usage_json` | Uzalka's snapshot (`%APPDATA%\uzalka\usage.json`); Uzalka's local endpoint is found next to it |
| `accounts[]` | `name` and `config_dir` (a `CODEX_HOME` folder with its own `auth.json`). Optional `only_paths` / `exclude_paths` limit an account to some project folders |
| `face_account` | account used for `--version`, `login`, `mcp` and the app's account/limit display |
| `new_chat_min_percent` | a new thread goes only to an account with at least this much left (20) |
| `switch_below_percent` | a thread looks for another account below this (10) |
| `burn_soon_hours` | move to an account whose unused weekly quota resets within this many hours (6) |
| `leave_with_tasks_below_percent` | below this, leave even with commands running (2) |
| `fresh_minutes` / `max_snapshot_age_minutes` | how old limit data may be before it is asked again / ignored |
| `route_nested` | route `codex` started from inside a thread (`PATH` gets `bin\` first, `CODEX_ROUTER_HOME` marks it) |

`%VAR%` in paths is expanded. The router reads the config on every start, so edits apply to the next
start without rebuilding. `state\force-account.txt` with an account name pins every choice to it.

## Files

Next to the exe: `router.json` and `state\`:

- `router.log`: every decision with the scores behind it, moves, failovers, backend starts and exits;
- `live\<account>.json`: limits the app servers reported, and refusals/auth blocks;
- `usage\<account>.json`: the last full reading from codex itself;
- `sessions.json`: which account holds which thread, and where its rollout is in each account;
- `backups\`: rollout copies overwritten by a move.

## Tests

```powershell
cargo test --release                                  # unit tests
cargo build --release --example fake_codex
node e2e/drive.mjs [scenario ...]                     # end to end against a fake codex.exe, no quota spent
```

The scenarios: `--router-explain`/`--version`, new thread by expiry and minimum, hot migration
between turns, usage-limit failover (the 15 s promise before `turn/completed`), approval ids from
two app servers, `exec resume <id>` copying the rollout to another account, and MCP settings of
servers only the face account has: one its `config.toml` shows and one only codex knows about (the
fake refuses settings and lists its servers the way codex does).
