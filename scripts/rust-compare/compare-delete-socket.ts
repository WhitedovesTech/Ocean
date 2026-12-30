#!/usr/bin/env node
// Archives one chat and deletes another on the Node server and the Rust server
// over their real sockets, each chat with a shell, a preview tab, an uploaded
// file and a scheduled task, and compares what is left of them.
//
//   node scripts/rust-compare/compare-delete-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args, outcomeOf, sleep, project } = openWorkspace("delete");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

const image = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]);

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

const filesUnder = (folder: string): string[] =>
  NodeFS.existsSync(folder) ? NodeFS.readdirSync(folder).toSorted() : [];

const running = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

// Node's database is named for its version; the other one here is its owner lock.
function database(kind: Kind) {
  const state = stateOf(kind);
  const name = ["statev2.sqlite", "state.sqlite"].find((file) =>
    NodeFS.existsSync(NodePath.join(state, file)),
  );
  if (!name) throw new Error(`${kind} has no database in ${state}`);
  return new NodeSqlite.DatabaseSync(NodePath.join(state, name), { timeout: 5_000 });
}

const TABLES = [
  "orchestration_v2_turn_item_positions",
  "orchestration_v2_projection_turn_items",
  "orchestration_v2_projection_messages",
  "orchestration_v2_projection_nodes",
  "orchestration_v2_projection_runs",
  "orchestration_v2_projection_subagents",
  "orchestration_v2_projection_runtime_requests",
  "orchestration_v2_projection_plans",
  "orchestration_v2_projection_provider_threads",
  "orchestration_v2_projection_checkpoints",
];

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const record = (name: string, value: unknown) => steps.push([name, value]);
  if (kind === "node") {
    NodeFS.mkdirSync(stateOf(kind), { recursive: true });
    NodeFS.writeFileSync(NodePath.join(stateOf(kind), "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, port)).stop();
    NodeFS.writeFileSync(NodePath.join(stateOf(kind), "settings.json"), settings);
  }
  const server = await start(kind, port);
  const shells: number[] = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = outcomeOf(await socket.call(tag, payload), (value) => value) as {
        success?: Json;
        failure?: string;
        error?: unknown;
      };
      if (!("success" in reply)) throw new Error(`${kind} ${tag}: ${JSON.stringify(reply)}`);
      return reply.success as Json;
    };

    const upload = async (name: string, type = "image", mimeType = "image/png") => {
      const link = (await call("attachments.createUploadUrl", {
        type,
        name,
        mimeType,
        sizeBytes: image.length,
      })) as { attachmentId: string; uploadUrl?: string; relativeUrl?: string };
      const url = link.uploadUrl ?? link.relativeUrl!;
      const response = await fetch(new URL(url, `http://127.0.0.1:${server.port}`), {
        method: "POST",
        headers: { "content-type": mimeType },
        body: image,
      });
      if (!response.ok) throw new Error(`${kind} upload failed: ${response.status}`);
      return { type, id: link.attachmentId, name, mimeType, sizeBytes: image.length };
    };

    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });

    const settled = async (threadId: string) => {
      const deadline = Date.now() + 60_000;
      for (;;) {
        const found = (await call("orchestration.getThreadProjection", { threadId })) as {
          runs: Array<{ status: string }>;
        };
        if (found.runs.length === 1 && found.runs[0]!.status === "completed") {
          // The checkpoint and the session's last updates follow the run.
          await sleep(1_500);
          return;
        }
        if (Date.now() > deadline) throw new Error(`${kind} ${threadId} did not finish`);
        await sleep(200);
      }
    };

    const threads = ["archived", "deleted"] as const;
    const pids = new Map<string, number>();
    for (const threadId of threads) {
      await call("orchestration.launchThread", {
        commandId: `launch-${threadId}`,
        threadId,
        projectId: "p1",
        title: `Chat ${threadId}`,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: {
          messageId: `m-${threadId}`,
          text: `look ${threadId}`,
          attachments: [
            await upload(`${threadId}.png`),
            await upload(`${threadId}.ipynb`, "file", "application/x-ipynb+json"),
          ],
        },
      });
      await settled(threadId);

      const target = { threadId, terminalId: "term-1" };
      const opened = (await call("terminal.open", {
        ...target,
        cwd: project,
        cols: 100,
        rows: 30,
        env: { OCEAN_TERMINAL_SHELL: "cmd.exe" },
      })) as unknown as { pid: number };
      pids.set(threadId, opened.pid);
      shells.push(opened.pid);
      // Let the shell print its banner before typing.
      await sleep(1_500);
      await call("terminal.write", { ...target, data: "echo OCEAN_^KEPT\r" });
      await call("preview.open", { threadId, url: "http://localhost:4321/" });
    }
    // Terminal history is written a moment after the output.
    await sleep(1_500);

    const db = database(kind);
    const addTask = db.prepare(
      `INSERT INTO scheduled_tasks (task_id, title, prompt, enabled, schedule_json, project_id,
         thread_id, workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode,
         created_by, creation_source, created_at, updated_at, last_run_status, run_count)
       VALUES (?, 't', 'p', 0, '{}', 'p1', ?, '{}', '{}', 'full-access', 'default',
         'user', 'web', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', 'idle', 0)`,
    );
    for (const threadId of threads) addTask.run(`task-${threadId}`, threadId);

    const count = (sql: string, threadId: string) =>
      (db.prepare(sql).get(threadId) as { n: number }).n;
    const attachmentFolder = NodePath.join(stateOf(kind), "attachments");
    const storedFor = (threadId: string) =>
      filesUnder(attachmentFolder).filter((name) => name.startsWith(`${threadId}-`));
    // Text an earlier release read out of the file: versions 2 to 12 and the
    // plain one go with it; the others are not its extracts.
    for (const threadId of threads) {
      const file = storedFor(threadId).find((name) => name.endsWith(".ipynb"));
      if (!file) throw new Error(`${kind} stored no file for ${threadId}`);
      for (const suffix of [".txt", "-v1.txt", "-v2.txt", "-v12.txt", "-v13.txt"]) {
        NodeFS.writeFileSync(NodePath.join(attachmentFolder, `${file}${suffix}`), "text");
      }
    }
    const attachmentsOf = (threadId: string) =>
      storedFor(threadId)
        .map((name) =>
          name.replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/, "<id>"),
        )
        .toSorted();
    const historyOf = (threadId: string) =>
      filesUnder(NodePath.join(stateOf(kind), "logs", "terminals")).filter((name) =>
        name.startsWith(`terminal_${Buffer.from(threadId).toString("base64url")}`),
      ).length;
    const observe = async (name: string) => {
      for (const threadId of threads) {
        record(`${name}: ${threadId}`, {
          shellRuns: running(pids.get(threadId)!),
          history: historyOf(threadId),
          previewTabs: ((await call("preview.list", { threadId })) as { sessions: unknown[] })
            .sessions.length,
          attachments: attachmentsOf(threadId),
          scheduledTasks: count(
            "SELECT COUNT(*) AS n FROM scheduled_tasks WHERE thread_id = ?",
            threadId,
          ),
          title: (
            db
              .prepare("SELECT title FROM orchestration_v2_projection_threads WHERE thread_id = ?")
              .get(threadId) as { title: string }
          ).title,
          rows: Object.fromEntries(
            TABLES.map((table) => [
              table,
              count(`SELECT COUNT(*) AS n FROM ${table} WHERE thread_id = ?`, threadId),
            ]),
          ),
          events: db
            .prepare(
              `SELECT event_type AS type, COUNT(*) AS n FROM orchestration_events
               WHERE stream_id = ? GROUP BY event_type ORDER BY event_type`,
            )
            .all(threadId),
          effects: db
            .prepare(
              `SELECT effect_type AS type, status, COUNT(*) AS n FROM orchestration_v2_effect_outbox
               WHERE thread_id = ? GROUP BY effect_type, status ORDER BY effect_type, status`,
            )
            .all(threadId),
        });
      }
    };
    await observe("before");

    const idle = async () => {
      const deadline = Date.now() + 40_000;
      while (
        (
          db
            .prepare(
              `SELECT COUNT(*) AS n FROM orchestration_v2_effect_outbox
               WHERE status IN ('pending', 'running')`,
            )
            .get() as { n: number }
        ).n > 0 &&
        Date.now() < deadline
      ) {
        await sleep(200);
      }
      await sleep(1_000);
    };
    await call("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "archive",
      threadId: "archived",
    });
    await idle();
    await observe("after the archive");
    await call("orchestration.dispatchCommand", {
      type: "thread.delete",
      commandId: "delete",
      threadId: "deleted",
    });
    await idle();
    await observe("after the delete");
    db.close();
    socket.close();
  } finally {
    await server.stop();
    // A server that left one of its shells behind: end only those it reported.
    for (const pid of shells) if (running(pid)) process.kill(pid);
  }
  return steps;
}

const node = await ask("node", 4987);
const rust = await ask("rust", 4988);
const failed = compareSteps("Delete", node, rust, args.includes("--show"));
try {
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
} catch (error) {
  // A program a killed server left suspended can still hold the folder.
  console.log(`Left ${run} behind: ${String(error)}`);
}
if (failed > 0) process.exit(1);
