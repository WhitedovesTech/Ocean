#!/usr/bin/env node
// Which chats settle on their own: the Node server and the Rust server each
// make the same chats, then have them aged in their database while running,
// so turns, a terminal's program and a delegated task are still under way.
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
const { run, args, sleep, project } = workspace;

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

/**
 * Chats in worktrees of a project with a settle script: two share one, which
 * then runs it once, and one shares with a pinned chat, which holds it.
 */
const TIDIED = [
  { threadId: "tidy-a", worktree: "shared" },
  { threadId: "tidy-b", worktree: "shared" },
  { threadId: "tidy-c", worktree: "held" },
  { threadId: "tidy-pinned", worktree: "held" },
];

/** Makes everything stored of these chats a month old. */
function age(database: string) {
  const db = new NodeSqlite.DatabaseSync(database);
  db.exec("PRAGMA busy_timeout = 10000");
  // A sweep sees every chat old or none of them.
  db.exec("BEGIN IMMEDIATE");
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
  db.exec("COMMIT");
  db.close();
}

const env = { OCEAN_TERMINAL_SHELL: "cmd.exe" };

async function ask(kind: Kind) {
  const settings = { sidebarAutoSettleAfterDays: 3 };
  const agent = await openAgent(workspace, kind, {
    // "delegating" comes last, so its turn still runs when it delegates.
    threads: [...Object.keys(CHATS), "shell", "working", "delegating"],
    held: ["working"],
    late: ["delegating"],
    settings,
  });
  try {
    const session = await agent.open(agent.tokenOf("delegating"));
    const delegated = await session.tool("delegate_task", {
      task: "keep this turn open",
    } as never);
    const child = (
      delegated.body as { result?: { structuredContent?: { childThreadId?: string } } }
    ).result?.structuredContent?.childThreadId;
    if (child === undefined) {
      throw new Error(`${kind}: nothing was delegated: ${JSON.stringify(delegated.body)}`);
    }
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
    const worktree = (name: string) => NodePath.join(run, `${kind}-wt-${name}`);
    for (const name of new Set(TIDIED.map((chat) => chat.worktree))) {
      NodeFS.mkdirSync(worktree(name), { recursive: true });
    }
    const tidyFolder = NodePath.join(run, `${kind}-tidy`);
    NodeFS.mkdirSync(tidyFolder, { recursive: true });
    await agent.call("projects.mutate", {
      type: "project.create",
      commandId: "p-tidy",
      projectId: "tidy",
      title: "tidy",
      workspaceRoot: tidyFolder,
    });
    const script = {
      id: "tidy",
      name: "tidy",
      command: "echo tidy >> settled.log",
      icon: "play",
      runOnWorktreeCreate: false,
      runOnSettle: true,
    };
    const switched = await agent.call("server.updateSettings", {
      patch: {
        projectSettingsOverrides: {
          off: { sidebarAutoSettleAfterDays: null },
          tidy: { defaultProjectScripts: [script] },
        },
      },
    });
    if (!(switched as { success?: unknown }).success) {
      throw new Error(`${kind}: the project setting was refused: ${JSON.stringify(switched)}`);
    }
    for (const chat of TIDIED) {
      await agent.call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create-${chat.threadId}`,
        threadId: chat.threadId,
        projectId: "tidy",
        title: chat.threadId,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: worktree(chat.worktree),
        createdBy: "user",
        creationSource: "web",
      });
    }
    await agent.call("orchestration.dispatchCommand", {
      type: "thread.pin",
      commandId: "pin-tidy",
      threadId: "tidy-pinned",
      createdBy: "user",
      creationSource: "web",
    });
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
    // A shell that runs nothing closes when its chat settles.
    const atRest = { threadId: "idle", terminalId: "term-1" };
    await agent.call("terminal.open", { ...atRest, cwd: project, cols: 100, rows: 30, env });
    const terminal = { threadId: "shell", terminalId: "term-1" };
    await agent.call("terminal.open", {
      ...terminal,
      cwd: project,
      cols: 100,
      rows: 30,
      env,
    });
    await sleep(1_500);
    // Ends by itself, should the server leave it behind.
    await agent.call("terminal.write", { ...terminal, data: "ping -n 120 127.0.0.1\r" });
    // The turns that end have ended, and the program has been noticed.
    await sleep(12_000);
    age(
      NodePath.join(
        run,
        kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
        "statev2.sqlite",
      ),
    );
    const read = async (threadId: string) => {
      const answer = (await agent.call("orchestration.getThreadProjection", { threadId })) as {
        success?: {
          thread: {
            settledOverride?: string | null;
            settledAt?: string | null;
            pinnedAt?: string | null;
          };
        };
      };
      const thread = answer.success?.thread;
      return thread === undefined
        ? answer
        : {
            settledOverride: thread.settledOverride ?? null,
            // Settled from the last activity, which was a month ago.
            settledLongAgo:
              Boolean(thread.settledAt) &&
              Date.now() - Date.parse(thread.settledAt!) > 20 * 24 * 60 * 60 * 1_000,
            // Absent until something sets it.
            pinned: Boolean(thread.pinnedAt),
          };
    };
    // Each server looks once a minute.
    const deadline = Date.now() + 90_000;
    while (Date.now() < deadline) {
      const idle = (await read("idle")) as { settledOverride?: string | null };
      if (idle.settledOverride === "settled") break;
      await sleep(1_000);
    }
    // The rest of the same pass.
    await sleep(5_000);
    const steps: Array<[string, unknown]> = [];
    const all = [
      ...Object.keys(CHATS),
      ...APART.map((chat) => chat.threadId),
      "shell",
      "working",
      "delegating",
    ];
    for (const threadId of all) steps.push([threadId, await read(threadId)]);
    steps.push(["the delegated child", await read(child)]);
    for (const [name, target] of [
      ["the settled chat's idle shell", atRest],
      ["the open chat's busy shell", terminal],
    ] as const) {
      const written = (await agent.call("terminal.write", { ...target, data: "\r" })) as {
        success?: unknown;
      };
      steps.push([name, written.success === undefined ? "closed" : "open"]);
    }
    // The scripts run one after another, in a shell that takes a moment.
    await sleep(8_000);
    for (const chat of TIDIED) steps.push([chat.threadId, await read(chat.threadId)]);
    for (const name of new Set(TIDIED.map((chat) => chat.worktree))) {
      const log = NodePath.join(worktree(name), "settled.log");
      const text = NodeFS.existsSync(log) ? NodeFS.readFileSync(log, "latin1") : "";
      // PowerShell writes two bytes a character.
      steps.push([`scripts run in ${name}`, text.replaceAll("\0", "").split("tidy").length - 1]);
    }
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
const rust = await ask("rust");
if (args.includes("--show")) console.log(JSON.stringify(node));
const failed = compareSteps("settlement", node, rust, args.includes("--show"));
// A settle script's shell can outlive the server that was killed, and Windows
// then keeps its folder until this process ends.
try {
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 5, retryDelay: 500 });
} catch (error) {
  console.log(`left behind: ${run} (${String(error)})`);
}
if (failed > 0) process.exit(1);
