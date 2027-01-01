#!/usr/bin/env node
// A turn stopped by a usage limit is resumed once the limit resets, where the
// settings ask for it: what the chat shows and what the agent is sent, on both
// servers.
//
//   node scripts/rust-compare/compare-limit-resume-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("limit-resume");

const codex = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  codex,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const log = NodePath.join(run, "codex.log");

interface Thread {
  readonly thread: Json & { limitRecovery?: Json | null; snoozedUntil?: string | null };
  readonly runs: ReadonlyArray<Json & { status: string }>;
  readonly messages: ReadonlyArray<Json>;
  readonly turnItems: ReadonlyArray<Json>;
}

const recovery = (now: Thread) => {
  const held = now.thread.limitRecovery;
  return held === undefined || held === null
    ? null
    : { autoResume: held.autoResume, snooze: held.snooze, asked: held.requestId !== undefined };
};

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
      autoResumeLimitedThreads: true,
      snoozeLimitedThreads: true,
      providerInstances: {
        codex: {
          enabled: true,
          driver: "codex",
          config: { binaryPath: codex },
          environment: [
            { name: "FAKE_AGENT_LOG", value: log, sensitive: false },
            { name: "FAKE_UNIQUE_IDS", value: "1", sensitive: false },
            { name: "FAKE_LIMIT_RESETS_IN", value: "20", sensitive: false },
          ],
        },
      },
    }),
  );
  NodeFS.writeFileSync(log, "");
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    const thread = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "t" })) as Thread;
    const until = async (done: (now: Thread) => boolean) => {
      for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(200)) {
        if (done(await thread())) break;
      }
      return thread();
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
      commandId: "t",
      threadId: "t",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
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
      threadId: "t",
      messageId: "m",
      text: "run into the limit",
      attachments: [],
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    const armed = await until((now) => now.thread.limitRecovery != null);
    steps.push([
      "armed",
      {
        recovery: recovery(armed),
        snoozed: armed.thread.snoozedUntil === armed.thread.limitRecovery?.resetAt,
        runs: armed.runs.map((one) => one.status),
      },
    ]);
    // The run's checkpoint is stored after the run is completed.
    const after = await until(
      (now) => now.runs[1]?.status === "completed" && now.turnItems.at(-1)?.type === "checkpoint",
    );
    steps.push([
      "resumed",
      {
        recovery: recovery(after),
        runs: after.runs.map((one) => [
          one.status,
          one.usageLimitContinuationOfRunId !== undefined,
        ]),
        messages: after.messages.map((one) => [one.role, one.text, one.createdBy]),
        rows: after.turnItems.map((one) => one.type),
      },
    ]);
    steps.push([
      "the agent",
      NodeFS.readFileSync(log, "utf8")
        .split("\n")
        .filter(Boolean)
        .flatMap((line) => {
          const entry = JSON.parse(line) as Json & { params?: Json };
          return entry.method === "turn/start" ? [entry.params?.input] : [];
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
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("limit resume", node, rust, args.includes("--show")) ? 1 : 0;
