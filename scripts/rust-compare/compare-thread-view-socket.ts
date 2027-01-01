#!/usr/bin/env node
// `getThreadProjection` leaves out the messages no timeline row shows, such as
// an earlier wake's, on both servers.
//
//   node scripts/rust-compare/compare-thread-view-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("thread-view");

const codex = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  codex,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);

interface Thread {
  readonly runs: ReadonlyArray<{ readonly id: string; readonly status: string }>;
  readonly messages: ReadonlyArray<{ readonly id: string; readonly role: string }>;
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
      providerInstances: {
        codex: {
          enabled: true,
          driver: "codex",
          config: { binaryPath: codex },
          environment: [{ name: "FAKE_UNIQUE_IDS", value: "1", sensitive: false }],
        },
      },
    }),
  );
  const open = async () => {
    const server = await start(kind, 0);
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
    const thread = async (input: Json = {}) =>
      (await call("orchestration.getThreadProjection", { threadId: "t", ...input })) as Thread;
    return { call, thread, stop: () => (socket.close(), server.stop()) };
  };

  const first = await open();
  await first.call("projects.mutate", {
    type: "project.create",
    commandId: "p",
    projectId: "p1",
    title: "p1",
    workspaceRoot: project,
  });
  await first.call("orchestration.dispatchCommand", {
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
  let runs: Thread["runs"] = [];
  for (const [index, text] of ["one", "two"].entries()) {
    await first.call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: `send-${text}`,
      threadId: "t",
      messageId: `m:${text}`,
      text,
      attachments: [],
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
      runs = (await first.thread()).runs;
      if (runs.length === index + 1 && runs.every((one) => one.status === "completed")) break;
    }
    await sleep(1_500);
  }
  await first.stop();

  // Messages of the first run that no row refers to; the second is a workflow's script.
  const seed = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  const stored = seed
    .prepare(
      "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = 'm:one'",
    )
    .get() as { payload_json: string };
  for (const [id, extra] of [
    ["m:unshown", {}],
    ["m:script", { workflowScript: true }],
  ] as const) {
    const payload = { ...JSON.parse(stored.payload_json), id, ...extra };
    seed
      .prepare(
        `INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, run_id, role, streaming, created_at, updated_at, payload_json)
         VALUES (?, 't', ?, 'user', 0, ?, ?, ?)`,
      )
      .run(id, payload.runId, payload.createdAt, payload.createdAt, JSON.stringify(payload));
  }
  seed.close();

  const server = await open();
  const steps: Array<[string, unknown]> = [["runs", runs.map((one) => one.status)]];
  for (const [label, input] of [
    ["the whole view", {}],
    ["its messages alone", { fields: ["messages"] }],
    ["pruned", { acceptPrunedOffWindowMessages: true }],
  ] as const) {
    const { messages } = await server.thread(input);
    // A reply's id is made up by each run.
    steps.push([label, messages.map((one) => (one.role === "user" ? one.id : one.role)).sort()]);
  }
  await server.stop();
  return steps;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("thread view", node, rust, args.includes("--show")) ? 1 : 0;
