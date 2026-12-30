#!/usr/bin/env node
// Starts both servers on a settings.json an older build saved, with the
// `providers` map, and compares what each sends a client and writes back.
//
//   node scripts/rust-compare/compare-provider-settings-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf } = openWorkspace("provider-settings");

// Stands for any program path a person had saved; it only fails.
const saved = NodePath.join(run, "saved-codex.cmd");
NodeFS.writeFileSync(saved, "@echo off\r\nexit /b 1\r\n");

const CASES: ReadonlyArray<readonly [name: string, settings: Json]> = [
  [
    "a provider turned off in the old map",
    { providers: { claudeAgent: { enabled: false }, codex: { binaryPath: saved } } },
  ],
  [
    "old entries beside instances",
    {
      providers: {
        codex: { binaryPath: saved, homePath: "" },
        opencode: { enabled: true },
        cursor: { enabled: false },
        claudeAgent: { enabled: true },
        grok: { enabled: true },
        "not a driver": { enabled: false },
      },
      providerInstances: {
        claudeAgent: { driver: "claudeAgent", enabled: false },
        codex: { driver: "codex" },
        codex_off: { driver: "codex", enabled: true, config: { enabled: false } },
        other: { driver: "cursor", displayName: "Cursor", config: { enabled: true } },
      },
    },
  ],
  [
    "a switch kept inside an instance's config",
    {
      providerInstances: {
        codex: { driver: "codex", config: { enabled: false, binaryPath: saved } },
        claudeAgent: { driver: "claudeAgent", enabled: false, config: { enabled: true } },
      },
    },
  ],
];

// Node keeps the first `--base-dir` it is given, so its cases share one folder.
const stateOf = (kind: Kind, index: number) =>
  kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, `rust-${index}`);

/** What a client is told about providers, and the file left behind. */
async function see(kind: Kind, index: number, settings: Json) {
  const state = stateOf(kind, index);
  const argv = kind === "rust" ? ["--state-dir", state] : [];
  if (kind === "node") NodeFS.rmSync(NodePath.dirname(state), { recursive: true, force: true });
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0, argv)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  const file = NodePath.join(state, "settings.json");
  // Unlike the providers, this is read the same before and after any migration.
  NodeFS.writeFileSync(file, JSON.stringify({ ...settings, defaultThreadEnvMode: "worktree" }));
  const server = await start(kind, 0, argv);
  try {
    const socket = await connect(server);
    const reply = await socket.call("server.getSettings", {});
    const sent = outcomeOf(reply, (value) => value) as { success: Json };
    // A server that read some other file would agree with any other that did.
    NodeAssert.equal(
      sent.success.defaultThreadEnvMode,
      "worktree",
      `${kind} did not read the settings of case ${index + 1}`,
    );
    const written = JSON.parse(NodeFS.readFileSync(file, "utf8")) as Json;
    socket.close();
    return {
      sent: {
        providerInstances: sent.success.providerInstances,
        providers: sent.success.providers,
      },
      written: {
        providerInstances: written.providerInstances,
        providers: written.providers,
      },
    };
  } finally {
    await server.stop();
  }
}

let passed = 0;
let failed = 0;
for (const [index, [name, settings]] of CASES.entries()) {
  const node = await see("node", index, settings);
  const rust = await see("rust", index, settings);
  for (const part of ["sent", "written"] as const) {
    try {
      NodeAssert.deepStrictEqual(rust[part], node[part]);
      passed += 1;
      console.log(`SAME    ${name}: ${part}`);
    } catch {
      failed += 1;
      console.log(
        `DIFFER  ${name}: ${part}\n  node=${JSON.stringify(node[part])}\n  rust=${JSON.stringify(rust[part])}`,
      );
    }
  }
}
console.log(`Provider settings socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
