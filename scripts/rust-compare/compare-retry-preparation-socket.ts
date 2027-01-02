#!/usr/bin/env node
// Launches a chat in a worktree whose folder cannot be made, clears the way,
// presses Retry, and compares what both servers do.
//
//   node scripts/rust-compare/compare-retry-preparation-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, start, connect, sleep } = openWorkspace("retry-preparation");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

interface Thread {
  readonly thread: { readonly worktreePath: string | null; readonly branch: string | null };
  readonly runs: ReadonlyArray<{ readonly status: string }>;
  readonly turnItems: ReadonlyArray<Json>;
}

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  // A repository of its own for each server, so neither sees the other's branch.
  const project = NodePath.join(run, `project-${kind}`);
  NodeFS.mkdirSync(project, { recursive: true });
  const git = (...args: string[]) => NodeChildProcess.execFileSync("git", args, { cwd: project });
  git("init", "-q", "-b", "main");
  git("-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-qm", "a", "--allow-empty");
  // A file where the worktrees folder belongs, so the checkout cannot be made.
  const worktrees = NodePath.join(run, `worktrees-${kind}`);
  NodeFS.writeFileSync(worktrees, "in the way");
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      worktreesDirectory: worktrees,
      // The Agent SDK runs a script with Node itself; Rust starts the command file.
      providers: {
        claudeAgent: { binaryPath: kind === "node" ? script : wrapper },
        codex: { enabled: false },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const send = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; cause?: unknown };
      };
      const refused = JSON.stringify(reply.exit.cause ?? null).match(/"message":"([^"]*)"/)?.[1];
      return [reply.exit._tag, refused ?? null];
    };
    const projection = async () => {
      const reply = (await socket.call("orchestration.getThreadProjection", {
        threadId: "retried",
      })) as { exit: { value?: Thread } };
      return reply.exit.value ?? ({ thread: {}, runs: [], turnItems: [] } as unknown as Thread);
    };
    const settled = async (done: (thread: Thread) => boolean) => {
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        const thread = await projection();
        if (done(thread) || Date.now() > deadline) break;
      }
      await sleep(1_500);
      return projection();
    };
    const shown = (thread: Thread) => [
      thread.runs.map((entry) => entry.status),
      thread.thread.worktreePath === null ? "no worktree" : "in a worktree",
      thread.turnItems.map((item) => [item.type, item.status]),
    ];
    steps.push([
      "project",
      await send("projects.mutate", {
        type: "project.create",
        commandId: "p",
        projectId: "p1",
        title: "p1",
        workspaceRoot: project,
      }),
    ]);
    steps.push([
      "launch",
      await send("orchestration.launchThread", {
        commandId: "l1",
        threadId: "retried",
        projectId: "p1",
        title: "Chat",
        modelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-4-6" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "worktree", baseRef: "main", branch: "work" },
        initialMessage: { messageId: "m1", text: "hello", attachments: [] },
      }),
    ]);
    const failed = await settled((thread) => thread.runs[0]?.status === "failed");
    steps.push(["failed", shown(failed)]);
    NodeFS.rmSync(worktrees);
    steps.push([
      "retry",
      await send("orchestration.dispatchCommand", {
        type: "prepared-run.retry",
        commandId: "retry",
        threadId: "retried",
        runId: (failed.runs[0] as unknown as { id: string }).id,
      }),
    ]);
    steps.push([
      "retried",
      shown(await settled((thread) => thread.runs[0]?.status === "completed")),
    ]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Retry preparation", node, rust, false) === 0 ? 0 : 1;
