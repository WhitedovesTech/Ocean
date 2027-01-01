#!/usr/bin/env node
// Has a stand-in Claude Code start a monitor that reports an event after its
// turn, and compares what each server shows for the turn that answers it.
//
//   node scripts/rust-compare/compare-claude-monitor-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-monitor");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

interface Thread {
  readonly runs: ReadonlyArray<{ readonly ordinal: number; readonly status: string }>;
  readonly turnItems: ReadonlyArray<Json>;
}

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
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
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${kind} ${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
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
      threadId: "monitor",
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
      threadId: "monitor",
      messageId: "m0",
      text: "watch the log",
      attachments: [],
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    let thread: Thread;
    for (const deadline = Date.now() + 30_000; ; await sleep(200)) {
      thread = (await call("orchestration.getThreadProjection", {
        threadId: "monitor",
      })) as Thread;
      if (thread.runs[1]?.status === "completed" || Date.now() > deadline) break;
    }
    steps.push(["runs", thread.runs.map((entry) => entry.status)]);
    steps.push([
      "notices",
      thread.turnItems
        .filter((item) => item.type === "notification")
        .map((item) => [item.status, item.summary, item.outcome, item.detail, item.source]),
    ]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude monitor", node, rust, false) === 0 ? 0 : 1;
