#!/usr/bin/env node
// Which chats settle on their own: the Node server and the Rust server each
// make the same chats, are stopped, have the chats aged in their database,
// and are started again.
//
//   node scripts/rust-compare/compare-settlement-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("settlement");
const { run, args, sleep, start, connect, outcomeOf } = workspace;

/** The chats, and what is done to each before the server stops. */
const CHATS: Record<string, ReadonlyArray<Record<string, unknown>>> = {
  idle: [],
  recent: [],
  pinned: [{ type: "thread.pin" }],
  snoozed: [{ type: "thread.snooze", snoozedUntil: "2099-01-01T00:00:00.000Z" }],
  unsettled: [{ type: "thread.settle" }, { type: "thread.unsettle", reason: "user" }],
  disabled: [{ type: "thread.auto-settle.set", enabled: false }],
  archived: [{ type: "thread.archive" }],
};

const TABLES = [
  "orchestration_v2_projection_threads",
  "orchestration_v2_projection_runs",
  "orchestration_v2_projection_messages",
  "orchestration_v2_projection_turn_items",
];

/** Chats made apart from the others: in a project that settles nothing, and one waiting on an answer. */
const APART = [
  { threadId: "off", projectId: "off", text: "go" },
  { threadId: "asking", projectId: "p1", text: "ask a question and keep this turn open" },
];

/** Makes everything stored of these chats a month old. */
function age(database: string) {
  const db = new NodeSqlite.DatabaseSync(database);
  const old = new Date(Date.now() - 30 * 24 * 60 * 60 * 1_000).toISOString().slice(0, 10);
  for (const table of TABLES) {
    const columns = db
      .prepare(`SELECT name, hidden FROM pragma_table_xinfo('${table}')`)
      .all()
      .filter((column) => column["hidden"] === 0)
      .map((column) => String(column["name"]));
    for (const row of db.prepare(`SELECT rowid AS id, * FROM ${table}`).all()) {
      if (row["thread_id"] === "recent") continue;
      for (const column of columns) {
        const value = row[column];
        if (typeof value !== "string") continue;
        const aged = value.replace(/\d{4}-\d{2}-\d{2}(T\d{2}:)/g, (_, time) =>
          value.includes("2099-") ? `2099-01-01${time}` : `${old}${time}`,
        );
        if (aged !== value) {
          db.prepare(`UPDATE ${table} SET ${column} = ? WHERE rowid = ?`).run(aged, row["id"]!);
        }
      }
    }
  }
  db.close();
}

async function ask(kind: Kind) {
  const settings = { sidebarAutoSettleAfterDays: 3 };
  const agent = await openAgent(workspace, kind, { threads: Object.keys(CHATS), settings });
  for (const [threadId, commands] of Object.entries(CHATS)) {
    for (const [index, command] of commands.entries()) {
      await agent.call("orchestration.dispatchCommand", {
        ...command,
        threadId,
        commandId: `${threadId}-${index}`,
        createdBy: "user",
        creationSource: "web",
      });
    }
  }
  const folder = NodePath.join(run, `${kind}-off`);
  NodeFS.mkdirSync(folder, { recursive: true });
  await agent.call("projects.mutate", {
    type: "project.create",
    commandId: "p-off",
    projectId: "off",
    title: "off",
    workspaceRoot: folder,
  });
  const switched = await agent.call("server.updateSettings", {
    patch: { projectSettingsOverrides: { off: { sidebarAutoSettleAfterDays: null } } },
  });
  if (!(switched as { success?: unknown }).success) {
    throw new Error(`${kind}: the project setting was refused: ${JSON.stringify(switched)}`);
  }
  for (const { threadId, projectId, text } of APART) {
    await agent.call("orchestration.launchThread", {
      commandId: `l-${threadId}`,
      threadId,
      projectId,
      title: threadId,
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: `m-${threadId}`, text, attachments: [] },
    });
  }
  // Their turns end, or ask their question.
  await sleep(8_000);
  await agent.close();
  age(
    NodePath.join(
      run,
      kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
      "statev2.sqlite",
    ),
  );
  const server = await start(kind, 0);
  const socket = await connect(server);
  try {
    const read = async (threadId: string) => {
      const answer = outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId }),
        (value) => value,
      ) as {
        success?: {
          thread: {
            settledOverride: string | null;
            settledAt: string | null;
            pinnedAt: string | null;
          };
        };
      };
      const thread = answer.success?.thread;
      return thread === undefined
        ? answer
        : {
            settledOverride: thread.settledOverride,
            // Settled from the last activity, which was a month ago.
            settledLongAgo:
              Boolean(thread.settledAt) &&
              Date.now() - Date.parse(thread.settledAt!) > 20 * 24 * 60 * 60 * 1_000,
            // Absent until something sets it.
            pinned: Boolean(thread.pinnedAt),
          };
    };
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      const idle = (await read("idle")) as { settledOverride?: string | null };
      if (idle.settledOverride === "settled") break;
      await sleep(500);
    }
    // The rest of the same pass.
    await sleep(5_000);
    const steps: Array<[string, unknown]> = [];
    const all = [...Object.keys(CHATS), ...APART.map((chat) => chat.threadId)];
    for (const threadId of all) steps.push([threadId, await read(threadId)]);
    return steps;
  } finally {
    socket.close();
    await server.stop();
  }
}

const node = await ask("node");
NodeFS.rmSync(NodePath.join(run, "rust-state"), { recursive: true, force: true });
const rust = await ask("rust");
if (args.includes("--show")) console.log(JSON.stringify(node));
const failed = compareSteps("settlement", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
