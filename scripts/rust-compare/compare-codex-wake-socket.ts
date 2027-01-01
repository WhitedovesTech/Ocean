#!/usr/bin/env node
// Has a stand-in Codex finish work after its turn ended, a command and then a
// subagent, and compares the turn each server starts for it and what Codex is
// told.
//
//   node scripts/rust-compare/compare-codex-wake-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("codex-wake");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);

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
      providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
    }),
  );
  const log = NodePath.join(run, `${kind}.log`);
  const server = await start(kind, 0, [], { FAKE_AGENT_LOG: log });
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
    for (const [index, text] of [
      "leave a command running",
      "leave a helper working",
      "lose a command",
    ].entries()) {
      const threadId = `wake${index}`;
      await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create${index}`,
        threadId,
        projectId: "p1",
        title: "made up",
        modelSelection: { instanceId: "codex", model: "gpt-6.3-astra" },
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
      for (const deadline = Date.now() + 25_000; ; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", { threadId })) as Thread;
        // Nothing wakes Codex for a lost command, so its row closing is the sign.
        const settled =
          text === "lose a command"
            ? thread.turnItems.some((item) => item.status === "cancelled")
            : thread.runs[1]?.status === "completed";
        if (settled || Date.now() > deadline) break;
      }
      steps.push([`${text}: runs`, thread.runs.map((entry) => entry.status)]);
      steps.push([
        `${text}: notices`,
        thread.turnItems
          .filter((item) => item.type === "notification" || item.type === "command_execution")
          .map((item) => [
            item.type,
            item.status,
            item.summary,
            item.outcome,
            item.detail,
            (item.source as Json | undefined)?.kind,
          ]),
      ]);
    }
    // What Codex was asked in each turn: the wake's words are the second.
    steps.push([
      "turns asked of Codex",
      NodeFS.readFileSync(log, "utf8")
        .split("\n")
        .filter((line) => line.includes('"turn/start"'))
        .map((line) => {
          const input = (JSON.parse(line) as { params: { input: Array<{ text?: string }> } }).params
            .input;
          return input.map((part) => part.text);
        }),
    ]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Codex wake", node, rust, false) === 0 ? 0 : 1;
