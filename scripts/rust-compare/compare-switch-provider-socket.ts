#!/usr/bin/env node
// A chat moved to another provider from the picker while the first one's process
// still runs: it is let go, and the next turn runs on the new one, on both
// servers.
//
//   node scripts/rust-compare/compare-switch-provider-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("switch-provider");

const here = import.meta.dirname;
const openCodeState = NodePath.join(run, "opencode-state.json");
NodeFS.writeFileSync(
  openCodeState,
  JSON.stringify({
    models: [
      {
        id: "gpt-9",
        modelID: "gpt-9",
        providerID: "openai",
        name: "GPT 9",
        capabilities: { tools: true, input: ["text"], output: ["text"] },
        variants: [],
        time: { released: 1_700_000_000_000 },
        cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
        status: "active",
        enabled: true,
        limit: { context: 200_000, output: 8_000 },
      },
    ],
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
    agents: [{ id: "build", permissions: [] }],
  }),
);
const wrapper = (name: string, line: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" ${line} %*\r\n`);
  return path;
};
const codex = wrapper("codex", `"${NodePath.join(here, "fake-codex.mjs")}"`);
const openCode = wrapper(
  "opencode",
  `"${NodePath.join(here, "fake-opencode.ts")}" "${openCodeState}"`,
);

interface Thread {
  readonly thread: Json & { modelSelection: Json };
  readonly runs: ReadonlyArray<Json & { status: string }>;
  readonly providerSessions: ReadonlyArray<Json>;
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
      providerInstances: {
        codex: {
          enabled: true,
          driver: "codex",
          config: { binaryPath: codex },
          environment: [{ name: "FAKE_UNIQUE_IDS", value: "1", sensitive: false }],
        },
        opencode: {
          enabled: true,
          driver: "opencode",
          config: { serverUrl: "", binaryPath: openCode },
        },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const reply = async (tag: string, payload: Json) =>
      ((await socket.call(tag, payload)) as { exit: { _tag: string; value?: unknown } }).exit;
    const call = async (tag: string, payload: Json) => {
      const exit = await reply(tag, payload);
      if (exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(exit).slice(0, 600)}`);
      }
      return exit.value;
    };
    const thread = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "t" })) as Thread;
    const turn = async (id: string, ordinal: number) => {
      await call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: id,
        threadId: "t",
        messageId: `m-${id}`,
        text: "hello",
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
        const status = (await thread()).runs[ordinal - 1]?.status;
        if (status === "completed" || status === "failed") break;
      }
      await sleep(1_500);
    };
    const shown = async () => {
      const now = await thread();
      return {
        model: now.thread.modelSelection,
        runs: now.runs.map((one) => [one.status, one.providerInstanceId]),
        sessions: now.providerSessions.map((one) => [one.providerInstanceId, one.status]),
        messages: now.messages.map((one) => one.role),
      };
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
    await turn("first", 1);
    const switched = await reply("orchestration.dispatchCommand", {
      type: "thread.model-selection.set",
      commandId: "switch",
      threadId: "t",
      modelSelection: { instanceId: "opencode", model: "openai/gpt-9" },
    });
    steps.push(["the switch", switched._tag]);
    await sleep(1_500);
    steps.push(["after the switch", await shown()]);
    await turn("second", 2);
    steps.push(["the next turn", await shown()]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("switch provider", node, rust, args.includes("--show")) ? 1 : 0;
