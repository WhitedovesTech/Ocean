#!/usr/bin/env node
// Damages a chat's database as an earlier Rust server did (a provider thread
// without an id, and the events that stored it), upgrades it as each server
// does, and compares what both then show.
//
//   node scripts/rust-compare/compare-blank-id-repair-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("blank-id-repair");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

const settings = (binaryPath: string) =>
  JSON.stringify({
    enableProviderUpdateChecks: false,
    providers: { claudeAgent: { binaryPath }, codex: { enabled: false } },
  });
const nodeState = NodePath.join(run, "node", "userdata");
NodeFS.mkdirSync(nodeState, { recursive: true });
NodeFS.writeFileSync(NodePath.join(nodeState, "settings.json"), settings(script));

interface Thread {
  readonly runs: ReadonlyArray<{ readonly status: string }>;
  readonly messages: ReadonlyArray<{ readonly text: string }>;
  readonly providerThreads: ReadonlyArray<{ readonly id: string }>;
}

const shown = async (kind: Kind) => {
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const reply = (await socket.call("orchestration.getThreadProjection", {
      threadId: "damaged",
    })) as { exit: { _tag: string; value?: Thread } };
    const thread = reply.exit.value!;
    socket.close();
    return [
      reply.exit._tag,
      thread.runs.map((entry) => entry.status),
      thread.messages.map((message) => message.text),
      thread.providerThreads.map((entry) => (entry.id === "" ? "blank" : "named")),
    ];
  } finally {
    await server.stop();
  }
};

// A chat with one turn, stored by the Node server.
{
  const server = await start("node", 0);
  const socket = await connect(server);
  const call = (tag: string, payload: Json) => socket.call(tag, payload);
  await call("projects.mutate", {
    type: "project.create",
    commandId: "p",
    projectId: "p1",
    title: "p1",
    workspaceRoot: project,
  });
  await call("orchestration.dispatchCommand", {
    type: "thread.create",
    commandId: "create",
    threadId: "damaged",
    projectId: "p1",
    title: "made up",
    modelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-4-6" },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    createdBy: "user",
    creationSource: "web",
  });
  await call("orchestration.dispatchCommand", {
    type: "message.dispatch",
    commandId: "send",
    threadId: "damaged",
    messageId: "m0",
    text: "hello",
    attachments: [],
    dispatchMode: { type: "start_immediately" },
    createdBy: "user",
    creationSource: "web",
  });
  for (const deadline = Date.now() + 45_000; Date.now() < deadline; await sleep(200)) {
    const reply = (await call("orchestration.getThreadProjection", { threadId: "damaged" })) as {
      exit: { value?: Thread };
    };
    if (reply.exit.value?.runs[0]?.status === "completed") break;
  }
  await sleep(1_500);
  socket.close();
  await server.stop();
}

// The row and the two events the earlier server wrote, on a database not yet repaired.
{
  const database = new NodeSqlite.DatabaseSync(NodePath.join(nodeState, "statev2.sqlite"));
  const copy = (table: string, where: string, change: (row: Json) => Json) => {
    const row = database.prepare(`SELECT * FROM ${table} WHERE ${where} LIMIT 1`).get() as Json;
    const changed = change({ ...row });
    const names = Object.keys(changed);
    database
      .prepare(
        `INSERT INTO ${table} (${names.join(",")}) VALUES (${names.map(() => "?").join(",")})`,
      )
      .run(...(Object.values(changed) as Array<string | number | null>));
  };
  const blanked = (payload: unknown) =>
    JSON.stringify({ ...(JSON.parse(String(payload)) as Json), id: "", appThreadId: null });
  copy("orchestration_v2_projection_provider_threads", "1", (row) => ({
    ...row,
    provider_thread_id: "",
    payload_json: blanked(row.payload_json),
  }));
  for (const number of [1, 2]) {
    copy("orchestration_events", "event_type = 'provider-thread.updated'", (row) => {
      const { sequence: _sequence, ...rest } = row;
      return {
        ...rest,
        event_id: `event:blank:${number}`,
        stream_version: 100_000 + number,
        payload_json: blanked(row.payload_json),
      };
    });
  }
  database.prepare("DELETE FROM effect_sql_migrations WHERE migration_id >= 179").run();
  database.close();
}

// The Rust server hands an older database to Node's command line, which upgrades it.
const upgrading = NodePath.join(run, "upgrading");
NodeFS.cpSync(NodePath.join(run, "node"), upgrading, { recursive: true });
NodeChildProcess.execFileSync(
  process.execPath,
  [
    NodePath.resolve("apps", "server", "dist", "bin.mjs"),
    "auth",
    "pairing",
    "list",
    "--base-dir",
    upgrading,
  ],
  { stdio: "ignore" },
);
const rustState = NodePath.join(run, "rust-state");
// Rust makes its own folder, which only its owner may open; the database goes into it.
await (await start("rust", 0)).stop();
for (const suffix of ["", "-wal", "-shm"]) {
  const name = `statev2.sqlite${suffix}`;
  const from = NodePath.join(upgrading, "userdata", name);
  NodeFS.rmSync(NodePath.join(rustState, name), { force: true });
  if (NodeFS.existsSync(from)) NodeFS.copyFileSync(from, NodePath.join(rustState, name));
}
NodeFS.writeFileSync(NodePath.join(rustState, "settings.json"), settings(wrapper));

const left = (state: string) => {
  const database = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"), {
    readOnly: true,
  });
  const count = (sql: string) => (database.prepare(sql).get() as { count: number }).count;
  const found = [
    count(
      "SELECT COUNT(*) AS count FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id = ''",
    ),
    count(
      "SELECT COUNT(*) AS count FROM orchestration_events WHERE json_extract(payload_json, '$.id') = ''",
    ),
  ];
  database.close();
  return found;
};

const node: Array<[string, unknown]> = [["shown", await shown("node")]];
node.push(["blank rows and events left", left(nodeState)]);
const rust: Array<[string, unknown]> = [["shown", await shown("rust")]];
rust.push(["blank rows and events left", left(rustState)]);
const healed = [...node, ...rust].every(
  ([name, value]) => name !== "blank rows and events left" || String(value) === "0,0",
);
console.log(`${healed ? "PASS" : "FAIL"} nothing blank is left on either server`);
process.exitCode = compareSteps("Blank id repair", node, rust, false) === 0 && healed ? 0 : 1;
