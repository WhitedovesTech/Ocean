#!/usr/bin/env node
// Moves threads between projects and folders, and turns a "No project" thread
// into a project, on the Node server and the Rust server over their real
// sockets, and compares the answers, the stored threads and their schedules.
//
//   node scripts/rust-compare/compare-thread-workspace-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf, sleep } = openWorkspace("moves");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});
const folders = NodePath.join(run, "folders");

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

function database(kind: Kind) {
  const state = stateOf(kind);
  const name = ["statev2.sqlite", "state.sqlite"].find((file) =>
    NodeFS.existsSync(NodePath.join(state, file)),
  );
  if (!name) throw new Error(`${kind} has no database in ${state}`);
  return new NodeSqlite.DatabaseSync(NodePath.join(state, name), { timeout: 5_000 });
}

async function ask(kind: Kind) {
  const base = kind === "node" ? NodePath.join(run, "node") : run;
  const steps: Array<[string, unknown]> = [];
  NodeFS.rmSync(folders, { recursive: true, force: true });
  for (const name of ["one", "two", "lost", "found", "elsewhere"]) {
    NodeFS.mkdirSync(NodePath.join(folders, name), { recursive: true });
  }
  if (kind === "node") {
    NodeFS.mkdirSync(stateOf(kind), { recursive: true });
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0)).stop();
  }
  NodeFS.writeFileSync(NodePath.join(stateOf(kind), "settings.json"), settings);
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const ids = new Map<string, string>();
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => {
          if (key === "cause") return undefined;
          if (typeof part !== "string") return part;
          if (/^\d{4}-\d\d-\d\dT/.test(part)) return "<time>";
          return part
            .replaceAll(base, "<base>")
            .replaceAll(run, "<base>")
            .replace(/\d{4}-\d\d-\d\d-/g, "<date>-")
            .replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, (id) => {
              if (!ids.has(id)) ids.set(id, `<id${ids.size}>`);
              return ids.get(id)!;
            });
        }),
      );
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const reply = await on.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
      return outcomeOf(reply, (value) => value) as {
        success?: { projectId?: string; cwd?: string };
      };
    };
    const projection = async (threadId: string) => {
      const reply = outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId }),
        (value) => value,
      ) as {
        success?: {
          thread: Json;
          runs: Array<{ status: string }>;
          providerSessions: Array<{ status: string }>;
        };
      };
      return reply.success;
    };
    /** Where the thread is, and what its provider session is doing. */
    const look = async (name: string, threadId: string) => {
      // A move ends the session, which the projection shows a moment later.
      await sleep(1_500);
      const found = await projection(threadId);
      steps.push([
        `thread ${name}`,
        found &&
          normalise({
            projectId: found.thread["projectId"],
            worktreePath: found.thread["worktreePath"],
            branch: found.thread["branch"],
            sessions: found.providerSessions.map((session) => session.status),
          }),
      ]);
    };
    const settled = async (threadId: string) => {
      const deadline = Date.now() + 60_000;
      for (;;) {
        const found = await projection(threadId);
        if (found?.runs.length === 1 && found.runs[0]!.status === "completed") {
          await sleep(1_500);
          return;
        }
        if (Date.now() > deadline) throw new Error(`${kind} ${threadId} did not finish`);
        await sleep(200);
      }
    };

    const project = async (projectId: string, workspaceRoot: string) =>
      call(`project ${projectId}`, "projects.mutate", {
        type: "project.create",
        commandId: `create-${projectId}`,
        projectId,
        title: projectId,
        workspaceRoot,
      });
    await project("p1", NodePath.join(folders, "one"));
    await project("p2", NodePath.join(folders, "two"));
    await project("p3", NodePath.join(folders, "lost"));
    const scratch = (await call("scratch", "projects.ensureScratch", {})).success!.projectId!;

    const launch = async (threadId: string, projectId: string, text = `look ${threadId}`) => {
      // What a launch answers is `compare-launch-socket.ts`'s to compare.
      const launched = await socket.call("orchestration.launchThread", {
        commandId: `launch-${threadId}`,
        threadId,
        projectId,
        title: `Chat of ${threadId}`,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: { messageId: `m-${threadId}`, text, attachments: [] },
      });
      const answered = outcomeOf(launched, () => null) as { failure?: string };
      steps.push([`launch ${threadId}`, answered.failure ?? "launched"]);
    };
    for (const [threadId, projectId] of [
      ["mover", "p1"],
      ["lost-a", "p3"],
      ["lost-b", "p3"],
      ["plain", scratch],
      ["mate", "p1"],
      ["gone", "p1"],
    ] as const) {
      await launch(threadId, projectId);
      await settled(threadId);
    }
    await launch("busy", "p1", "keep this turn open");

    const db = database(kind);
    const addTask = db.prepare(
      `INSERT INTO scheduled_tasks (task_id, title, prompt, enabled, schedule_json, project_id,
         thread_id, workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode,
         created_by, creation_source, created_at, updated_at, last_run_status, run_count)
       VALUES (?, 't', 'p', 0, '{}', ?, ?, '{}', '{}', 'full-access', 'default',
         'user', 'web', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', 'idle', 0)`,
    );
    addTask.run("task-mover", "p1", "mover");
    addTask.run("task-plain", scratch, "plain");
    const tasks = (name: string) =>
      steps.push([
        `tasks ${name}`,
        normalise(
          db.prepare("SELECT task_id, project_id FROM scheduled_tasks ORDER BY task_id").all(),
        ),
      ]);

    const move = (name: string, threadId: string, target: Json, on = socket) =>
      call(`move ${name}`, "threads.moveWorkspace", { threadId, target }, on);
    const promote = (name: string, threadId: string, on = socket) =>
      call(`promote ${name}`, "projects.createFromThread", { threadId }, on);
    const to = (projectId: string) => ({ type: "project", projectId });
    const directory = (path: string) => ({ type: "directory", path });
    const repair = (path: string) => ({ type: "project-directory", path });

    await move("busy", "busy", to("p2"));
    await move("unknown thread", "nobody", to("p2"));
    await move("unknown project", "mover", to("nowhere"));
    await move("to another project", "mover", to("p2"));
    await look("to another project", "mover");
    tasks("after a project move");
    await move("to where it is", "mover", to("p2"));
    await move("to no project", "mover", { type: "scratch" });
    await look("to no project", "mover");
    const again = await move("to no project again", "mover", { type: "scratch" });
    steps.push(["its folder", !!again.success?.cwd && NodeFS.existsSync(again.success.cwd)]);
    await move("to a folder", "mover", directory(NodePath.join(folders, "elsewhere")));
    await look("to a folder", "mover");
    await move("to a relative path", "mover", directory("some/where"));
    await move("to a rooted path without a drive", "mover", directory("\\no-such-folder"));
    await move("to a missing folder", "mover", directory(NodePath.join(folders, "missing")));
    await move("to a file", "mover", directory(fake));
    await move("back to a project", "mover", to("p1"));
    await look("back to a project", "mover");

    await move("repair of a present folder", "lost-a", repair(NodePath.join(folders, "found")));
    await move("repair without a project folder", "mover", repair("relative"));
    await move("repair in no project", "plain", repair(NodePath.join(folders, "found")));
    NodeFS.rmSync(NodePath.join(folders, "lost"), { recursive: true, force: true });
    await move("repair to a missing folder", "lost-a", repair(NodePath.join(folders, "missing")));
    await move("repair to another project's", "lost-a", repair(NodePath.join(folders, "two")));
    await move("repair", "lost-a", repair(NodePath.join(folders, "found")));
    await look("repaired", "lost-a");
    await look("repaired with it", "lost-b");

    await promote("a project's thread", "mate");
    await promote("unknown thread", "nobody");
    const own = await move("mate to its own folder", "plain", { type: "scratch" });
    await move("mate joins it", "mate", directory(own.success?.cwd ?? "missing"));
    await promote("a No project thread", "plain");
    await look("promoted", "plain");
    await look("promoted with it", "mate");
    tasks("after a promotion");
    await promote("again", "plain");

    // What the moves wrote, thread by thread; the running thread's stream is its own.
    steps.push([
      "events of the moved threads",
      normalise(
        db
          .prepare(
            `SELECT thread_id, event_type, COUNT(*) AS n FROM orchestration_v2_events
             WHERE thread_id != 'busy' GROUP BY thread_id, event_type
             ORDER BY thread_id, event_type`,
          )
          .all(),
      ),
    ]);
    await socket.call("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "archive-gone",
      threadId: "gone",
    });
    await move("archived", "gone", to("p2"));

    await move("no target", "mover", {});
    await move("blank path", "mover", directory("  "));
    await call("no thread", "projects.createFromThread", {});
    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await move("without permission", "mover", to("p2"), narrow);
    await promote("without permission", "mover", narrow);
    narrow.close();
    db.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
NodeFS.rmSync(NodePath.join(run, "scratch"), { recursive: true, force: true });
const rust = await ask("rust");
const failed = compareSteps("Thread workspace moves", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
