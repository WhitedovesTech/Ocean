#!/usr/bin/env node
// Asks the Node server and the Rust server how large their database is and how
// much of it is free, and checks each answer against its own file's pragmas:
// a new database, an old one without incremental auto_vacuum that holds freed
// pages, and a state folder other than `userdata`, which says nothing. The Rust server
// cannot reclaim the space, and says so without offering a command.
//
//   node scripts/rust-compare/compare-database-storage-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf } = openWorkspace("database-storage");

const stateOf = (kind: Kind) => NodePath.join(run, kind, "userdata");
const flags = (kind: Kind) => (kind === "rust" ? ["--state-dir", stateOf("rust")] : []);
const settings = JSON.stringify({
  providers: { codex: { enabled: false }, claudeAgent: { enabled: false } },
});

const open = (kind: Kind, readOnly: boolean) =>
  new NodeSqlite.DatabaseSync(NodePath.join(stateOf(kind), "statev2.sqlite"), { readOnly });

function pages(kind: Kind) {
  const database = open(kind, true);
  const read = (name: string) =>
    Number(Object.values(database.prepare(`PRAGMA ${name}`).get()!)[0]);
  const size = read("page_size");
  const found = {
    databaseBytes: read("page_count") * size,
    reclaimableBytes: read("freelist_count") * size,
    incrementalVacuumEnabled: read("auto_vacuum") === 2,
  };
  database.close();
  return found;
}

/** An old install: no auto_vacuum, and the pages of a dropped table still in the file. */
function age(kind: Kind) {
  const database = open(kind, false);
  database.exec("PRAGMA journal_mode=DELETE; PRAGMA auto_vacuum=0; VACUUM;");
  database.exec("CREATE TABLE junk (body BLOB)");
  const insert = database.prepare("INSERT INTO junk VALUES (zeroblob(65536))");
  for (let index = 0; index < 100; index += 1) insert.run();
  database.exec("DROP TABLE junk; PRAGMA journal_mode=WAL;");
  database.close();
}

async function ask(kind: Kind, env: Record<string, string> = {}) {
  const server = await start(kind, 0, flags(kind), env);
  try {
    const socket = await connect(server);
    const stream = socket.send("server.getDatabaseStorage", {});
    const [status] = await socket.until(stream, (queue) => queue.length > 0, "status");
    const reclaim = outcomeOf(
      await socket.call("server.reclaimDatabaseSpace", {}),
      (value) => value,
    );
    socket.close();
    return { status: status as Json | null, reclaim };
  } finally {
    await server.stop();
  }
}

async function see(kind: Kind): Promise<Record<string, unknown>> {
  const state = stateOf(kind);
  // Each server makes its database on a first start. The Rust server makes the
  // state folder itself, but not what is above it.
  NodeFS.mkdirSync(NodePath.dirname(state), { recursive: true });
  if (kind === "rust") await (await start(kind, 0, flags(kind))).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  if (kind === "node") await (await start(kind, 0)).stop();
  const seen: Record<string, unknown> = {};
  const look = async (when: string) => {
    const { status, reclaim } = await ask(kind);
    const file = pages(kind);
    seen[`${when}: reported`] = status && {
      sizeMatchesFile: status.databaseBytes === file.databaseBytes,
      freeMatchesFile: status.reclaimableBytes === file.reclaimableBytes,
      incrementalMatchesFile: status.incrementalVacuumEnabled === file.incrementalVacuumEnabled,
      incrementalVacuumEnabled: status.incrementalVacuumEnabled,
      canReclaim: status.canReclaim,
      hasFreePages: (status.reclaimableBytes as number) > 1024 ** 2,
      fields: Object.keys(status).toSorted(),
    };
    seen[`${when}: command`] = status?.compactCommand;
    seen[`${when}: reclaim`] = reclaim;
  };
  await look("new database");
  age(kind);
  await look("old database");
  return seen;
}

const node = await see("node");
const rust = await see("rust");
let passed = 0;
let failed = 0;
let known = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    // Postponed: the Rust server has no repair, so it names no command and
    // refuses in its own words, with Node's error type.
    if (name.endsWith(": command")) {
      NodeAssert.ok(String(node[name]).includes("doctor"));
      NodeAssert.equal(rust[name], "");
      known += 1;
    } else if (name.endsWith(": reclaim")) {
      const tag = (value: unknown) => JSON.stringify(value).match(/"_tag":"(\w+Error)"/)?.[1];
      NodeAssert.equal(tag(rust[name]), tag(node[name]));
      NodeAssert.equal(tag(rust[name]), "DatabaseReclaimError");
      NodeAssert.ok(JSON.stringify(rust[name]).includes("not available on this server"));
      known += 1;
    } else {
      NodeAssert.deepStrictEqual(rust[name], node[name]);
      passed += 1;
    }
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])?.slice(0, 700)}\n  rust=${JSON.stringify(rust[name])?.slice(0, 700)}`,
    );
  }
}

// Node reports only the database `ocean doctor` would repair: the one in the
// base folder's `userdata`. Every Node server here runs on exactly that, so
// this half is checked on the Rust server alone.
await (await start("rust", 0)).stop();
NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
const elsewhere = await start("rust", 0);
try {
  const socket = await connect(elsewhere);
  const stream = socket.send("server.getDatabaseStorage", {});
  const [status] = await socket.until(stream, (queue) => queue.length > 0, "status");
  socket.close();
  if (status === null) passed += 1;
  else {
    failed += 1;
    console.log(`DIFFER  state folder other than userdata reported ${JSON.stringify(status)}`);
  }
} finally {
  await elsewhere.stop();
}
console.log(
  `Database storage socket comparison: ${passed} passed, ${failed} failed, ${known} known differences.`,
);
process.exitCode = failed === 0 ? 0 : 1;
