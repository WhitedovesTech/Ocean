#!/usr/bin/env node
// Starts both servers as the desktop app does, on data folders made here: a
// first start, one server after the other on the same folder, a folder others
// can reach, a second server, and databases from older and newer versions.
//
//   node scripts/rust-compare/compare-desktop-data.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// What Node does is compared where Rust should do the same; what only Rust
// does to permissions is checked against what it must be.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import {
  type DesktopServer,
  Exited,
  type Kind,
  startDesktop,
  testProfile,
} from "./desktop-server.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";

const { args, connect, run, sleep } = openWorkspace("desktop-data");
const rustBin = args[args.indexOf("--rust-bin") + 1]!;
const webDir = NodePath.join(run, "web");
const kinds = ["node", "rust"] as const;

let same = 0;
let held = 0;
const different: string[] = [];
/** Both servers must answer alike. */
function alike(name: string, node: unknown, rust: unknown) {
  if (JSON.stringify(node) === JSON.stringify(rust)) same++;
  else different.push(`${name}\n  node ${JSON.stringify(node)}\n  rust ${JSON.stringify(rust)}`);
}
/** Something that must be so, whatever Node does. */
function expect(name: string, actual: unknown, wanted: unknown) {
  if (JSON.stringify(actual) === JSON.stringify(wanted)) held++;
  else
    different.push(
      `${name}\n  wanted ${JSON.stringify(wanted)}\n  got    ${JSON.stringify(actual)}`,
    );
}

/** A scratch Ocean home with its own made-up user profile. */
function place(name: string) {
  const root = NodePath.join(run, name);
  const { env } = testProfile(root);
  const home = NodePath.join(root, "ocean");
  const userdata = NodePath.join(home, "userdata");
  const project = NodePath.join(root, "project");
  NodeFS.mkdirSync(project, { recursive: true });
  // As a folder under a user profile, whatever drive the test runs on.
  NodeChildProcess.execFileSync(
    "icacls",
    [
      root,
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
  return { root, env, home, userdata, project };
}
type Place = ReturnType<typeof place>;

/** Turns the real agent programs off before anything can ask them their version. */
function quiet(at: Place) {
  const settings = NodePath.join(at.userdata, "settings.json");
  if (NodeFS.existsSync(settings)) return;
  NodeFS.mkdirSync(at.userdata, { recursive: true });
  NodeFS.writeFileSync(
    settings,
    JSON.stringify({ providers: { codex: { enabled: false }, claudeAgent: { enabled: false } } }),
  );
}

const start = (
  kind: Kind,
  at: Place,
  more: { port?: number; rotate?: boolean; firstStart?: boolean } = {},
) => {
  if (!more.firstStart) quiet(at);
  return startDesktop({ kind, rustBin, webDir, home: at.home, env: at.env, ...more });
};

/** How a start that must not happen ended. */
async function refused(kind: Kind, at: Place) {
  try {
    const server = await start(kind, at);
    await server.stop();
    return "started";
  } catch (error) {
    if (error instanceof Exited) return error.code;
    throw error;
  }
}

async function projects(server: DesktopServer) {
  const socket = await connect(server);
  const shell = socket.send("orchestration.subscribeShell", {});
  const [first] = await socket.until(shell, (queue) => queue.length > 0, "the shell");
  socket.close();
  const snapshot = (first as { snapshot: { projects: Array<{ title: string }> } }).snapshot;
  return snapshot.projects.map((project) => project.title).toSorted();
}

async function makeProject(server: DesktopServer, at: Place, title: string) {
  const socket = await connect(server);
  const folder = NodePath.join(at.project, title);
  NodeFS.mkdirSync(folder, { recursive: true });
  const reply = await socket.call("projects.mutate", {
    type: "project.create",
    commandId: `create-${title}`,
    projectId: title,
    title,
    workspaceRoot: folder,
  });
  socket.close();
  return (reply.exit as Json)._tag;
}

/** A stand-in for Codex that both servers of `at` run, noting what it is given. */
function withFakeCodex(at: Place) {
  const log = NodePath.join(at.root, "agent.jsonl");
  const fake = NodePath.join(at.root, "codex.cmd");
  NodeFS.writeFileSync(
    fake,
    `@echo off\r\nset "FAKE_AGENT_LOG=${log}"\r\nset "FAKE_UNIQUE_IDS=1"\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
  );
  NodeFS.mkdirSync(at.userdata, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(at.userdata, "settings.json"),
    JSON.stringify({
      providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
    }),
  );
  /** Everything Codex was handed to start or resume a conversation with. */
  return () =>
    NodeFS.existsSync(log)
      ? NodeFS.readFileSync(log, "utf8")
          .split("\n")
          .filter((line) => /"method":"thread\/(start|resume)"/.test(line))
      : [];
}

type Socket = Awaited<ReturnType<typeof connect>>;
const asked = async (socket: Socket, tag: string, payload: Json) => {
  const reply = await socket.call(tag, payload);
  return (reply.exit as { value?: unknown }).value;
};

/** Sends a message, starting the chat when it is new, and waits for the answer. */
async function chat(server: DesktopServer, threadId: string, text: string, isNew: boolean) {
  const socket = await connect(server);
  const messageId = `m-${text.replaceAll(" ", "-")}`;
  const selection = { instanceId: "codex", model: "gpt-6-luna" };
  const message = { messageId, text, attachments: [] };
  await asked(
    socket,
    isNew ? "orchestration.launchThread" : "orchestration.dispatchCommand",
    isNew
      ? {
          commandId: `launch-${messageId}`,
          threadId,
          projectId: "before",
          title: threadId,
          modelSelection: selection,
          runtimeMode: "full-access",
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
          initialMessage: message,
        }
      : {
          type: "message.dispatch",
          commandId: `send-${messageId}`,
          threadId,
          ...message,
          modelSelection: selection,
          dispatchMode: { type: "start_immediately" },
          createdBy: "user",
          creationSource: "web",
        },
  );
  const deadline = performance.now() + 60_000;
  let ended = "never ran";
  while (performance.now() < deadline) {
    const projection = (await asked(socket, "orchestration.getThreadProjection", {
      threadId,
    })) as { runs: Array<{ userMessageId: string; status: string }> };
    const run = projection.runs.find((one) => one.userMessageId === messageId);
    ended = run?.status ?? "never ran";
    if (ended === "completed" || ended === "failed") break;
    await sleep(100);
  }
  socket.close();
  return ended;
}

async function said(server: DesktopServer, threadId: string) {
  const socket = await connect(server);
  const projection = (await asked(socket, "orchestration.getThreadProjection", { threadId })) as {
    messages: Array<{ role: string; text: string }>;
  };
  socket.close();
  return projection.messages.map((message) => `${message.role}: ${message.text}`);
}

/** A setting and a secret of its own, saved as the app saves them. */
async function saveSettings(server: DesktopServer, by: string) {
  const socket = await connect(server);
  const env = [{ name: "KEY", value: `secret-of-${by}`, sensitive: true }];
  await asked(socket, "server.updateSettings", {
    patch: {
      environmentName: `named by ${by}`,
      mcpServers: {
        [by]: { enabled: true, transport: { type: "stdio", command: "node", args: [], env } },
      },
    },
  });
  socket.close();
}

async function savedName(server: DesktopServer) {
  const socket = await connect(server);
  const settings = (await asked(socket, "server.getSettings", {})) as {
    environmentName?: string;
  };
  socket.close();
  return settings.environmentName;
}

/** The whole session state, without what differs from run to run. */
async function session(server: DesktopServer, headers: Record<string, string>) {
  const response = await fetch(`http://127.0.0.1:${server.port}/api/auth/session`, { headers });
  const text = (await response.text()).replaceAll(String(server.port), "<port>");
  return JSON.parse(text, (key, value: unknown) =>
    key === "expiresAt" || (key === "sessionId" && typeof value === "string")
      ? `<${key}>`
      : value !== null && typeof value === "object" && !Array.isArray(value)
        ? Object.fromEntries(Object.entries(value).toSorted(([a], [b]) => a.localeCompare(b)))
        : value,
  ) as { authenticated: boolean };
}

const environmentId = (at: Place) =>
  NodeFS.readFileSync(NodePath.join(at.userdata, "environment-id"), "utf8").trim();

/** Who may reach `path`, without the path itself. */
function accessList(path: string) {
  const out = NodeChildProcess.execFileSync("icacls", [path], { encoding: "utf8" });
  return out
    .split("\n")
    .map((line) => line.replace(path, "").trim())
    .filter((line) => line.includes(":("))
    .toSorted();
}
const reachableByUsers = (path: string) => accessList(path).some((line) => /\\Users:/.test(line));
const inherited = (path: string) => accessList(path).some((line) => line.includes("(I)"));
const icacls = (path: string, ...rest: string[]) =>
  NodeChildProcess.execFileSync("icacls", [path, ...rest], { stdio: "ignore" });

/** The newest migration recorded in the database. */
function migration(at: Place) {
  const database = new NodeSqlite.DatabaseSync(NodePath.join(at.userdata, "statev2.sqlite"), {
    readOnly: true,
  });
  const row = database.prepare("SELECT MAX(migration_id) AS m FROM effect_sql_migrations").get();
  database.close();
  return (row as { m: number }).m;
}

// A first start, with no folder at all.
{
  const seen = {} as Record<Kind, Record<string, unknown>>;
  for (const kind of kinds) {
    const at = place(`first-${kind}`);
    const server = await start(kind, at, { firstStart: true });
    const bearer = await server.bearer();
    const runtime = () =>
      JSON.parse(
        NodeFS.readFileSync(NodePath.join(at.userdata, "server-runtime.json"), "utf8"),
      ) as {
        pid: number;
        port: number;
        origin: string;
      };
    const deadline = performance.now() + 20_000;
    while (
      !NodeFS.existsSync(NodePath.join(at.userdata, "server-runtime.json")) &&
      performance.now() < deadline
    )
      await sleep(50);
    seen[kind] = {
      window: await session(server, { cookie: server.cookie }),
      bearer: await session(server, { authorization: `Bearer ${bearer}` }),
      stranger: await session(server, { authorization: "Bearer no" }),
      projects: await projects(server),
      made: await makeProject(server, at, "first"),
      after: await projects(server),
      folders: [
        "statev2.sqlite",
        "environment-id",
        "secrets/server-signing-key.bin",
        "logs/provider",
        "logs/terminals",
        "attachments",
        "settings.json",
        "keybindings.json",
      ].filter((name) => NodeFS.existsSync(NodePath.join(at.userdata, name))),
      runtime: {
        pid: runtime().pid === server.pid,
        port: runtime().port === server.port,
        origin: runtime().origin === `http://127.0.0.1:${server.port}`,
      },
      database: migration(at),
      pairingLinkPrinted: /pairingUrl|\/pair#token=/.test(server.output()),
    };
    await server.stop();
  }
  for (const key of Object.keys(seen.node))
    alike(`first start: ${key}`, seen.node[key], seen.rust[key]);
}

// What a browser on another origin is told, as the desktop window is. A
// development start names the origins that may send credentials.
for (const dev of [false, true]) {
  const seen = {} as Record<Kind, unknown[]>;
  for (const kind of kinds) {
    const at = place(`cors-${dev ? "dev-" : ""}${kind}`);
    if (dev) at.env.VITE_DEV_SERVER_URL = "http://localhost:5733/";
    const server = await start(kind, at);
    const bearer = await server.bearer();
    seen[kind] = [];
    for (const [method, path, origin] of [
      ["OPTIONS", "/api/auth/session", "ocean://app"],
      ["OPTIONS", "/oauth/token", "ocean://app"],
      ["OPTIONS", "/api/auth/session", "http://localhost:5733"],
      ["OPTIONS", "/api/auth/session", "https://elsewhere.example"],
      ["OPTIONS", "/nothing-here", undefined],
      ["GET", "/api/auth/session", "ocean://app"],
      ["GET", "/.well-known/ocean/environment", "https://elsewhere.example"],
      ["GET", "/api/orchestration/shell", "ocean://app"],
      ["GET", "/api/auth/session", undefined],
    ] as const) {
      const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
        method,
        headers: {
          ...(origin === undefined ? {} : { origin }),
          ...(method === "OPTIONS" ? { "access-control-request-method": "POST" } : {}),
          ...(path === "/api/orchestration/shell"
            ? { authorization: `Bearer ${bearer}`, "x-ocean-orchestration-protocol": "2" }
            : {}),
        },
      });
      await response.arrayBuffer();
      seen[kind].push({
        request: `${method} ${path} from ${origin ?? "no origin"}`,
        status: response.status,
        allowed: Object.fromEntries(
          [...response.headers]
            .filter(([name]) => name.startsWith("access-control-"))
            .toSorted(([a], [b]) => a.localeCompare(b)),
        ),
        variesByOrigin: /\borigin\b/i.test(response.headers.get("vary") ?? ""),
      });
    }
    await server.stop();
  }
  for (const [index, answer] of seen.node!.entries())
    alike(
      `${dev ? "development " : ""}${(answer as { request: string }).request}`,
      answer,
      seen.rust[index],
    );
}

// Each server after the other on one folder, as a user switching and back.
for (const [first, second] of [
  ["node", "rust"],
  ["rust", "node"],
] as const) {
  const at = place(`switch-${first}-first`);
  const starts = withFakeCodex(at);
  const one = await start(first, at);
  await makeProject(one, at, "before");
  await saveSettings(one, "one");
  const written = [await chat(one, "of-one", "one says hello", true)];
  const id = environmentId(at);
  const signedIn = one.cookie;
  const port = one.port;
  await one.stop();
  const wasInherited = inherited(at.userdata);
  const listed = accessList(at.userdata);

  const two = await start(second, at, { port });
  const label = `${first} then ${second}`;
  expect(`${label}: projects kept`, await projects(two), ["before"]);
  expect(
    `${label}: the earlier session still works`,
    (await session(two, { cookie: signedIn })).authenticated,
    true,
  );
  expect(`${label}: same environment`, environmentId(at), id);
  await makeProject(two, at, "after");
  expect(`${label}: the first wrote its chat`, written, ["completed"]);
  expect(`${label}: its chat is read`, await said(two, "of-one"), [
    "user: one says hello",
    "assistant: fixture simple ok",
  ]);
  expect(`${label}: its setting is read`, await savedName(two), "named by one");
  const before = starts().length;
  expect(
    `${label}: its chat goes on`,
    await chat(two, "of-one", "two goes on", false),
    "completed",
  );
  await saveSettings(two, "two");
  expect(
    `${label}: a new chat beside it`,
    await chat(two, "of-two", "two says hello", true),
    "completed",
  );
  expect(
    `${label}: the first's secret reaches the agent`,
    starts()
      .slice(before)
      .some((line) => line.includes("secret-of-one")),
    true,
  );
  await two.stop();
  expect(`${label}: folder permissions untouched`, accessList(at.userdata), listed);
  expect(`${label}: folder still inherits as it did`, inherited(at.userdata), wasInherited);

  const again = await start(first, at, { port });
  expect(`${label} and back: both projects`, await projects(again), ["after", "before"]);
  expect(`${label} and back: the chat both wrote`, await said(again, "of-one"), [
    "user: one says hello",
    "assistant: fixture simple ok",
    "user: two goes on",
    "assistant: fixture simple ok",
  ]);
  expect(`${label} and back: the second's chat`, await said(again, "of-two"), [
    "user: two says hello",
    "assistant: fixture simple ok",
  ]);
  expect(`${label} and back: the second's setting`, await savedName(again), "named by two");
  const resumed = starts().length;
  expect(
    `${label} and back: its chat goes on`,
    await chat(again, "of-two", "one goes on", false),
    "completed",
  );
  expect(
    `${label} and back: both secrets reach the agent`,
    ["secret-of-one", "secret-of-two"].map((secret) =>
      starts()
        .slice(resumed)
        .some((line) => line.includes(secret)),
    ),
    [true, true],
  );
  expect(
    `${label}: no secret in the settings file`,
    NodeFS.readFileSync(NodePath.join(at.userdata, "settings.json"), "utf8").includes("secret-of"),
    false,
  );
  await again.stop();
  if (first === "node") {
    const key = NodePath.join(at.userdata, "secrets", "server-signing-key.bin");
    expect("the signing key keeps its own list after Rust", inherited(key), false);
  }
}

// A folder another account can reach, with a link in it to a folder of its own.
{
  const seen = {} as Record<Kind, Record<string, unknown>>;
  for (const kind of kinds) {
    const at = place(`shared-${kind}`);
    const made = await start("node", at);
    await makeProject(made, at, "shared");
    await made.stop();
    const outside = NodePath.join(at.root, "outside");
    NodeFS.mkdirSync(outside);
    NodeFS.writeFileSync(NodePath.join(outside, "theirs.txt"), "not Ocean's");
    NodeFS.symlinkSync(outside, NodePath.join(at.userdata, "link"), "junction");
    icacls(at.userdata, "/grant", "*S-1-5-32-545:(OI)(CI)R");
    const before = {
      outside: accessList(outside),
      theirs: accessList(NodePath.join(outside, "theirs.txt")),
    };
    const server = await start(kind, at);
    seen[kind] = { projects: await projects(server), started: true };
    await server.stop();
    const database = NodePath.join(at.userdata, "statev2.sqlite");
    if (kind === "node") {
      expect("Node leaves a shared folder shared", reachableByUsers(database), true);
    } else {
      expect("Rust removes others from the folder", reachableByUsers(at.userdata), false);
      expect("Rust removes others from the database", reachableByUsers(database), false);
      expect(
        "Rust removes others from the settings' folder files",
        reachableByUsers(NodePath.join(at.userdata, "environment-id")),
        false,
      );
      expect("Rust says what it did", /other accounts could reach/.test(server.output()), true);
      expect(
        "what a link points at is unchanged",
        {
          outside: accessList(outside),
          theirs: accessList(NodePath.join(outside, "theirs.txt")),
        },
        before,
      );
    }
  }
  alike("a shared folder opens", seen.node, seen.rust);
}

// A file that also has a name outside the folder: nothing may be changed.
{
  const at = place("hard-link");
  const made = await start("node", at);
  await made.stop();
  const outside = NodePath.join(at.root, "theirs.txt");
  NodeFS.writeFileSync(outside, "not Ocean's");
  NodeFS.linkSync(outside, NodePath.join(at.userdata, "linked.txt"));
  icacls(at.userdata, "/grant", "*S-1-5-32-545:(OI)(CI)R");
  const before = [accessList(at.userdata), accessList(outside)];
  expect(
    "a shared folder with a second name inside is refused",
    (await refused("rust", at)) !== "started",
    true,
  );
  expect("and nothing is changed", [accessList(at.userdata), accessList(outside)], before);
}

// A second server on a folder in use.
for (const holder of kinds) {
  const at = place(`held-by-${holder}`);
  const first = await start(holder, at);
  for (const second of kinds) {
    expect(`${second} beside ${holder}`, await refused(second, at), 78);
  }
  expect(`${holder} still answers`, await projects(first), []);
  await first.stop();
}

// A database from a newer version.
{
  const seen = {} as Record<Kind, unknown>;
  for (const kind of kinds) {
    const at = place(`newer-${kind}`);
    const made = await start("node", at);
    await made.stop();
    const database = new NodeSqlite.DatabaseSync(NodePath.join(at.userdata, "statev2.sqlite"));
    database.exec(
      "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (999, 'FromTheFuture')",
    );
    database.close();
    seen[kind] = await refused(kind, at);
  }
  alike("a newer database is refused alike", seen.node, seen.rust);
}

// Databases from older versions: the current file behind, and the earlier one.
for (const [name, file, upTo] of [
  ["older database", "statev2.sqlite", 170],
  ["database of the first version", "state.sqlite", 54],
] as const) {
  const seen = {} as Record<Kind, Record<string, unknown>>;
  for (const kind of kinds) {
    const at = place(`${upTo}-${kind}`);
    NodeFS.mkdirSync(at.userdata, { recursive: true });
    NodeChildProcess.execFileSync(
      process.execPath,
      ["scripts/rust-compare/make-database.ts", NodePath.join(at.userdata, file), String(upTo)],
      { stdio: "ignore" },
    );
    const server = await start(kind, at);
    seen[kind] = { database: migration(at), made: await makeProject(server, at, "upgraded") };
    await server.stop();
  }
  alike(`an ${name} is upgraded`, seen.node, seen.rust);
}

console.log(
  `\n${same} identical, ${held} checks held, ${different.length} different (details in ${run})`,
);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
