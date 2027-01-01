#!/usr/bin/env node
// Drives the built desktop app through a first run on a test user profile: add
// a project, chat with the fake agent, close, reopen, end the server so the
// app restarts it, chat again, close. Checks that each close leaves no process
// and, with --decoy, that another application's folder was left alone.
//
//   vp run build:desktop
//   node scripts/rust-compare/prove-desktop-app.ts --work-dir <new folder> \
//     [--program rust|node] [--rust-bin <ocean-server.exe>] [--app <packaged app.exe>] \
//     [--shots <folder>] [--decoy <name of the other folder in the profile>] \
//     [--helpers]
//
// --helpers also asks the Rust server for what it runs Node helpers for (device
// support, a preview tab, speech status) and, with --app, looks for the files
// the package must carry.
//
// Windows only. A window opens; its user data is in the test folder, so it has
// its own single-instance lock and cannot join an installed Ocean.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

import { fakeAgentSettings, watch } from "./decoy.ts";
import { testProfile } from "./desktop-server.ts";
import { assertFakeAgents, guardEnvironment } from "./fake-agents.ts";

const args = process.argv.slice(2);
const flag = (name: string) => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
const workDir = flag("--work-dir");
if (!workDir) throw new Error("Pass --work-dir <new folder>");
const program = flag("--program") ?? "rust";
const rustBin = flag("--rust-bin");
const packaged = flag("--app");
const decoyName = flag("--decoy");
const desktop = NodePath.resolve("apps", "desktop");

const run = NodePath.resolve(workDir, `desktop-app-${process.pid}-${Date.now()}`);
const shots = NodePath.resolve(flag("--shots") ?? NodePath.join(run, "shots"));
const home = NodePath.join(run, "ocean");
const userdata = NodePath.join(home, "userdata");
const project = NodePath.join(run, "harbor");
for (const folder of [shots, userdata, project]) NodeFS.mkdirSync(folder, { recursive: true });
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
NodeFS.writeFileSync(NodePath.join(project, "README.md"), "# Harbor\n\nA made-up project.\n");
NodeFS.writeFileSync(NodePath.join(userdata, "settings.json"), fakeAgentSettings(run));
const { env, profile } = testProfile(run);
// A packaged app adds `ocean` to the user's real PATH, in the registry, on a
// first launch. This says that launch already happened.
NodeFS.writeFileSync(NodePath.join(userdata, "cli-command-first-launch"), "");

const reg = (...of: string[]) => NodeChildProcess.spawnSync("reg", of, { encoding: "utf8" });
/** The user's PATH as the registry has it, which must not change. */
const userPath = () => reg("query", "HKCU\\Environment", "/v", "Path").stdout.trim();
const pathBefore = userPath();
// Every launch of the app takes over `ocean://` links from the installed one,
// unless the switch below stops it. The key is saved and, should a build without
// the switch take it anyway, put back; that still fails the proof.
const HANDLER = "HKCU\\Software\\Classes\\ocean";
const saved = NodePath.join(run, "link-handler.reg");
const hadHandler = reg("export", HANDLER, saved, "/y").status === 0;
const handler = () => reg("query", HANDLER, "/s").stdout.trim();
const handlerBefore = handler();
let tookOver = false;
const putHandlerBack = () => {
  if (handler() !== handlerBefore) {
    tookOver = true;
    if (hadHandler) reg("import", saved);
    else reg("delete", HANDLER, "/f");
  }
  if (handler() !== handlerBefore) return "LEFT CHANGED";
  return tookOver ? "taken by the app and put back" : "untouched";
};
process.on("exit", () => void putHandlerBack());

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

interface Process {
  readonly ProcessId: number;
  readonly ParentProcessId: number;
  readonly Name: string;
  readonly CommandLine?: string | null;
}
/** `root` and everything it started, by the ids of parents and their ages. */
function tree(root: number): Process[] {
  const script = `$all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name, CreationDate, CommandLine
$found = @($all | Where-Object ProcessId -eq ${root})
for ($i = 0; $i -lt $found.Count; $i++) {
  $found += @($all | Where-Object { $_.ParentProcessId -eq $found[$i].ProcessId -and $_.CreationDate -ge $found[$i].CreationDate -and $_.ProcessId -ne $found[$i].ProcessId })
}
$found | Select-Object ProcessId, ParentProcessId, Name, CommandLine | ConvertTo-Json -Compress`;
  const out = NodeChildProcess.execFileSync("powershell", ["-NoProfile", "-Command", script], {
    encoding: "utf8",
  });
  return out.trim() === "" ? [] : [JSON.parse(out) as Process | Process[]].flat();
}
const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

/** The app, and its window over the DevTools protocol. */
async function launch() {
  assertFakeAgents(run, NodePath.join(userdata, "settings.json"));
  const debugging = await freePort();
  const appEnv: NodeJS.ProcessEnv = guardEnvironment<NodeJS.ProcessEnv>(run, {
    ...env,
    OCEAN_HOME: home,
    OCEAN_PORT: String(await freePort()),
    OCEAN_SERVER_PROGRAM: program,
    ...(rustBin ? { OCEAN_RUST_SERVER_PATH: NodePath.resolve(rustBin) } : {}),
    OCEAN_DISABLE_AUTO_UPDATE: "1",
    // The app registers no links and writes no PATH.
    OCEAN_DESKTOP_NO_SYSTEM_CHANGES: "1",
    OCEAN_TELEMETRY_ENABLED: "false",
  });
  delete appEnv.ELECTRON_RUN_AS_NODE;
  const electron =
    packaged ??
    (NodeModule.createRequire(NodePath.join(desktop, "package.json"))("electron") as string);
  const child = NodeChildProcess.spawn(
    NodePath.resolve(electron),
    [
      ...(packaged ? [] : ["dist-electron/main.cjs"]),
      `--user-data-dir=${NodePath.join(run, "electron-user-data")}`,
      `--remote-debugging-port=${debugging}`,
    ],
    { cwd: packaged ? run : desktop, env: appEnv, stdio: ["ignore", "pipe", "pipe"] },
  );
  const log = NodeFS.createWriteStream(NodePath.join(run, "electron.log"), { flags: "a" });
  child.stdout.pipe(log, { end: false });
  child.stderr.pipe(log, { end: false });
  const exited = new Promise<number | null>((resolve) => child.once("exit", resolve));

  const deadline = Date.now() + 180_000;
  let url: string | undefined;
  while (!url) {
    try {
      const targets = (await (
        await fetch(`http://127.0.0.1:${debugging}/json/list`)
      ).json()) as Array<{ type: string; url: string; webSocketDebuggerUrl: string }>;
      url = targets.find(
        (one) => one.type === "page" && /^ocean(-dev)?:\/\/app/.test(one.url),
      )?.webSocketDebuggerUrl;
    } catch {
      // Not listening yet.
    }
    if (!url) {
      if (child.exitCode !== null || Date.now() > deadline) {
        child.kill();
        throw new Error("the app showed no window");
      }
      await sleep(250);
    }
  }
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  let nextId = 0;
  const waiting = new Map<number, (message: Record<string, any>) => void>();
  const errors: string[] = [];
  socket.onmessage = (event) => {
    const message = JSON.parse(String(event.data));
    if (message.method === "Runtime.consoleAPICalled" && message.params.type === "error") {
      errors.push(
        message.params.args.map((one: any) => one.value ?? one.description ?? "").join(" "),
      );
    }
    waiting.get(message.id)?.(message);
    waiting.delete(message.id);
  };
  // A window that has gone answers nothing, so no question waits for ever.
  const send = (method: string, params: object = {}) =>
    new Promise<any>((resolve, reject) => {
      if (socket.readyState !== WebSocket.OPEN) return reject(new Error("the window has gone"));
      const id = ++nextId;
      const late = setTimeout(() => reject(new Error(`no answer to ${method}`)), 30_000);
      waiting.set(id, (message) => {
        clearTimeout(late);
        if (message.error) reject(new Error(message.error.message));
        else resolve(message.result);
      });
      socket.send(JSON.stringify({ id, method, params }));
    });
  // The app has registered itself by the time it shows a window.
  putHandlerBack();
  await send("Runtime.enable");
  await send("Emulation.setEmulatedMedia", {
    features: [{ name: "prefers-color-scheme", value: "dark" }],
  });

  const evaluate = async (expression: string) =>
    (await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true })).result
      .value;
  const text = () => evaluate("document.body.innerText") as Promise<string>;
  const until = async (what: string, done: (body: string) => boolean) => {
    const limit = Date.now() + 90_000;
    while (!done(await text())) {
      if (Date.now() > limit) {
        throw new Error(`the window never showed ${what}:\n${(await text()).slice(0, 600)}`);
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
    if (key === "Enter" && modifiers === 0) {
      await send("Input.dispatchKeyEvent", { type: "char", text: "\r" });
    }
    await send("Input.dispatchKeyEvent", {
      type: "keyUp",
      windowsVirtualKeyCode: keyCode,
      ...event,
    });
  };
  const click = (label: string) =>
    evaluate(
      `(() => { const one = [...document.querySelectorAll("button")].find((b) => b.textContent.trim() === ${JSON.stringify(label)} || b.getAttribute("aria-label") === ${JSON.stringify(label)}); one?.click(); return !!one; })()`,
    );
  /** Types into the message box, sends, and waits for the fake agent's answer. */
  const say = async (words: string) => {
    await evaluate("document.querySelector('[contenteditable=true]').focus()");
    await send("Input.insertText", { text: words });
    await sleep(500);
    await press("Enter", 13);
    await until("the answer", (body) => body.includes(words) && body.includes("fixture simple ok"));
    await sleep(1_500);
  };

  return {
    pid: child.pid!,
    errors,
    until,
    press,
    click,
    say,
    evaluate,
    type: (words: string) => send("Input.insertText", { text: words }),
    shot: async (name: string) => {
      const reply = await send("Page.captureScreenshot", { format: "png" });
      NodeFS.writeFileSync(
        NodePath.join(shots, `milestone-desktop-${name}.png`),
        Buffer.from(reply.data, "base64"),
      );
    },
    /** Closes the window as the user would and checks nothing is left. */
    close: async () => {
      const processes = tree(child.pid!);
      const asked = Date.now();
      void send("Runtime.evaluate", { expression: "window.close()" }).catch(() => {});
      const code = await Promise.race([exited, sleep(90_000).then(() => "stayed open" as const)]);
      if (code === "stayed open") {
        child.kill();
        throw new Error("the app did not close");
      }
      const appEnded = Date.now() - asked;
      while (processes.some((one) => alive(one.ProcessId)) && Date.now() - asked < 60_000) {
        await sleep(100);
      }
      const allEnded = Date.now() - asked;
      await sleep(3_000);
      socket.close();
      return {
        code,
        seconds: { app: appEnded / 1000, all: allEnded / 1000 },
        processes: processes.map((one) => one.Name),
        left: processes.filter((one) => alive(one.ProcessId)).map((one) => one.Name),
      };
    },
    stopNow: () => NodeChildProcess.spawnSync("taskkill", ["/pid", String(child.pid), "/T", "/F"]),
  };
}

const results: Record<string, unknown> = {};
let failed = false;
const note = (name: string, value: unknown, good: boolean) => {
  results[name] = good ? value : { failed: value };
  if (!good) failed = true;
  console.log(`${good ? "ok  " : "FAIL"} ${name}: ${JSON.stringify(value)}`);
};
const serverPid = () =>
  (
    JSON.parse(NodeFS.readFileSync(NodePath.join(userdata, "server-runtime.json"), "utf8")) as {
      pid: number;
    }
  ).pid;

/** What the package must carry beside the app, for the Rust server. */
function packagedFiles(app: string) {
  const resources = NodePath.join(NodePath.dirname(NodePath.resolve(app)), "resources");
  const present = Object.fromEntries(
    ["rust-server/ocean-server.exe", "rust-server/fff_c.dll", "app.asar", "server.asar"].map(
      (file) => [file, NodeFS.existsSync(NodePath.join(resources, file))],
    ),
  );
  // The app's executable reads its archive, as it does for the helpers.
  const inside = (expression: string) =>
    NodeChildProcess.spawnSync(NodePath.resolve(app), ["-e", expression], {
      encoding: "utf8",
      env: { ...env, ELECTRON_RUN_AS_NODE: "1" },
      cwd: run,
    });
  const server = JSON.stringify(NodePath.join(resources, "server.asar", "apps", "server", "dist"));
  const notices = inside(
    `const all = require("fs").readFileSync(${server} + "/client/third-party-licenses.json", "utf8"); process.stdout.write(String(["Rust standard library", "axum", "rusqlite", "tokio"].filter((name) => !all.includes(name))))`,
  );
  const bundle = inside(
    `process.stdout.write(String(require("fs").existsSync(${server} + "/bin.mjs")))`,
  );
  return {
    ...present,
    "server bundle in the archive": bundle.stdout === "true",
    "licence notices lack": notices.status === 0 ? notices.stdout : `unread: ${notices.stderr}`,
  };
}

/**
 * Asks the app's server, as the window does, for each thing a Node helper does,
 * and reports which helpers are then running.
 */
async function askHelpers(app: Awaited<ReturnType<typeof launch>>) {
  const access = (await app.evaluate(
    `(async () => ({ token: await window.desktopBridge.getLocalEnvironmentBearerToken(), url: window.desktopBridge.getLocalEnvironmentBootstraps()[0].httpBaseUrl }))()`,
  )) as { token: string; url: string };
  const http = async (path: string, method = "GET") => {
    const response = await fetch(new URL(path, access.url), {
      method,
      // As the web client, which every orchestration route needs.
      headers: {
        authorization: `Bearer ${access.token}`,
        "x-ocean-orchestration-protocol": "2",
      },
    });
    const text = await response.text();
    try {
      return { status: response.status, body: JSON.parse(text) as any };
    } catch {
      throw new Error(`${method} ${path} answered ${response.status}: ${text.slice(0, 200)}`);
    }
  };
  const ticket = (await http("/api/auth/websocket-ticket", "POST")).body.ticket as string;
  const url = new URL(`/ws?orchestrationProtocol=2&wsTicket=${ticket}`, access.url);
  url.protocol = "ws:";
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  let nextId = 0;
  const call = (tag: string, payload: object) =>
    new Promise<any>((resolve, reject) => {
      const id = ++nextId;
      const late = setTimeout(() => reject(new Error(`no answer to ${tag}`)), 90_000);
      const listen = (event: MessageEvent) => {
        const message = JSON.parse(String(event.data));
        if (message.requestId !== id || message._tag !== "Exit") return;
        clearTimeout(late);
        socket.removeEventListener("message", listen);
        resolve(message.exit);
      };
      socket.addEventListener("message", listen);
      socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    });
  const running = (worker: string) =>
    tree(app.pid).some((one) => one.CommandLine?.includes(worker));

  const shell = (await http("/api/orchestration/shell")).body;
  const device = await call("device.configure", { enabled: true });
  const listed = await call("device.list", { inspectOnly: true });
  const deviceWorker = running("__device-worker");
  await call("device.configure", { enabled: false });
  const tab = await call("preview.open", { threadId: shell.threads[0].id });
  const browserWorker = running("__browser-worker");
  const speech = await http("/api/voice/status");
  socket.close();
  return {
    device: [device._tag, listed._tag, deviceWorker],
    preview: [tab._tag, browserWorker],
    speech: speech.body,
  };
}

/** The speech engine's own start, as the server runs it: it loads the native library. */
function speechEngine(app: string) {
  const resources = NodePath.join(NodePath.dirname(NodePath.resolve(app)), "resources");
  const bridge = NodeFS.readFileSync(
    NodePath.resolve("rust", "ocean-server", "src", "voice", "worker-bridge.mjs"),
  ).toString("base64");
  // As the server: the input stays open (the worker ends itself when it
  // closes), and the worker is ended once it has answered.
  const child = NodeChildProcess.spawn(
    NodePath.resolve(app),
    [
      "--import",
      `data:text/javascript;base64,${bridge}`,
      NodePath.join(resources, "server.asar", "apps", "server", "dist", "bin.mjs"),
      "__speech-worker",
      "discover",
    ],
    { env: { ...env, ELECTRON_RUN_AS_NODE: "1" }, cwd: run, stdio: ["pipe", "pipe", "pipe"] },
  );
  return new Promise<{ answered: boolean; errors: string }>((resolve) => {
    let said = "";
    let errors = "";
    const end = (answered: boolean) => {
      clearTimeout(late);
      child.kill();
      resolve({ answered, errors: errors.slice(-600) });
    };
    const late = setTimeout(() => end(false), 60_000);
    child.stdout.on("data", (chunk) => {
      said += String(chunk);
      if (/\u0001ocean:.*\n/.test(said)) end(true);
    });
    child.stderr.on("data", (chunk) => (errors += String(chunk)));
    child.once("exit", () => end(/\u0001ocean:.*\n/.test(said)));
  });
}

const decoy = decoyName ? NodePath.join(profile, decoyName) : undefined;
if (decoy) {
  const data = NodePath.join(decoy, "userdata", "secrets");
  NodeFS.mkdirSync(data, { recursive: true });
  for (const name of ["statev2.sqlite", "settings.json", "keybindings.json", "environment-id"]) {
    NodeFS.writeFileSync(NodePath.join(decoy, "userdata", name), "made up for a test");
  }
  NodeFS.writeFileSync(NodePath.join(data, "server-signing-key.bin"), "made up for a test");
}
const watched = decoy ? await watch(run, [decoy]) : undefined;

let app = await launch();
try {
  await app.until("the first screen", (body) => /Start|Add project/.test(body));
  // The usage check would read the agents' sign-ins.
  await app.evaluate(
    `(() => { const box = document.querySelector("[role=checkbox]"); if (box?.getAttribute("aria-checked") === "true") box.click(); })()`,
  );
  await app.shot("1-start");
  await app.click("Start");
  await app.until("an empty app", (body) => body.includes("No projects yet"));
  await app.click("Add project");
  await app.until("the project sources", (body) => body.includes("Local folder"));
  // By name: what is offered first depends on what the server can do.
  await app.evaluate(
    `[...document.querySelectorAll("[role=option], [data-slot], div, span")].find((e) => e.childElementCount === 0 && e.textContent === "Local folder")?.click()`,
  );
  await app.until("the folder list", (body) => body.includes("Directories"));
  await app.press("a", 65, 2);
  await app.type(project);
  // A first start on a slow computer lists the folder late.
  await sleep(4_000);
  const typed = await app.evaluate("document.activeElement?.value ?? null");
  note("the folder typed", typed, typed === project);
  // With Ctrl it adds what is typed, whatever row is highlighted by then.
  await app.press("Enter", 13, 2);
  await app.until("the project", (body) => body.includes("What should we build in"));
  await app.shot("2-project");
  await app.say("Say hello to the harbor project.");
  await app.shot("3-chat");
  note("first run: project added and chat answered", true, true);
  if (args.includes("--helpers")) {
    const running = tree(app.pid).map((one) => one.Name);
    note("the Rust server is running", running, running.includes("ocean-server.exe"));
    const helpers = await askHelpers(app);
    note("the device helper", helpers.device, helpers.device[2] === true);
    note("the browser helper", helpers.preview, helpers.preview.join() === "Success,true");
    note("speech status", helpers.speech, helpers.speech.supported === true);
    if (packaged) {
      const files = packagedFiles(packaged);
      note(
        "the package's files",
        files,
        Object.values(files).every((value) => value === true || value === ""),
      );
      const speech = await speechEngine(packaged);
      note("the packaged speech engine", speech, speech.answered);
    }
  }
  const first = await app.close();
  note("closing leaves no process", first, first.code === 0 && first.left.length === 0);

  app = await launch();
  await app.until("the stored chat", (body) => body.includes("Say hello to the harbor project."));
  await app.evaluate(
    `[...document.querySelectorAll("*")].filter((e) => e.childElementCount === 0 && e.textContent === "Say hello to the harbor project.")[0]?.click()`,
  );
  await app.until("the stored answer", (body) => body.includes("fixture simple ok"));
  await app.shot("4-reopened");
  note("reopened: chat and answer are there", true, true);

  const before = serverPid();
  const server = tree(app.pid).find((one) => one.ProcessId === before);
  if (!server || server.ParentProcessId !== app.pid) {
    throw new Error("the recorded server is not this app's child");
  }
  process.kill(before, "SIGKILL");
  const limit = Date.now() + 60_000;
  while (serverPid() === before || !alive(serverPid())) {
    if (Date.now() > limit) throw new Error("the app did not restart the server");
    await sleep(500);
  }
  note("the app restarts an ended server", { before, after: serverPid() }, !alive(before));
  await sleep(5_000);
  await app.press("o", 79, 10);
  await sleep(2_000);
  await app.say("A new chat after the server came back.");
  await app.shot("5-after-restart");
  note("a chat works after the restart", true, true);
  const second = await app.close();
  note("closing again leaves no process", second, second.code === 0 && second.left.length === 0);
  note("errors in the window's console", app.errors, app.errors.length === 0);
} catch (error) {
  await app.shot("failed").catch(() => {});
  // Whether the server never stored the project or the window never showed it.
  try {
    const { DatabaseSync } = await import("node:sqlite");
    const stored = new DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
      readOnly: true,
    });
    note(
      "projects the server stored",
      stored.prepare("SELECT * FROM projection_projects").all().slice(0, 3),
      true,
    );
    stored.close();
  } catch (reason) {
    note("projects the server stored", String(reason), true);
  }
  note(
    "notices in the window",
    await app
      .evaluate(
        `[...document.querySelectorAll("[data-slot*=toast], [role=alert], [role=status], [role=dialog]")].map((e) => e.innerText).join(" | ")`,
      )
      .catch(String),
    true,
  );
  app.stopNow();
  note("the run", String(error), false);
}
note("the user's PATH is unchanged", userPath() === pathBefore, userPath() === pathBefore);
const links = putHandlerBack();
note("the ocean:// link handler", links, links === "untouched");
if (watched) {
  const after = await watched.end();
  note("the other folder", after, after.files > 0 && after.opened.length === 0 && after.unchanged);
}
NodeFS.writeFileSync(NodePath.join(run, "result.json"), JSON.stringify(results, null, 1));
console.log(`details and pictures in ${run} and ${shots}`);
process.exitCode = failed ? 1 : 0;
