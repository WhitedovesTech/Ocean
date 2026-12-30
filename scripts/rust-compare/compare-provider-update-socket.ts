#!/usr/bin/env node
// Gives the Node server and the Rust server the same stand-in installs of the
// agents, one for each way an install is recognised, and compares what each
// says can be updated, then updates them: success, already current, a failing
// installer, one that changes nothing, a release that does not start, an update
// that is already running and a chat that is still working. Every installer is
// a stand-in and the release sites are served on loopback: nothing is
// downloaded or installed.
//
//   node scripts/rust-compare/compare-provider-update-socket.ts
//     --rust-bin <debug ocean-server.exe> --work-dir <new folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf, sleep, project } = openWorkspace("provider-update");
const here = import.meta.dirname;
const home = NodePath.join(run, "home");
const local = NodePath.join(home, "AppData", "Local");

const releases: Record<string, string> = {
  "/releases.openai.com/codex/channels/latest": JSON.stringify({ tag_name: "rust-v0.161.0" }),
  "/downloads.claude.ai/claude-code-releases/latest": "99.0.0\n",
  "/antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/windows_amd64.json":
    JSON.stringify({
      version: "99.0.0",
      url: "https://storage.googleapis.com/antigravity-public/antigravity-cli/99.0.0-1/windows-x64/cli_windows_x64.exe",
      sha512: "a".repeat(128),
    }),
};
const asked = new Set<string>();
const releaseServer = NodeHttp.createServer((request, response) => {
  asked.add(request.url ?? "");
  const body = releases[request.url ?? ""];
  response.statusCode = body === undefined ? 404 : 200;
  response.end(body ?? "");
});
await new Promise<void>((resolve) => releaseServer.listen(0, "127.0.0.1", resolve));
const releaseUrl = `http://127.0.0.1:${(releaseServer.address() as { port: number }).port}`;

const write = (file: string, text: string) => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, text);
  return file;
};
const versionFile = (file: string, version: string) => write(file, JSON.stringify({ version }));
const script = (name: string) => NodePath.join(here, name);
const tools = NodePath.join(run, "tools");
for (const tool of ["npm", "pnpm", "bun", "yarn", "volta", "vp", "mise", "choco"]) {
  write(
    NodePath.join(tools, `${tool}.cmd`),
    `@echo off\r\nnode "${script("fake-installers.mjs")}" ${tool} %*\r\n`,
  );
}

/** A stand-in Codex whose version is the one its package file names. */
const codexShim = (file: string, packageFile: string) =>
  write(
    file,
    `@echo off\r\nset "FAKE_CODEX_PACKAGE=${packageFile}"\r\nnode "${script("fake-codex.mjs")}" %*\r\n`,
  );
const packageIn = (folder: string, name: string) =>
  NodePath.join(folder, "node_modules", ...name.split("/"), "package.json");

const npm = NodePath.join(run, "npm-prefix");
const npmPackage = packageIn(npm, "@openai/codex");
const pnpm = NodePath.join(run, "x", "AppData", "Local", "pnpm");
const bun = NodePath.join(run, ".bun", "bin");
const yarn = NodePath.join(run, "Yarn", "Data", "global", "node_modules", ".bin");
const volta = NodePath.join(run, "volta");
const voltaPackage = NodePath.join(
  volta,
  "tools",
  "image",
  "packages",
  "@openai",
  "codex",
  "package.json",
);
const standalone = NodePath.join(run, "std", "packages", "standalone", "current");
const standalonePackage = NodePath.join(run, "std", "version.json");
const plain = NodePath.join(run, "plain");
const local_project = NodePath.join(run, "app", "node_modules", ".bin");

const programs: Record<string, string> = {
  codex: codexShim(NodePath.join(npm, "codex.cmd"), npmPackage),
  pnpm: codexShim(NodePath.join(pnpm, "codex.cmd"), NodePath.join(pnpm, "version.json")),
  bun: codexShim(NodePath.join(bun, "codex.cmd"), NodePath.join(bun, "version.json")),
  yarn: codexShim(NodePath.join(yarn, "codex.cmd"), NodePath.join(yarn, "version.json")),
  volta: write(NodePath.join(volta, "bin", "codex.cmd"), "@echo off\nvolta run %~n0 %*"),
  standalone: write(
    NodePath.join(standalone, "codex.cmd"),
    `@echo off\r\nif "%~1"=="update" (node "${script("fake-installers.mjs")}" codex-update "${standalonePackage}") else (\r\nset "FAKE_CODEX_PACKAGE=${standalonePackage}"\r\nnode "${script("fake-codex.mjs")}" %*\r\n)\r\n`,
  ),
  plain: codexShim(NodePath.join(plain, "codex.cmd"), NodePath.join(plain, "version.json")),
  project: codexShim(
    NodePath.join(local_project, "codex.cmd"),
    NodePath.join(local_project, "version.json"),
  ),
};

/** A native stand-in: Node itself, which answers `--version`. */
const nodeCopy = NodePath.join(run, "node-copy.exe");
NodeFS.copyFileSync(process.execPath, nodeCopy);
const exe = (file: string) => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.linkSync(nodeCopy, file);
  return file;
};
const chocolateyClaude = exe(NodePath.join(run, "chocolatey", "bin", "claude.exe"));
const nativeClaude = exe(NodePath.join(run, "nat", ".local", "bin", "claude.exe"));
exe(NodePath.join(local, "agy", "bin", "agy.exe"));

const claudePrefix = NodePath.join(run, "claude-prefix");
const claudeShim = write(
  NodePath.join(claudePrefix, "claude.cmd"),
  `@echo off\r\nif "%~1"=="--version" (node "${script("fake-installers.mjs")}" version "${packageIn(claudePrefix, "@anthropic-ai/claude-code")}") else (exit /b 1)\r\n`,
);
const opencodePrefix = NodePath.join(run, "opencode-prefix");
const opencodePackage = packageIn(opencodePrefix, "opencode-ai");
const opencodeShim = write(
  NodePath.join(opencodePrefix, "opencode.cmd"),
  `@echo off\r\nif "%~1"=="--version" (node "${script("fake-installers.mjs")}" version "${opencodePackage}") else (exit /b 1)\r\n`,
);

/** Puts every stand-in back to its first version. */
function reset() {
  for (const file of [
    npmPackage,
    NodePath.join(pnpm, "version.json"),
    NodePath.join(bun, "version.json"),
    NodePath.join(yarn, "version.json"),
    voltaPackage,
    standalonePackage,
    NodePath.join(plain, "version.json"),
    NodePath.join(local_project, "version.json"),
  ]) {
    versionFile(file, "0.156.1");
  }
  versionFile(packageIn(claudePrefix, "@anthropic-ai/claude-code"), "2.1.290");
  versionFile(opencodePackage, "1.14.0");
}

const control = NodePath.join(run, "control.json");
const LATEST = {
  "@openai/codex": "0.160.0",
  "@anthropic-ai/claude-code": "2.1.305",
  "opencode-ai": "1.14.19",
  "codex-channel": "0.161.0",
  choco: "2.1.300",
};
const installs = (mode: string, latest: Record<string, string> = {}) =>
  write(control, JSON.stringify({ mode, latest: { ...LATEST, ...latest } }));

const instance = (driver: string, binaryPath: string, config: Json = {}) => ({
  driver,
  config: { binaryPath, ...config },
});
const INSTANCES = [
  ...Object.keys(programs),
  "claudeAgent",
  "chocolatey",
  "nativeClaude",
  "opencode",
  "antigravity",
];
const settings = JSON.stringify({
  providerInstances: {
    ...Object.fromEntries(
      Object.entries(programs).map(([id, program]) => [id, instance("codex", program)]),
    ),
    claudeAgent: instance("claudeAgent", claudeShim),
    chocolatey: instance("claudeAgent", chocolateyClaude),
    nativeClaude: instance("claudeAgent", nativeClaude),
    opencode: instance("opencode", opencodeShim),
    antigravity: instance("antigravity", ""),
  },
});

const redirect = NodeURL.pathToFileURL(NodePath.join(here, "redirect-releases.mjs")).href;
const path = `${tools};${NodePath.join(local, "agy", "bin")};${process.env.PATH ?? ""}`;
const shared = {
  PATH: path,
  FAKE_INSTALL_CONTROL: control,
  FAKE_VOLTA_PACKAGE: voltaPackage,
};
const environments: Record<Kind, Record<string, string>> = {
  node: { ...shared, NODE_OPTIONS: `--import ${redirect}`, OCEAN_FAKE_RELEASES: releaseUrl },
  rust: { ...shared, OCEAN_DEV_RELEASE_ENDPOINT: releaseUrl },
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

const calls = () => {
  const log = `${control}.log`;
  if (!NodeFS.existsSync(log)) return [];
  // Batched npm lookups name several packages; only the command matters here.
  return NodeFS.readFileSync(log, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => line.replaceAll(JSON.stringify(run).slice(1, -1), "<run>"));
};

interface Row {
  readonly instanceId: string;
  readonly installed: boolean;
  readonly version: string | null;
  readonly versionAdvisory?: Json;
  readonly updateState?: Json | undefined;
}

async function see(kind: Kind): Promise<Record<string, unknown>> {
  reset();
  installs("ok");
  NodeFS.rmSync(`${control}.log`, { force: true });
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0, [], environments[kind])).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  const server = await start(kind, 0, [], environments[kind]);
  const seen: Record<string, unknown> = {};
  try {
    const socket = await connect(server);
    // An update re-checks every instance, which takes minutes on a busy machine.
    const call = async (tag: string, payload: Json, wait = 300_000) => {
      const id = socket.send(tag, payload);
      const [reply] = await socket.until(id, (queue) => queue.length > 0, tag, wait);
      return outcomeOf(reply!, (value) => value) as { success?: Json; failure?: unknown };
    };
    const rows = async () => {
      const reply = await call("server.refreshProviders", {});
      return (reply.success?.providers ?? []) as Row[];
    };
    // Node also lists agents this server does not run.
    const ownRows = async () => (await rows()).filter((row) => INSTANCES.includes(row.instanceId));
    /** A row without ids and times that differ by nature. */
    const shown = (row: Row | undefined) => {
      if (row === undefined) return "missing";
      const advisory = row.versionAdvisory && { ...row.versionAdvisory, checkedAt: undefined };
      const update = row.updateState && {
        ...row.updateState,
        startedAt: row.updateState.startedAt === null ? null : "<time>",
        finishedAt: row.updateState.finishedAt === null ? null : "<time>",
      };
      return JSON.parse(
        JSON.stringify({
          installed: row.installed,
          version: row.version,
          advisory: advisory ?? null,
          update: update ?? null,
        }).replaceAll(JSON.stringify(run).slice(1, -1), "<run>"),
      );
    };
    const update = async (name: string, payload: Json) => {
      const reply = await call("server.updateProvider", payload);
      const id = (payload.instanceId ?? payload.provider) as string;
      const found = (reply.success?.providers as Row[] | undefined)?.find(
        (row) => row.instanceId === id,
      );
      seen[name] = reply.success === undefined ? reply : shown(found);
    };

    // The first checks run on their own; a refresh waits for them.
    await rows();
    await sleep(3_000);
    for (const row of await ownRows()) seen[`advisory: ${row.instanceId}`] = shown(row);

    const events = socket.send("subscribeServerConfig", {});
    await socket.until(events, (queue) => queue.length > 0, "config");
    await update("update", { provider: "codex" });
    await sleep(1_500);
    // The steps the app was shown, in order, without repeats.
    const messages: string[] = [];
    for (const event of socket.events(events) as Json[]) {
      if (event.type !== "providerStatuses") continue;
      const row = (event.payload as { providers: Row[] }).providers.find(
        (provider) => provider.instanceId === "codex",
      );
      const message = row?.updateState?.message as string | undefined;
      if (message !== undefined && messages.at(-1) !== message) messages.push(message);
    }
    seen["update: steps"] = messages
      .map((message) => message.replaceAll(run, "<run>"))
      // Sampled progress lines, and a wait shorter than the servers' batching,
      // depend on timing.
      .filter(
        (message) =>
          !/^(fetching|added) /.test(message) &&
          message !== "Waiting for running provider work to finish.",
      );
    await update("update again", { provider: "codex" });

    installs("fail", { "@openai/codex": "0.162.0" });
    await update("failing installer", { provider: "codex" });
    seen["failing installer: still runs"] = shown(
      (await rows()).find((row) => row.instanceId === "codex"),
    );
    installs("noop", { "@openai/codex": "0.163.0" });
    await update("installer changes nothing", { provider: "codex" });
    installs("broken", { "@openai/codex": "0.164.0" });
    await update("release does not start", { provider: "codex" });
    reset();
    installs("ok");
    await rows();

    await update("standalone", { provider: "codex", instanceId: "standalone" });
    await update("manual install", { provider: "codex", instanceId: "plain" });
    await update("no such agent", { provider: "cursor" });
    await update("wrong driver", { provider: "opencode", instanceId: "codex" });
    await update("chocolatey", { provider: "claudeAgent", instanceId: "chocolatey" });
    await update("claude", { provider: "claudeAgent" });
    await update("unrecommended version", { provider: "codex", targetVersion: "0.160.0" });
    await update("recommended version", { provider: "opencode", targetVersion: "1.14.19" });

    installs("slow", { "@openai/codex": "0.165.0" });
    const first = update("slow update", { provider: "codex" });
    await sleep(1_500);
    await update("second while running", { provider: "codex" });
    await first;

    reset();
    installs("ok", { "@openai/codex": "0.166.0" });
    await rows();
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("orchestration.launchThread", {
      commandId: "launch",
      threadId: "chat",
      projectId: "p1",
      title: "Chat",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: "m", text: "keep this turn open", attachments: [] },
    });
    for (let tries = 0; tries < 150; tries += 1) {
      const found = await call("orchestration.getThreadProjection", { threadId: "chat" });
      const items = (found.success?.turnItems ?? []) as Json[];
      if (items.some((item) => item.type === "assistant_message")) break;
      await sleep(200);
    }
    await update("chat still working", { provider: "codex" });

    await call("server.updateSettings", { patch: { enableProviderUpdateChecks: false } });
    await sleep(3_000);
    for (const row of await ownRows()) {
      seen[`checks off: ${row.instanceId}`] = shown({ ...row, updateState: undefined });
    }
    socket.close();
    seen["stand-in calls"] = [...new Set(calls())].toSorted();
    return seen;
  } finally {
    await server.stop();
    if (process.env.DEBUG_UPDATE) console.log(server.output().slice(-4000));
  }
}

const node = await see("node");
const rust = await see("rust");
releaseServer.close();
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])?.slice(0, 1500)}\n  rust=${JSON.stringify(rust[name])?.slice(0, 1500)}`,
    );
  }
}
if (process.env.DEBUG_UPDATE) {
  console.log(JSON.stringify(node, null, 1));
  console.log([...asked]);
}
console.log(`Provider update socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
