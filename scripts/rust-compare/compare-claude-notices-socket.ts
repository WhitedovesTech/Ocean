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
    // A queued message with a currency sign names no skill: it joins the turn.
    const steered = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "steered" })) as Thread & {
        readonly runs: ReadonlyArray<{ readonly id: string; readonly status: string }>;
        readonly messages: ReadonlyArray<{ readonly role: string; readonly text: string }>;
      };
    const until = async (done: (now: Awaited<ReturnType<typeof steered>>) => boolean) => {
      for (const deadline = Date.now() + 45_000; Date.now() < deadline; await sleep(200)) {
        if (done(await steered())) return;
      }
    };
    await call("orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "create-steered",
      threadId: "steered",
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
    const say = (id: string, text: string, dispatchMode: Json) =>
      call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: id,
        threadId: "steered",
        messageId: id,
        text,
        attachments: [],
        dispatchMode,
        createdBy: "user",
        creationSource: "web",
      });
    await say("first", "hold on", { type: "start_immediately" });
    await until((now) => now.runs[0]?.status === "running");
    await sleep(2_000);
    await say("second", "that costs $5", { type: "queue_after_active" });
    const [target, queued] = (await steered()).runs;
    const promoted = (await socket.call("orchestration.dispatchCommand", {
      type: "queued-message.promote-to-steer",
      commandId: "promote",
      threadId: "steered",
      queuedRunId: queued!.id,
      targetRunId: target!.id,
    })) as { exit: { _tag: string } };
    await until((now) => now.runs[0]?.status === "completed");
    await sleep(3_000);
    const end = await steered();
    steps.push(["a message with a currency sign is sent into the turn", promoted.exit._tag]);
    steps.push([
      "the turn that took it",
      {
        // The emptied queued run is left aside: the Rust view still lists it.
        run: end.runs[0]?.status,
        said: end.messages.map((message) => `${message.role}: ${message.text}`),
      },
    ]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude notice", node, rust, false) === 0 ? 0 : 1;
