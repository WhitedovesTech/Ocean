#!/usr/bin/env node
// Sets, checks, meets and clears a `/goal` with a stand-in Claude Code, and
// compares the goal both servers keep and the rows of each turn.
//
//   node scripts/rust-compare/compare-claude-goal-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-goal");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

// One chat, turn after turn.
const PROMPTS = [
  "/goal set tidy the attic and give up",
  "stop hook about tidy the attic then give up",
  "carry on",
  "/goal show and give up",
  "/goal clear",
  "/goal set paint the door and give up",
  "stop hook about something else and give up",
  "lose the goal",
] as const;

interface Thread {
  readonly runs: ReadonlyArray<{ readonly ordinal: number; readonly status: string }>;
  readonly turnItems: ReadonlyArray<Json>;
  readonly providerThreads: ReadonlyArray<Json>;
  readonly messages: ReadonlyArray<Json>;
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
      threadId: "goal",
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
        threadId: "goal",
        messageId: `m${index}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let thread: Thread;
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", {
          threadId: "goal",
        })) as Thread;
        const status = thread.runs.find((entry) => entry.ordinal === index + 1)?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) break;
      }
      await sleep(500);
      thread = (await call("orchestration.getThreadProjection", { threadId: "goal" })) as Thread;
      const ofRun = (entry: Json) => String(entry.runId).endsWith(`:${index + 1}`);
      steps.push([
        `${text}: run`,
        thread.runs.find((entry) => entry.ordinal === index + 1)?.status,
      ]);
      steps.push([`${text}: goal`, thread.providerThreads.map((entry) => entry.goal)]);
      steps.push([
        `${text}: rows`,
        thread.turnItems
          .filter(ofRun)
          .map((item) => [item.type, item.title, item.summary, item.outcome, item.detail]),
      ]);
      steps.push([
        `${text}: replies`,
        thread.messages.filter((m) => ofRun(m) && m.role === "assistant").map((m) => m.text),
      ]);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude goal", node, rust, false) === 0 ? 0 : 1;
