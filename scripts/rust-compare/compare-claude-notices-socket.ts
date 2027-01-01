#!/usr/bin/env node
// Has a stand-in Claude Code warn about a turn and fail turns for different
// reasons, and compares the rows both servers keep and how each turn ended.
//
//   node scripts/rust-compare/compare-claude-notices-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-notices");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

const PROMPTS = [
  "warn me",
  "fail with prompt_too_long",
  "fail with budget_exhausted",
  "fail with 529",
  "fail with 429",
  "hit the limit",
  "hit the weekly limit",
  "hit the limit that was lifted",
  "refused by the model",
] as const;

interface Thread {
  readonly thread: { readonly modelSelection: Json };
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
    for (const [index, text] of PROMPTS.entries()) {
      const threadId = `claude${index}`;
      await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create${index}`,
        threadId,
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
        commandId: `send${index}`,
        threadId,
        messageId: `m${index}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let thread: Thread;
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", { threadId })) as Thread;
        const status = thread.runs[0]?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) break;
      }
      steps.push([`${text}: run`, thread.runs[0]?.status]);
      steps.push([`${text}: the chat's model`, thread.thread.modelSelection.model]);
      steps.push([
        `${text}: rows`,
        thread.turnItems
          .filter((item) => item.type === "system_notice" || item.type === "error")
          .map((item) => [item.type, item.title, item.message, item.failure, item.status]),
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
process.exitCode = compareSteps("Claude notice", node, rust, false) === 0 ? 0 : 1;
