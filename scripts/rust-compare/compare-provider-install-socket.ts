#!/usr/bin/env node
// Installs stand-in provider CLIs through both servers and compares every reply,
// every state a client was sent and what was run. The vendor's script is run by
// a stand-in shell on each instance's own PATH; nothing is downloaded.
//
//   node scripts/rust-compare/compare-provider-install-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> --fake <fake_cli.exe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, run, start, connect, outcomeOf, sleep } = openWorkspace("provider-install");
const fakeBin = args[args.indexOf("--fake") + 1];
if (!args.includes("--fake") || fakeBin === undefined)
  throw new Error("Pass --fake <fake_cli.exe>");

const emptyHome = NodePath.join(run, "empty-home");
NodeFS.mkdirSync(emptyHome, { recursive: true });
const folder = (id: string) => NodePath.join(run, "fakes", id);
const shell = (id: string) => NodePath.join(folder(id), "powershell.exe");

interface Instance {
  readonly driver: "codex" | "claudeAgent" | "antigravity" | "opencode";
  /** What the stand-in shell does when it is given the vendor's script. */
  readonly script?: (id: string) => Json;
  /** A CLI already there. */
  readonly present?: Json;
  readonly config?: Json;
}

const installs =
  (name: string, scenario: Json, change: Json = {}) =>
  (id: string): Json => ({
    installs: [{ path: NodePath.join(folder(id), name), scenario }],
    ...change,
  });

const codexCli = { version: "codex-cli 0.159.0" };
const instances: Record<string, Instance> = {
  codexInstalls: { driver: "codex", script: installs("codex.exe", codexCli) },
  codexThere: { driver: "codex", script: () => ({ exit: 9 }), present: codexCli },
  codexSlow: { driver: "codex", script: () => ({ sleepMs: 30_000 }) },
  claudeFails: { driver: "claudeAgent", script: () => ({ exit: 3 }) },
  claudeNothing: { driver: "claudeAgent", script: () => ({}) },
  claudeBroken: {
    driver: "claudeAgent",
    script: installs("claude.exe", { version: "2.1.301", versionExit: 2 }),
  },
  // Antigravity only succeeds here: after a failed script Node downloads its own.
  antigravityInstalls: {
    driver: "antigravity",
    script: installs("agy.exe", { version: "1.5.30" }),
  },
  codexCustom: {
    driver: "codex",
    config: { binaryPath: NodePath.join(run, "elsewhere", "codex.exe") },
  },
  codexManaged: { driver: "codex", config: { setupMode: "managed" } },
  opencode: { driver: "opencode" },
};

const cliName = { codex: "codex.exe", claudeAgent: "claude.exe", antigravity: "agy.exe" };

/** Sets every stand-in up afresh, so that both servers start from the same files. */
function prepare() {
  NodeFS.rmSync(NodePath.join(run, "fakes"), { recursive: true, force: true });
  for (const [id, instance] of Object.entries(instances)) {
    NodeFS.mkdirSync(folder(id), { recursive: true });
    NodeFS.copyFileSync(fakeBin!, shell(id));
    // Without a scenario of its own a shell fails, so no case can pass by accident.
    NodeFS.writeFileSync(
      shell(id).replace(/exe$/, "scenario.json"),
      JSON.stringify(instance.script?.(id) ?? { exit: 7 }),
    );
    if (instance.present !== undefined && instance.driver !== "opencode") {
      const program = NodePath.join(folder(id), cliName[instance.driver]);
      NodeFS.copyFileSync(fakeBin!, program);
      NodeFS.writeFileSync(
        program.replace(/exe$/, "scenario.json"),
        JSON.stringify(instance.present),
      );
    }
  }
}

const settings = {
  enableProviderUpdateChecks: false,
  providerInstances: Object.fromEntries(
    Object.entries(instances).map(([id, instance]) => [
      id,
      {
        driver: instance.driver,
        enabled: false,
        config: { ...instance.config },
        environment: Object.entries({
          // The stand-in shell is the only one here, so no real script can run.
          PATH: folder(id),
          USERPROFILE: emptyHome,
          LOCALAPPDATA: emptyHome,
          HOME: emptyHome,
        }).map(([name, value]) => ({ name, value, sensitive: false })),
      },
    ]),
  ),
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

function normaliser() {
  const ids = new Map<string, string>();
  return (value: unknown): unknown =>
    JSON.parse(
      (JSON.stringify(value) ?? "null").replace(
        /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
        (id) => {
          if (!ids.has(id)) ids.set(id, `<id-${ids.size + 1}>`);
          return ids.get(id)!;
        },
      ),
    );
}

/** How the stand-in shell was run. */
function journal(id: string): unknown[] {
  const file = shell(id).replace(/exe$/, "log.jsonl");
  if (!NodeFS.existsSync(file)) return [];
  return NodeFS.readFileSync(file, "utf8")
    .split("\n")
    .filter((line) => line.length > 0)
    .map((line) => JSON.parse(line) as Json)
    .filter((entry) => entry.args !== undefined)
    .map((entry) => ({ args: entry.args, cwd: entry.cwd }));
}

async function see(kind: Kind): Promise<Record<string, unknown>> {
  prepare();
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  const server = await start(kind, 0);
  const seen: Record<string, unknown> = {};
  const normalise = normaliser();
  try {
    const socket = await connect(server);
    const call = async (name: string, method: string, payload: Json) => {
      const reply = await socket.call(`provider.install.${method}`, payload);
      seen[name] = normalise(outcomeOf(reply, (value) => value));
      return reply;
    };
    const streams = new Map<string, number>();
    const states = (id: string) => socket.events(streams.get(id)!) as Array<Json>;
    const watch = async (id: string) => {
      streams.set(id, socket.send("provider.install.subscribe", { instanceId: id }));
      await socket.until(streams.get(id)!, (queue) => queue.length > 0, `${id} state`);
    };
    const finish = async (id: string) => {
      await socket.until(
        streams.get(id)!,
        (queue) => ["succeeded", "failed", "cancelled"].includes(String(queue.at(-1)?.phase)),
        `${id} end`,
      );
      await sleep(500);
      seen[`${id}: states`] = normalise(states(id));
      seen[`${id}: shell`] = journal(id);
    };
    const begin = async (id: string) => {
      await watch(id);
      await call(`${id}: start`, "start", { instanceId: id });
    };

    // One driver runs one install at a time, so each ends before the next starts.
    for (const id of [
      "codexInstalls",
      "codexThere",
      "claudeFails",
      "claudeNothing",
      "claudeBroken",
      "antigravityInstalls",
    ]) {
      await begin(id);
      await finish(id);
    }

    await begin("codexSlow");
    await sleep(1_500);
    const operation = String(states("codexSlow").at(-1)!.operationId);
    await call("codexSlow: starting again", "start", { instanceId: "codexSlow" });
    await call("codexSlow: another environment", "start", { instanceId: "codexThere" });
    await call("codexSlow: cancel another", "cancel", {
      instanceId: "codexSlow",
      operationId: "other",
    });
    await call("codexSlow: cancel", "cancel", { instanceId: "codexSlow", operationId: operation });
    await finish("codexSlow");

    for (const id of ["codexCustom", "opencode", "absent"]) {
      await call(`${id}: start`, "start", { instanceId: id });
    }
    await call("codexInstalls: remove", "remove", { instanceId: "codexInstalls" });
    await call("payload refused", "cancel", { instanceId: "codexInstalls" });
    const absent = socket.send("provider.install.subscribe", { instanceId: "opencode" });
    await socket.until(absent, (queue) => queue.length > 0, "opencode stream");
    seen["watch opencode"] = normalise(
      outcomeOf(socket.events(absent)[0] as Json, (value) => value),
    );
    socket.close();
    return seen;
  } finally {
    await server.stop();
  }
}

const node = await see("node");
const rust = await see("rust");
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])?.slice(0, 900)}\n  rust=${JSON.stringify(rust[name])?.slice(0, 900)}`,
    );
  }
}
console.log(`Provider install socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
