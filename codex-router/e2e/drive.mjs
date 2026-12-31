// End-to-end runs of the router against examples/fake_codex.exe: no quota is spent.
// Usage: node e2e/drive.mjs [scenario ...]   (cargo build --release --example fake_codex first)
// Each scenario gets its own folder under %TEMP%\cfake\<name>: a copy of the router in bin\, two fake
// accounts a and b (a is the face), and Uzalka's usage.json in uz\ (its hub off).
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("../target/release", import.meta.url));
const ROUTER = path.join(ROOT, "codex-router.exe");
const FAKE = path.join(ROOT, "examples", "fake_codex.exe");
const DAY_S = 86400;
const nowS = () => Math.floor(Date.now() / 1000);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Uzalka's entry of one codex account: `used` % of the weekly window, reset in `days`.
const entry = (dir, name, used, days) => ({
  kind: "codex",
  name: `Codex (${name})`,
  path: dir,
  account_key: `codex:acct-${name}/user-${name}`,
  updated_ms: Date.now(),
  plan: "Pro",
  windows: [{ label: "Weekly", percent: used, kind: null, resets_at: nowS() + Math.round(days * DAY_S) }],
  error: null,
});
// The same numbers as codex reports them (`account/rateLimits/read`).
const limits = (used, days) => ({ limitId: "codex", primary: { usedPercent: used, windowDurationMins: 10080, resetsAt: nowS() + Math.round(days * DAY_S) }, secondary: null, planType: "pro" });

function setup(name, quota) {
  const dir = path.join(os.tmpdir(), "cfake", name);
  fs.rmSync(dir, { recursive: true, force: true });
  for (const d of ["bin", "a", "b", "uz", "work"]) fs.mkdirSync(path.join(dir, d), { recursive: true });
  fs.copyFileSync(ROUTER, path.join(dir, "bin", "codex.exe"));
  const acc = (n) => path.join(dir, n);
  fs.writeFileSync(path.join(dir, "bin", "router.json"), JSON.stringify({
    codex_exe: FAKE,
    usage_json: path.join(dir, "uz", "usage.json"),
    face_account: "a",
    accounts: [{ name: "a", config_dir: acc("a") }, { name: "b", config_dir: acc("b") }],
  }, null, 2));
  fs.writeFileSync(path.join(dir, "uz", "config.json"), JSON.stringify({ hub: { enabled: false } }));
  for (const n of ["a", "b"]) fs.writeFileSync(path.join(acc(n), "auth.json"), JSON.stringify({ auth_mode: "chatgpt", OPENAI_API_KEY: null, tokens: { access_token: "x", refresh_token: "y" } }));
  const s = { dir, exe: path.join(dir, "bin", "codex.exe"), acc };
  s.quota = (q) => {
    fs.writeFileSync(path.join(dir, "uz", "usage.json"), JSON.stringify({ updated_ms: Date.now(), accounts: Object.entries(q).map(([n, [used, days]]) => entry(acc(n), n, used, days)) }));
    for (const [n, [used, days]] of Object.entries(q)) fake(s, n, { rate_limits: limits(used, days) });
  };
  for (const n of ["a", "b"]) fs.writeFileSync(path.join(acc(n), "fake.json"), JSON.stringify({ name: n, turn: "ok" }));
  s.quota(quota);
  return s;
}

function fake(s, n, change) {
  const p = path.join(s.acc(n), "fake.json");
  fs.writeFileSync(p, JSON.stringify({ ...JSON.parse(fs.readFileSync(p, "utf8")), ...change }));
}
const fakeLog = (s, n) => {
  try {
    return fs.readFileSync(path.join(s.acc(n), "fake.log"), "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
  } catch {
    return [];
  }
};
const got = (s, n, method, thread) => fakeLog(s, n).filter((l) => l.got?.method === method && (!thread || l.got.params?.threadId === thread));
const routerLog = (s) => fs.readFileSync(path.join(s.dir, "bin", "state", "router.log"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
const findRollout = (dir, id) => {
  if (!fs.existsSync(dir)) return null;
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) {
      const f = findRollout(p, id);
      if (f) return f;
    } else if (e.name.endsWith(`-${id}.jsonl`)) return p;
  }
  return null;
};
const rolloutOn = (s, n, id) => findRollout(path.join(s.acc(n), "sessions"), id);

// T3's side of `codex app-server`: requests, every message seen, waits.
function appServer(s, options = []) {
  const child = spawn(s.exe, ["app-server", ...options], { cwd: path.join(s.dir, "work"), stdio: ["pipe", "pipe", "pipe"] });
  const seen = [];
  const waiters = [];
  let next = 1;
  let stderr = "";
  child.stderr.on("data", (d) => (stderr += d));
  readline.createInterface({ input: child.stdout }).on("line", (line) => {
    const m = JSON.parse(line);
    seen.push(m);
    for (const w of [...waiters]) if (w.test(m)) waiters.splice(waiters.indexOf(w), 1) && w.resolve(m);
  });
  const send = (m) => child.stdin.write(JSON.stringify(m) + "\n");
  const waitFor = (test, ms = 20000, what = "a message") => {
    const old = seen.find(test);
    if (old) return Promise.resolve(old);
    return new Promise((resolve, reject) => {
      const w = { test, resolve };
      waiters.push(w);
      setTimeout(() => reject(new Error(`timeout waiting for ${what}; stderr: ${stderr.slice(-500)}`)), ms);
    });
  };
  const request = async (method, params) => {
    const id = next++;
    send({ id, method, params });
    const m = await waitFor((x) => x.id === id && !x.method, 30000, `${method} answer`);
    if (m.error) throw new Error(`${method}: ${m.error.message}`);
    return m.result;
  };
  const turn = async (threadId, text) => {
    const r = await request("turn/start", { threadId, input: [{ type: "text", text }] });
    return waitFor((m) => m.method === "turn/completed" && m.params.turn.id === r.turn.id, 20000, "turn/completed");
  };
  const close = () =>
    new Promise((resolve) => {
      child.on("exit", resolve);
      child.stdin.end();
      setTimeout(() => child.kill(), 10000);
    });
  return { send, request, waitFor, turn, seen, close, init: () => request("initialize", { clientInfo: { name: "drive", title: null, version: "0" } }).then((r) => (send({ method: "initialized" }), r)) };
}

const cli = (s, args) => {
  try {
    return { code: 0, out: execFileSync(s.exe, args, { cwd: path.join(s.dir, "work"), encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }) };
  } catch (e) {
    return { code: e.status, out: `${e.stdout}${e.stderr}` };
  }
};

const SCENARIOS = {
  // `--router-explain` prints the choice without starting codex; `--version` and `app-server --help` run on the face.
  async explain_and_version(s, check) {
    const ex = JSON.parse(cli(s, ["--router-explain"]).out);
    check("explain lists both accounts", ex.accounts.map((a) => a.account).join() === "a,b", ex.accounts.map((a) => a.account));
    check("explain: weekly reset sooner wins (b)", ex.chosen === "b", ex);
    check("explain: left_percent read from Uzalka", ex.accounts[0].left_percent === 70 && ex.accounts[1].left_percent === 60, ex.accounts.map((a) => a.left_percent));
    check("--version runs on the face (a)", /0\.0\.0-fake \(a\)/.test(cli(s, ["--version"]).out));
    check("app-server --help runs on the face", /fake a/.test(cli(s, ["app-server", "--help"]).out));
  },

  // thread/start: the weekly reset that comes first, but only with at least new_chat_min_percent left.
  async start_expiry_first(s, check) {
    const t = appServer(s);
    await t.init();
    const one = await t.request("thread/start", { cwd: path.join(s.dir, "work") });
    check("new thread goes to b (resets in 2 d, a in 5 d)", !!rolloutOn(s, "b", one.thread.id) && got(s, "a", "thread/start").length === 0);
    s.quota({ a: [30, 5], b: [85, 2] });
    const two = await t.request("thread/start", { cwd: path.join(s.dir, "work") });
    check("b with 15% left is below the 20% minimum: a", !!rolloutOn(s, "a", two.thread.id));
    const done = await t.turn(two.thread.id, "hi");
    check("its turn runs on a", done.params.turn.status === "completed" && got(s, "a", "turn/start", two.thread.id).length === 1);
    check("account/read goes to the face", (await t.request("account/read", {})).account.email === "a@example.com");
    await t.close();
  },

  // Between turns a thread whose account runs dry moves: unsubscribe on a, copy the rollout, resume on b.
  async hot_migration(s, check) {
    s.quota({ a: [30, 1], b: [30, 5] });
    const t = appServer(s);
    await t.init();
    const { thread } = await t.request("thread/start", { cwd: path.join(s.dir, "work"), model: "gpt-fake" });
    check("thread starts on a", !!rolloutOn(s, "a", thread.id));
    await t.turn(thread.id, "first");
    s.quota({ a: [95, 1], b: [30, 5] });
    const done = await t.turn(thread.id, "second");
    check("second turn completes", done.params.turn.status === "completed");
    check("a unsubscribed the thread", got(s, "a", "thread/unsubscribe", thread.id).length === 1);
    check("b resumed it with T3's settings", got(s, "b", "thread/resume", thread.id).some((l) => l.got.params.model === "gpt-fake"));
    check("the turn ran on b", got(s, "b", "turn/start", thread.id).length === 1 && got(s, "a", "turn/start", thread.id).length === 1);
    const copied = rolloutOn(s, "b", thread.id);
    check("b's rollout starts with a's history", copied && fs.readFileSync(copied, "utf8").includes('"by":"a"'));
    check("router logged the move", routerLog(s).some((l) => l.event === "thread_moved" && l.from === "a" && l.to === "b"));
    await t.close();
  },

  // A usage limit mid-turn: T3 hears "resets in 15 s" before turn/completed, its "Continue" moves the thread.
  async usage_limit_failover(s, check) {
    s.quota({ a: [30, 1], b: [30, 5] });
    const t = appServer(s);
    await t.init();
    const { thread } = await t.request("thread/start", { cwd: path.join(s.dir, "work") });
    fake(s, "a", { turn: "usage_limit" });
    const failed = await t.turn(thread.id, "work");
    check("turn failed with usageLimitExceeded", failed.params.turn.status === "failed" && failed.params.turn.error.codexErrorInfo === "usageLimitExceeded");
    const iDone = t.seen.indexOf(failed);
    const promise = t.seen.findLastIndex((m, i) => i < iDone && m.method === "account/rateLimits/updated");
    const rl = t.seen[promise]?.params.rateLimits;
    check("a 100% rate-limit update came before turn/completed", promise >= 0 && rl.primary.usedPercent === 100, rl);
    check("its reset is ~15 s away", rl && Math.abs(rl.primary.resetsAt - nowS() - 15) <= 3, rl && rl.primary.resetsAt - nowS());
    check("router logged the failover", routerLog(s).some((l) => l.event === "limit_failover" && l.to === "b"));
    const again = await t.turn(thread.id, "Continue where you left off.");
    check("the next turn completes on b", again.params.turn.status === "completed" && got(s, "b", "turn/start", thread.id).length === 1);
    await t.close();
  },

  // Both backends ask approval under their own id 0: T3 sees two ids, each answer reaches its own backend.
  async approval_remap(s, check) {
    s.quota({ a: [30, 1], b: [30, 5] });
    const t = appServer(s);
    await t.init();
    const one = (await t.request("thread/start", { cwd: path.join(s.dir, "work") })).thread.id;
    s.quota({ a: [30, 5], b: [30, 2] });
    const two = (await t.request("thread/start", { cwd: path.join(s.dir, "work") })).thread.id;
    check("threads on a and b", !!rolloutOn(s, "a", one) && !!rolloutOn(s, "b", two));
    fake(s, "a", { turn: "approval" });
    fake(s, "b", { turn: "approval" });
    await t.request("turn/start", { threadId: one, input: [] });
    await t.request("turn/start", { threadId: two, input: [] });
    const asks = await Promise.all([one, two].map((id) => t.waitFor((m) => m.method === "item/commandExecution/requestApproval" && m.params.threadId === id, 20000, "approval")));
    check("two distinct proxy ids from 1e9", asks[0].id !== asks[1].id && asks.every((a) => a.id >= 1e9), asks.map((a) => a.id));
    t.send({ id: asks[1].id, result: { decision: "decline" } });
    t.send({ id: asks[0].id, result: { decision: "accept" } });
    const done = await Promise.all([one, two].map((id) => t.waitFor((m) => m.method === "turn/completed" && m.params.threadId === id, 20000, "turn/completed")));
    const text = (id) => t.seen.find((m) => m.method === "item/completed" && m.params.threadId === id)?.params.item.text;
    check("a got accept, b got decline", text(one) === 'approval: "accept"' && text(two) === 'approval: "decline"', [text(one), text(two)]);
    const resolved = t.seen.filter((m) => m.method === "serverRequest/resolved").map((m) => m.params.requestId).sort();
    check("serverRequest/resolved carries proxy ids", JSON.stringify(resolved) === JSON.stringify(asks.map((a) => a.id).sort()), resolved);
    check("both turns completed", done.every((d) => d.params.turn.status === "completed"));
    await t.close();
  },

  // Direct CLI: `exec` starts where the reset is sooner; `exec resume <id>` after it ran dry copies the rollout over.
  async cli_resume_migration(s, check) {
    s.quota({ a: [30, 1], b: [30, 5] });
    const first = cli(s, ["exec", "hello"]);
    const id = /thread (\S+) on a/.exec(first.out)?.[1];
    check("exec ran on a", !!id, first.out);
    s.quota({ a: [95, 1], b: [30, 5] });
    const second = cli(s, ["exec", "resume", id, "more"]);
    check("resume ran on b", second.code === 0 && second.out.includes(`resumed ${id} on b`), second.out);
    const copy = rolloutOn(s, "b", id);
    const original = fs.readFileSync(rolloutOn(s, "a", id), "utf8");
    check("b's copy starts with a's rollout", copy && fs.readFileSync(copy, "utf8").startsWith(original));
    const index = JSON.parse(fs.readFileSync(path.join(s.dir, "bin", "state", "sessions.json"), "utf8"));
    check("sessions.json says b holds it now", index[id]?.account === "b", index[id]);
  },

  // T3 sends settings for every MCP server of the face account (a). b has no `only_a` and, like codex,
  // refuses a config that names it: on the way to b those settings stay behind, on a they are whole.
  // T3 lists the MCP servers on the face account and sends settings for each of them with every
  // thread. `only_a` is in a's config.toml alone: the router knows from the files. `proj` is in
  // neither file (a project only a trusts): only codex knows, by refusing or by `mcp list`.
  async mcp_settings(s, check) {
    fs.writeFileSync(path.join(s.acc("a"), "config.toml"), '[mcp_servers.shared]\ncommand = "x"\n\n[mcp_servers.only_a]\ncommand = "y"\n');
    fs.writeFileSync(path.join(s.acc("b"), "config.toml"), '[mcp_servers.shared]\ncommand = "x"\n');
    fake(s, "a", { mcp_servers: ["shared", "only_a", "proj"] });
    fake(s, "b", { mcp_servers: ["shared"] });
    const ONLY_A = "mcp_servers.only_a.env.T3CODE_THREAD_ID";
    const PROJ = "mcp_servers.proj.env.T3CODE_THREAD_ID";
    const SHARED = "mcp_servers.shared.env.T3CODE_THREAD_ID";
    const config = { model_reasoning_effort: "low", [SHARED]: "t", [ONLY_A]: "t", [PROJ]: "t", "mcp_servers.t3-code": { url: "http://127.0.0.1:1/mcp" } };
    const cwd = path.join(s.dir, "work");
    const whole = (c) => !!c && c[ONLY_A] === "t" && c[PROJ] === "t" && c[SHARED] === "t";
    const cut = (c) => !!c && !(ONLY_A in c) && !(PROJ in c) && c[SHARED] === "t" && c["mcp_servers.t3-code"]?.url === "http://127.0.0.1:1/mcp" && c.model_reasoning_effort === "low";
    const dropped = (method, servers, refused) => routerLog(s).some((l) => l.event === "mcp_settings_dropped" && l.account === "b" && l.method === method && l.servers.join() === servers && !!l.refused_by_codex === refused);

    // The app server's own options carry such settings too: b's must start without them.
    const t = appServer(s, ["-c", "mcp_servers.only_a.enabled=false", "-c", "thread_unload_delay_secs=0"]);
    await t.init();
    const one = await t.request("thread/start", { cwd, config });
    check("a new thread starts on b", !!rolloutOn(s, "b", one.thread.id));
    const starts = got(s, "b", "thread/start");
    check("b was asked without only_a, refused proj, and was asked again without it", starts.length === 2 && !(ONLY_A in starts[0].got.params.config) && PROJ in starts[0].got.params.config && cut(starts[1].got.params.config), starts.map((l) => l.got.params.config));
    check("router logged what it dropped and why", dropped("thread/start", "only_a", false) && dropped("thread/start", "proj", true), routerLog(s).filter((l) => l.event === "mcp_settings_dropped"));
    check("b's app server started without only_a in its options", routerLog(s).some((l) => l.event === "backend_started" && l.account === "b" && l.mcp_settings_dropped?.join() === "only_a"));

    s.quota({ a: [30, 1], b: [30, 5] });
    const two = await t.request("thread/start", { cwd, config });
    check("a thread on the face gets every setting", !!rolloutOn(s, "a", two.thread.id) && whole(got(s, "a", "thread/start")[0]?.got.params.config));
    await t.turn(two.thread.id, "first");
    s.quota({ a: [95, 1], b: [30, 5] });
    const moved = await t.turn(two.thread.id, "second");
    const resumes = got(s, "b", "thread/resume", two.thread.id);
    check("it moves to b, resumed there without only_a and, after a refusal, without proj", moved.params.turn.status === "completed" && got(s, "b", "turn/start", two.thread.id).length === 1 && resumes.length === 2 && cut(resumes[1].got.params.config) && dropped("thread/resume", "proj", true),
      resumes.map((l) => l.got.params));
    s.quota({ a: [30, 1], b: [95, 5] });
    const back = await t.turn(two.thread.id, "third");
    check("back on a it is resumed with every setting again", back.params.turn.status === "completed" && whole(got(s, "a", "thread/resume", two.thread.id).at(-1)?.got.params.config),
      got(s, "a", "thread/resume", two.thread.id).at(-1)?.got.params);
    await t.close();

    s.quota({ a: [30, 5], b: [40, 2] });
    const table = ["shared", "only_a", "proj"].map((n) => `"${n}"={enabled=false}`).join(",");
    const settings = ["--config", `mcp_servers={${table}}`, "--config", "mcp_servers.shared.enabled=false", "--config", "mcp_servers.only_a.enabled=false", "--config", "mcp_servers.proj.enabled=false"];
    const run = cli(s, ["exec", "-c", 'model="m"', ...settings, "hello"]);
    check("exec with T3's settings runs on b", run.code === 0 && / on b/.test(run.out), run.out);
    const args = fakeLog(s, "b").findLast((l) => l.cli === "exec")?.args;
    check("its command line has shared and neither only_a nor proj", !!args && !/only_a|proj/.test(args.join(" ")) && args.includes("mcp_servers.shared.enabled=false"), args);
    check("b was asked for its servers with the other options only", fakeLog(s, "b").findLast((l) => l.cli === "mcp list")?.args.join(" ") === '-c model="m" mcp list --json', fakeLog(s, "b").filter((l) => l.cli === "mcp list"));
    check("router logged it for exec too", routerLog(s).some((l) => l.event === "start" && l.chosen === "b" && l.mcp_settings_dropped?.join() === "only_a,proj"), routerLog(s).filter((l) => l.event === "start").at(-1)?.mcp_settings_dropped);
    const asked = fakeLog(s, "b").filter((l) => l.cli === "mcp list").length;
    const known = cli(s, ["exec", "--config", "mcp_servers.shared.enabled=false", "--config", "mcp_servers.only_a.enabled=false", "hello"]);
    check("servers the files explain need no asking", known.code === 0 && / on b/.test(known.out) && fakeLog(s, "b").filter((l) => l.cli === "mcp list").length === asked, known.out);
    s.quota({ a: [30, 1], b: [30, 5] });
    const face = cli(s, ["exec", ...settings, "hello"]);
    check("on the face the command line is untouched", face.code === 0 && fakeLog(s, "a").findLast((l) => l.cli === "exec")?.args.join(" ") === ["exec", ...settings, "hello"].join(" "), face.out);
  },
};

const names = process.argv.slice(2).length ? process.argv.slice(2) : Object.keys(SCENARIOS);
let failed = 0;
for (const name of names) {
  const s = setup(name, { a: [30, 5], b: [40, 2] });
  const results = [];
  const check = (what, ok, detail) => results.push({ what, ok: !!ok, detail });
  const t0 = Date.now();
  try {
    await SCENARIOS[name](s, check);
  } catch (e) {
    results.push({ what: "ran without error", ok: false, detail: String(e?.stack ?? e) });
  }
  const bad = results.filter((r) => !r.ok);
  failed += bad.length;
  console.log(`${bad.length ? "FAIL" : "ok  "} ${name} (${results.length - bad.length}/${results.length}, ${((Date.now() - t0) / 1000).toFixed(1)} s)`);
  for (const r of bad) console.log(`     x ${r.what}${r.detail === undefined ? "" : `: ${JSON.stringify(r.detail).slice(0, 600)}`}`);
}
await sleep(100);
process.exit(failed ? 1 : 0);
