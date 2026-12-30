#!/usr/bin/env node
// Opens every main screen of the unchanged web app on the Rust server, in the
// built desktop app and in a headless browser, on a test profile with the fake
// agent. Saves a dark-theme picture of each and lists the screens that show an
// error, and the methods the server was asked for and does not answer. Walk the
// Node server the same way (`--server node`), then give that report to the Rust
// walk (`--against`) to list what each screen says differently, which catches a
// wrong empty or "unavailable" state that shows no error.
//
//   vp run build:desktop
//   node scripts/rust-compare/walk-screens.ts --work-dir <new folder> \
//     --rust-bin <ocean-server.exe> --shots <folder> [--surface desktop|web] \
//     [--server rust|node] [--against <report.json of the Node walk>]
//
// Windows only. The desktop surface opens a window.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

import { fakeAgentSettings } from "./decoy.ts";
import { testProfile } from "./desktop-server.ts";
import { assertFakeAgents, guardEnvironment } from "./fake-agents.ts";

const args = process.argv.slice(2);
const flag = (name: string) => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
const workDir = flag("--work-dir");
const rustBin = flag("--rust-bin");
const shotsDir = flag("--shots");
if (!workDir || !rustBin || !shotsDir) throw new Error("Pass --work-dir, --rust-bin and --shots");
const desktop = NodePath.resolve("apps", "desktop");
const surface = flag("--surface") ?? "web";
const program = flag("--server") ?? "rust";
const against = flag("--against");
const label = `${surface}-${program}`;

const run = NodePath.resolve(workDir, `walk-${label}-${process.pid}-${Date.now()}`);
const shots = NodePath.resolve(shotsDir);
const home = NodePath.join(run, "ocean");
// The desktop app keeps its server's data here. A server started on its own
// makes its folder itself, and refuses one it did not.
const userdata =
  surface === "desktop" || program === "node"
    ? NodePath.join(home, "userdata")
    : NodePath.join(run, "state");
const project = NodePath.join(run, "harbor");
NodeFS.mkdirSync(run, { recursive: true });
// As a folder under a user profile, whatever drive the test runs on.
NodeChildProcess.execFileSync(
  "icacls",
  [
    run,
    "/inheritance:r",
    "/grant",
    `${process.env.USERNAME}:(OI)(CI)F`,
    "/grant",
    "*S-1-5-18:(OI)(CI)F",
    "/grant",
    "*S-1-5-32-544:(OI)(CI)F",
  ],
  { stdio: "ignore" },
);
for (const folder of [shots, project]) NodeFS.mkdirSync(folder, { recursive: true });
const settings = fakeAgentSettings(run);
if (surface === "desktop") {
  NodeFS.mkdirSync(userdata, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(userdata, "settings.json"), settings);
  NodeFS.writeFileSync(NodePath.join(userdata, "cli-command-first-launch"), "");
}
const { env, profile } = testProfile(run);

// A repository with a change waiting, so the diff and file panels have content.
NodeFS.writeFileSync(
  NodePath.join(profile, ".gitconfig"),
  "[user]\n\tname = Walk\n\temail = walk@example.invalid\n[init]\n\tdefaultBranch = main\n",
);
const git = (...gitArgs: string[]) =>
  NodeChildProcess.execFileSync("git", gitArgs, { cwd: project, env, stdio: "ignore" });
NodeFS.writeFileSync(NodePath.join(project, "README.md"), "# Harbor\n\nA made-up project.\n");
git("init");
git("add", "-A");
git("commit", "-m", "Start the harbor");
NodeFS.writeFileSync(
  NodePath.join(project, "README.md"),
  "# Harbor\n\nA made-up project.\n\nOne more line.\n",
);

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

/** Processes this run started, ended by their own ids when it finishes. */
const started: NodeChildProcess.ChildProcess[] = [];
let serverOutput = "";

async function windowOf(debugging: number, matches: (url: string) => boolean) {
  const deadline = Date.now() + 180_000;
  for (;;) {
    try {
      const targets = (await (
        await fetch(`http://127.0.0.1:${debugging}/json/list`)
      ).json()) as Array<{ type: string; url: string; webSocketDebuggerUrl: string }>;
      const found = targets.find((one) => one.type === "page" && matches(one.url));
      if (found) return found.webSocketDebuggerUrl;
    } catch {
      // Not listening yet.
    }
    if (Date.now() > deadline) throw new Error("no window appeared");
    await sleep(250);
  }
}

const serve = (port: number) => {
  const local = ["--host", "127.0.0.1", "--port", String(port)];
  const server = NodeChildProcess.spawn(
    program === "node" ? process.execPath : NodePath.resolve(rustBin!),
    program === "node"
      ? [
          NodePath.resolve("apps", "server", "dist", "bin.mjs"),
          "--mode",
          "web",
          "--base-dir",
          home,
          "--no-browser",
          ...local,
        ]
      : ["--web-dir", NodePath.resolve("apps", "web", "dist"), "--state-dir", userdata, ...local],
    {
      cwd: run,
      env: guardEnvironment<NodeJS.ProcessEnv>(run, {
        ...env,
        OCEAN_AUTO_BOOTSTRAP_PROJECT_FROM_CWD: "false",
      }),
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  started.push(server);
  server.stdout.on("data", (chunk) => (serverOutput += String(chunk)));
  server.stderr.on("data", (chunk) => (serverOutput += String(chunk)));
  return server;
};
const pairing = async (server: NodeChildProcess.ChildProcess) => {
  const limit = Date.now() + 120_000;
  for (;;) {
    const token = /pair#token=([A-Za-z0-9_-]+)/.exec(serverOutput)?.[1];
    if (token) return token;
    if (server.exitCode !== null || Date.now() > limit) {
      throw new Error(`the server did not start:\n${serverOutput.slice(-2000)}`);
    }
    await sleep(100);
  }
};

async function open(): Promise<string> {
  if (surface === "web") {
    // The first start makes the folder, which then takes the fake agent.
    const first = serve(await freePort());
    await pairing(first);
    const gone = new Promise((resolve) => first.once("exit", resolve));
    first.kill();
    await gone;
    serverOutput = "";
    NodeFS.writeFileSync(NodePath.join(userdata, "settings.json"), settings);
  }
  assertFakeAgents(run, NodePath.join(userdata, "settings.json"));
  const debugging = await freePort();
  const port = await freePort();
  if (surface === "desktop") {
    const appEnv: NodeJS.ProcessEnv = guardEnvironment<NodeJS.ProcessEnv>(run, {
      ...env,
      OCEAN_HOME: home,
      OCEAN_PORT: String(port),
      OCEAN_SERVER_PROGRAM: program,
      OCEAN_RUST_SERVER_PATH: NodePath.resolve(rustBin!),
      OCEAN_DISABLE_AUTO_UPDATE: "1",
      OCEAN_DESKTOP_NO_SYSTEM_CHANGES: "1",
      OCEAN_TELEMETRY_ENABLED: "false",
    });
    delete appEnv.ELECTRON_RUN_AS_NODE;
    const electron = NodeModule.createRequire(NodePath.join(desktop, "package.json"))(
      "electron",
    ) as string;
    const child = NodeChildProcess.spawn(
      electron,
      [
        "dist-electron/main.cjs",
        `--user-data-dir=${NodePath.join(run, "electron-user-data")}`,
        `--remote-debugging-port=${debugging}`,
      ],
      { cwd: desktop, env: appEnv, stdio: ["ignore", "pipe", "pipe"] },
    );
    started.push(child);
    child.stdout.on("data", (chunk) => (serverOutput += String(chunk)));
    child.stderr.on("data", (chunk) => (serverOutput += String(chunk)));
    return windowOf(debugging, (url) => /^ocean(-dev)?:\/\/app/.test(url));
  }
  const token = await pairing(serve(port));
  const edge = NodePath.join(
    process.env["ProgramFiles(x86)"] ?? "C:\\Program Files (x86)",
    "Microsoft",
    "Edge",
    "Application",
    "msedge.exe",
  );
  const browser = NodeChildProcess.spawn(
    edge,
    [
      "--headless=new",
      "--no-first-run",
      "--window-size=1440,900",
      `--user-data-dir=${NodePath.join(run, "browser")}`,
      `--remote-debugging-port=${debugging}`,
      `http://127.0.0.1:${port}/pair#token=${token}`,
    ],
    { stdio: "ignore" },
  );
  started.push(browser);
  return windowOf(debugging, (url) => url.startsWith("http://127.0.0.1"));
}

const socket = new WebSocket(await open());
await new Promise((resolve, reject) => {
  socket.onopen = resolve;
  socket.onerror = reject;
});
let nextId = 0;
const waiting = new Map<number, (message: Record<string, any>) => void>();
let consoleErrors: string[] = [];
socket.onmessage = (event) => {
  const message = JSON.parse(String(event.data));
  if (message.method === "Runtime.consoleAPICalled" && message.params.type === "error") {
    consoleErrors.push(
      message.params.args
        .map((one: any) => one.value ?? one.description ?? "")
        .join(" ")
        .slice(0, 300),
    );
  }
  if (message.method === "Runtime.exceptionThrown") {
    consoleErrors.push(
      String(message.params.exceptionDetails.exception?.description).slice(0, 300),
    );
  }
  waiting.get(message.id)?.(message);
  waiting.delete(message.id);
};
const send = (method: string, params: object = {}) =>
  new Promise<any>((resolve, reject) => {
    const id = ++nextId;
    const late = setTimeout(() => reject(new Error(`no answer to ${method}`)), 30_000);
    waiting.set(id, (message) => {
      clearTimeout(late);
      if (message.error) reject(new Error(message.error.message));
      else resolve(message.result);
    });
    socket.send(JSON.stringify({ id, method, params }));
  });
await send("Runtime.enable");
await send("Emulation.setEmulatedMedia", {
  features: [{ name: "prefers-color-scheme", value: "dark" }],
});
if (surface === "web") {
  await send("Emulation.setDeviceMetricsOverride", {
    width: 1440,
    height: 900,
    deviceScaleFactor: 1,
    mobile: false,
  });
}

const evaluate = async (expression: string) =>
  (await send("Runtime.evaluate", { expression, returnByValue: true })).result.value;
const text = () => evaluate("document.body.innerText") as Promise<string>;
const until = async (what: string, done: (body: string) => boolean, seconds = 60) => {
  const limit = Date.now() + seconds * 1000;
  while (!done(await text())) {
    if (Date.now() > limit) {
      throw new Error(`the window never showed ${what}: ${(await text()).slice(0, 400)}`);
    }
    await sleep(200);
  }
};
const press = async (key: string, keyCode: number, modifiers = 0) => {
  const event = { key, code: key.length === 1 ? `Key${key.toUpperCase()}` : key, modifiers };
  await send("Input.dispatchKeyEvent", {
    type: "rawKeyDown",
    windowsVirtualKeyCode: keyCode,
    ...event,
  });
  if (key === "Enter") await send("Input.dispatchKeyEvent", { type: "char", text: "\r" });
  await send("Input.dispatchKeyEvent", { type: "keyUp", windowsVirtualKeyCode: keyCode, ...event });
};
const clickText = (label: string) =>
  evaluate(
    `(() => { const all = [...document.querySelectorAll("button,[role=option],a,div,span")]; const one = all.find((e) => e.textContent.trim() === ${JSON.stringify(label)} && (e.childElementCount === 0 || e.tagName === "BUTTON")) ?? all.find((e) => e.getAttribute("aria-label") === ${JSON.stringify(label)}); one?.click(); return !!one; })()`,
  );

const troubled =
  /something went wrong|unexpected error|couldn[’']t (load|read|open|save|fetch|list|check|connect)|could not|failed to|unable to|cannot do this yet|not supported|invalid request|unavailable|update this environment/i;
const screens: Array<{
  name: string;
  errors: string[];
  console: string[];
  empty: boolean;
  says: string[];
}> = [];
/** A screen's lines, without what differs between two runs of the same server. */
const saying = (body: string) =>
  body
    .replaceAll(run, "<run>")
    .replaceAll(run.replaceAll("\\", "/"), "<run>")
    .split("\n")
    .map((line) =>
      line
        .trim()
        .replace(/\b\d{1,2}:\d{2}(:\d{2})?( ?[AP]M)?\b/g, "<time>")
        .replace(/\b\d+(\.\d+)? ?(ms|s|m|h|d|KB|MB|GB)( ago)?\b/g, "<amount>")
        .replace(/\b[0-9a-f]{7,40}\b/g, "<id>"),
    )
    .filter((line) => line !== "");
const capture = async (name: string) => {
  await sleep(2_500);
  const body = await text();
  const lines = body
    .split("\n")
    .filter((line) => troubled.test(line))
    .map((line) => line.slice(0, 200));
  const reply = await send("Page.captureScreenshot", { format: "png" });
  NodeFS.writeFileSync(
    NodePath.join(shots, `milestone3-${label}-${name}.png`),
    Buffer.from(reply.data, "base64"),
  );
  screens.push({
    name,
    errors: [...new Set(lines)],
    console: [...new Set(consoleErrors)],
    empty: body.trim().length < 40,
    says: saying(body),
  });
  consoleErrors = [];
  console.log(`${name}: ${lines.length} error line(s)`);
};

/** Follows the app's own router, which the desktop keeps in the URL's hash. */
const go = (path: string) =>
  evaluate(
    `location.hash.startsWith("#/") ? (location.hash = ${JSON.stringify(path)}) : (history.pushState({}, "", ${JSON.stringify(path)}), dispatchEvent(new PopStateEvent("popstate")))`,
  );

try {
  await until("the first screen", (body) => /Start|Add project|No projects/.test(body), 120);
  await capture("01-first-run");
  // The usage check would read the agents' sign-ins.
  await evaluate(
    `(() => { const box = document.querySelector("[role=checkbox]"); if (box?.getAttribute("aria-checked") === "true") box.click(); })()`,
  );
  if (await clickText("Start")) await sleep(1_500);
  await until("an empty app", (body) => /Add project/.test(body));
  await capture("02-empty");
  await clickText("Add project");
  await until("the project sources", (body) => body.includes("Local folder"));
  await capture("03-add-project");
  await clickText("Local folder");
  await until("the folder list", (body) => body.includes("Directories"));
  await press("a", 65, 2);
  await send("Input.insertText", { text: project });
  await sleep(1_500);
  await press("Enter", 13);
  await until("the project", (body) => body.includes("What should we build in"));
  await capture("04-new-thread");
  await evaluate("document.querySelector('[contenteditable=true]').focus()");
  await send("Input.insertText", { text: "Say hello to the harbor project." });
  await sleep(500);
  await press("Enter", 13);
  await until("the answer", (body) => body.includes("fixture simple ok"));
  await capture("05-chat");
  await press("d", 68, 2);
  await capture("06-diff-panel");
  await press("d", 68, 2);
  await press("j", 74, 2);
  await capture("07-terminal");
  await press("j", 74, 2);
  await press("b", 66, 3);
  await capture("08-right-panel");
  // The panel opens on the diff; the files are another surface to add.
  await clickText("Add panel surface");
  await sleep(500);
  // A menu item holds its icon and shortcut too, so it is found by how it starts.
  const offered = await evaluate(
    `(() => { const one = [...document.querySelectorAll("[role=menuitem]")].find((e) => e.textContent.trim().startsWith("Files")); one?.click(); return !!one; })()`,
  );
  if (offered) await capture("09-files");
  else console.log("FAIL the right panel offers no Files");
  await press("b", 66, 3);
  await press("k", 75, 2);
  await capture("10-command-palette");
  await press("Escape", 27);
  const routes = [
    ...[
      "general",
      "appearance",
      "chat",
      "threads",
      "providers",
      "projects",
      "source-control",
      "worktrees",
      "keybindings",
      "integrations",
      "connections",
      "access",
      "tools",
      "voice",
      "diffs",
      "browser",
      "devices",
      "scheduled-tasks",
      "secrets",
      "storage",
      "diagnostics",
      "maintenance",
      "archived",
      "labs",
      "beta",
      "snap-shot",
      "about",
    ].map((name) => [`settings-${name}`, `/settings/${name}`]),
    ["pull-requests", "/pull-requests"],
    ["issues", "/issues"],
    ["usage", "/usage"],
    ["workflows", "/workflows"],
  ];
  let number = 11;
  for (const [name, path] of routes) {
    await go(path!);
    await capture(`${number++}-${name}`);
  }
  // Workflows are off until Labs turns them on.
  await go("/settings/labs");
  await sleep(1_500);
  await evaluate(
    `(() => { let row = [...document.querySelectorAll("*")].find((e) => e.childElementCount === 0 && e.textContent.startsWith("Run multi-step workflows")); while (row && !row.querySelector("[role=switch]")) row = row.parentElement; row?.querySelector("[role=switch]")?.click(); return !!row; })()`,
  );
  await capture(`${number++}-labs-workflows-on`);
  await go("/workflows");
  await capture(`${number++}-workflows-on`);
} catch (error) {
  await capture("stopped").catch(() => {});
  console.log(`FAIL ${String(error)}`);
  process.exitCode = 1;
}

const unanswered = [
  ...new Set([...serverOutput.matchAll(/unimplemented rpc: (\S+)/g)].map((match) => match[1])),
].toSorted();
const logs = NodePath.join(userdata, "logs");
if (NodeFS.existsSync(logs)) {
  for (const name of NodeFS.readdirSync(logs, { recursive: true, encoding: "utf8" })) {
    const file = NodePath.join(logs, name);
    if (!/\.(log|ndjson)$/.test(name) || !NodeFS.statSync(file).isFile()) continue;
    for (const match of NodeFS.readFileSync(file, "utf8").matchAll(
      /unimplemented rpc: (\S+?)\\?["\s]/g,
    )) {
      if (!unanswered.includes(match[1]!)) unanswered.push(match[1]!);
    }
  }
}
if (against) {
  const node = JSON.parse(NodeFS.readFileSync(against, "utf8")) as { screens: typeof screens };
  for (const screen of screens) {
    const other = node.screens.find((one) => one.name === screen.name);
    const missing = (other?.says ?? []).filter((line) => !screen.says.includes(line));
    const extra = screen.says.filter((line) => !(other?.says ?? []).includes(line));
    if (other && missing.length + extra.length === 0) continue;
    console.log(`DIFFERS ${screen.name}${other ? "" : ": the Node walk has no such screen"}`);
    for (const line of missing) console.log(`  only Node:  ${line.slice(0, 160)}`);
    for (const line of extra) console.log(`  only Rust:  ${line.slice(0, 160)}`);
  }
  for (const other of node.screens) {
    if (!screens.some((one) => one.name === other.name)) {
      console.log(`MISSING ${other.name}: only the Node walk reached it`);
    }
  }
}
const report = NodePath.join(shots, `milestone3-${label}-report.json`);
NodeFS.writeFileSync(report, JSON.stringify({ screens, unanswered }, null, 1));
console.log(`unanswered methods: ${unanswered.join(", ") || "none seen"}`);
console.log(`report in ${report}`);
socket.close();
// Only what this run started, each with everything it started.
for (const child of started.toReversed()) {
  if (child.pid !== undefined && child.exitCode === null) {
    NodeChildProcess.spawnSync("taskkill", ["/pid", String(child.pid), "/T", "/F"]);
  }
}
process.exit(process.exitCode ?? 0);
