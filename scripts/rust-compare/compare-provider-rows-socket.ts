#!/usr/bin/env node
// Compares the provider rows both servers send a fresh home, field by field, for
// the agents the Rust server has. The other agents come after v0.2; their rows
// are named, not compared. No provider program is installed there: the names on
// PATH are stand-ins.
//
//   node scripts/rust-compare/compare-provider-rows-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf, sleep } = openWorkspace("provider-rows");

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

/** Times are the run's own; the folders differ only in the state folder's name. */
const normalise = (kind: Kind, value: unknown): unknown =>
  JSON.parse(
    JSON.stringify(value, (key, part: unknown) =>
      key === "checkedAt" && typeof part === "string" ? "<time>" : part,
    )
      .split(JSON.stringify(stateOf(kind)).slice(1, -1))
      .join("<state>"),
  );

async function see(kind: Kind): Promise<Array<Json>> {
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({ enableProviderUpdateChecks: false }),
  );
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    await socket.call("server.refreshProviders", {});
    await sleep(3_000);
    const reply = outcomeOf(await socket.call("server.getConfig", {}), (value) => value) as {
      success: { providers: Array<Json> };
    };
    socket.close();
    return normalise(kind, reply.success.providers) as Array<Json>;
  } finally {
    await server.stop();
  }
}

const supported = ["codex", "claudeAgent", "opencode", "antigravity"];
const all = await see("node");
const node = all.filter((row) => supported.includes(String(row.driver)));
const rust = await see("rust");
for (const row of all.filter((row) => !node.includes(row))) {
  console.log(`LATER   ${String(row.instanceId)} is not in this server yet`);
}
let passed = 0;
let failed = 0;
const check = (name: string, left: unknown, right: unknown) => {
  try {
    NodeAssert.deepStrictEqual(right, left);
    passed += 1;
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(left)?.slice(0, 600)}\n  rust=${JSON.stringify(right)?.slice(0, 600)}`,
    );
  }
};
check(
  "rows in order",
  node.map((row) => row.instanceId),
  rust.map((row) => row.instanceId),
);
for (const row of node) {
  const other = rust.find((entry) => entry.instanceId === row.instanceId);
  if (other === undefined) {
    failed += 1;
    console.log(`MISSING ${String(row.instanceId)}\n  node=${JSON.stringify(row).slice(0, 2000)}`);
    continue;
  }
  for (const field of new Set([...Object.keys(row), ...Object.keys(other)])) {
    check(`${String(row.instanceId)} ${field}`, row[field], other[field]);
  }
}
console.log(`Provider rows socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
