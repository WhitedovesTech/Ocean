#!/usr/bin/env node
// A message steered into a running turn with another model picked: the turn
// takes it, and the chat moves to that model, on both servers.
//
//   node scripts/rust-compare/compare-steer-model-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("steer-model");

const model = (id: string) => ({
  id,
  modelID: id,
  providerID: "openai",
  name: id,
  capabilities: { tools: true, input: ["text"], output: ["text"] },
  variants: [],
  time: { released: 1_700_000_000_000 },
  cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
  status: "active",
  enabled: true,
  limit: { context: 200_000, output: 8_000 },
});
const openCodeState = NodePath.join(run, "opencode-state.json");
const writes = NodePath.join(run, "opencode-writes.log");
NodeFS.writeFileSync(
  openCodeState,
  JSON.stringify({
    models: [model("gpt-9"), model("gpt-8")],
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
    agents: [{ id: "build", permissions: [] }],
  }),
);
const openCode = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  openCode,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-opencode.ts")}" "${openCodeState}" %*\r\n`,
);

// Antigravity takes a steer into the turn that runs.
const agy = NodePath.join(run, "agy.cmd");
NodeFS.writeFileSync(
  agy,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-agy.ts")}" %*\r\n`,
);
const agyLog = NodePath.join(run, "agy.log");

interface Thread {
  readonly thread: { readonly modelSelection: Json };
  readonly runs: ReadonlyArray<Json & { id: string; status: string }>;
  readonly messages: ReadonlyArray<Json>;
  readonly turnItems: ReadonlyArray<Json>;
}

const lines = (file: string) =>
  NodeFS.existsSync(file) ? NodeFS.readFileSync(file, "utf8").split("\n").filter(Boolean) : [];

const AGENTS = {
  opencode: {
    log: writes,
    text: "hold",
    models: ["openai/gpt-9", "openai/gpt-8"],
    /** The turn is under way once this holds. */
    working: (now: Thread) => now.runs[0]?.status === "running",
    told: (line: string) => {
      const entry = JSON.parse(line) as Json;
      return entry.write === "model" ? entry.model : undefined;
    },
  },
  antigravity: {
    log: agyLog,
    text: "[steer] start",
    models: ["gemini-test-low", "gemini-test-high"],
    working: (now: Thread) => now.turnItems.some((item) => item.type === "command_execution"),
    told: (line: string) => {
      const entry = JSON.parse(line) as Json & { params?: Json };
      return entry.method === "session/set_config_option"
        ? entry.params?.value
        : entry.method === "session/prompt"
          ? "prompt"
          : undefined;
    },
  },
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
      providerInstances: {
        opencode: {
          enabled: true,
          driver: "opencode",
          config: { serverUrl: "", binaryPath: openCode },
        },
        antigravity: {
          enabled: true,
          driver: "antigravity",
          config: { binaryPath: agy },
          environment: [{ name: "FAKE_AGY_LOG", value: agyLog }],
        },
      },
    }),
  );
  NodeFS.writeFileSync(writes, "");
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
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    for (const [name, agent] of Object.entries(AGENTS)) {
      const thread = async () =>
        (await call("orchestration.getThreadProjection", { threadId: name })) as Thread;
      const until = async (done: (now: Thread) => boolean) => {
        for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
          if (done(await thread())) break;
        }
        await sleep(1_500);
        return thread();
      };
      const picked = (index: number) => ({ instanceId: name, model: agent.models[index] });
      NodeFS.writeFileSync(agent.log, "");
      await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create-${name}`,
        threadId: name,
        projectId: "p1",
        title: "made up",
        modelSelection: picked(0),
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
      const send = (id: string, text: string, more: Json = {}) =>
        reply("orchestration.dispatchCommand", {
          type: "message.dispatch",
          commandId: `${name}-${id}`,
          threadId: name,
          messageId: `${name}-${id}`,
          text,
          attachments: [],
          dispatchMode: { type: "start_immediately" },
          createdBy: "user",
          creationSource: "web",
          ...more,
        });
      await send("start", agent.text);
      const working = await until(agent.working);
      const seen = lines(agent.log).length;
      const steered = await send("steer", "and this too", {
        modelSelection: picked(1),
        dispatchMode: { type: "steer_active", targetRunId: working.runs[0]!.id },
      });
      steps.push([`${name}: the steer`, steered._tag]);
      const after = await until((now) => now.runs.every((one) => one.status === "completed"));
      steps.push([
        `${name}: the chat`,
        {
          model: after.thread.modelSelection,
          runs: after.runs.map((one) => [one.status, one.modelSelection]),
          messages: after.messages.map((one) => [one.role, one.text]),
        },
      ]);
      steps.push([
        `${name}: told to the agent`,
        lines(agent.log)
          .slice(seen)
          .flatMap((line) => agent.told(line) ?? []),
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
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("steer model", node, rust, args.includes("--show")) ? 1 : 0;
