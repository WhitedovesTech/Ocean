#!/usr/bin/env node
// Has a stand-in Claude Code write memory notes in three turns, rewinds the
// chat to its first turn, and compares the notes both servers leave behind.
//
//   node scripts/rust-compare/compare-claude-memory-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-memory");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

// A checkpoint needs a repository.
NodeFS.mkdirSync(project, { recursive: true });
for (const args of [
  ["init", "-q"],
  ["-c", "user.name=a", "-c", "user.email=a@example.com", "commit", "-qm", "a", "--allow-empty"],
]) {
  NodeChildProcess.execFileSync("git", args, { cwd: project });
}

const PROMPTS = [
  "take note kept first",
  "take note kept second, take note added second, take note edited second",
  "take note kept third, take note added third",
] as const;

interface Thread {
  readonly runs: ReadonlyArray<{ readonly ordinal: number; readonly status: string }>;
  readonly checkpoints: ReadonlyArray<{ readonly id: string; readonly scopeId: string }>;
  readonly thread: { readonly rollbackFailure?: unknown };
}

const notes = (folder: string): ReadonlyArray<readonly [string, string]> => {
  const projects = NodePath.join(folder, "projects");
  return NodeFS.readdirSync(projects).flatMap((name) => {
    const memory = NodePath.join(projects, name, "memory");
    if (!NodeFS.existsSync(memory)) return [];
    return NodeFS.readdirSync(memory)
      .toSorted()
      .map((file) => [file, NodeFS.readFileSync(NodePath.join(memory, file), "utf8")] as const);
  });
};

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  const claudeHome = NodePath.join(run, `claude-${kind}`);
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providers: { codex: { enabled: false } },
      providerInstances: {
        claudeAgent: {
          driver: "claudeAgent",
          // The Agent SDK runs a script with Node itself; Rust starts the command file.
          config: { binaryPath: kind === "node" ? script : wrapper },
          environment: [{ name: "CLAUDE_CONFIG_DIR", value: claudeHome, sensitive: false }],
        },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${kind} ${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    const projection = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "memory" })) as Thread;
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
      threadId: "memory",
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
    for (const [index, text] of PROMPTS.entries()) {
      await call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: `send${index}`,
        threadId: "memory",
        messageId: `m${index}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        const thread = await projection();
        const status = thread.runs.find((entry) => entry.ordinal === index + 1)?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) break;
      }
      await sleep(1_000);
    }
    // Someone else changed this one since, so it stays.
    const folder = NodePath.join(claudeHome, "projects");
    for (const name of NodeFS.readdirSync(folder)) {
      const edited = NodePath.join(folder, name, "memory", "edited.md");
      if (NodeFS.existsSync(edited)) NodeFS.writeFileSync(edited, "by hand\n");
    }
    steps.push(["notes before", notes(claudeHome)]);
    const thread = await projection();
    const first = thread.checkpoints.find((entry) => entry.id.endsWith(":1"));
    if (first === undefined) throw new Error(`${kind} kept no checkpoint of the first turn`);
    await call("orchestration.dispatchCommand", {
      type: "checkpoint.rollback",
      commandId: "rewind",
      threadId: "memory",
      scopeId: first.scopeId,
      checkpointId: first.id,
      restoreFiles: false,
    });
    for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
      const now = await projection();
      if (now.runs.some((entry) => entry.status === "rolled_back")) break;
      if (now.thread.rollbackFailure || Date.now() > deadline) break;
    }
    await sleep(1_000);
    const after = await projection();
    steps.push(["runs after", after.runs.map((entry) => entry.status)]);
    steps.push(["notes after", notes(claudeHome)]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude memory", node, rust, false) === 0 ? 0 : 1;
