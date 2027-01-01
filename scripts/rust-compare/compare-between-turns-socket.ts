#!/usr/bin/env node
// Changes what each of the four agents may do, its model and its effort between
// two turns of a running chat, on both servers, and compares what the agent
// program receives after each change: how it was started, or what it was told.
//
//   node scripts/rust-compare/compare-between-turns-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> [--agent <name>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("between-turns");

const here = import.meta.dirname;
const wrapper = (name: string, script: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  return path;
};
const environment = (values: Record<string, string>) =>
  Object.entries(values).map(([name, value]) => ({ name, value, sensitive: false }));
const logOf = (agent: string) => NodePath.join(run, `${agent}.log`);

const openCodeState = NodePath.join(run, "opencode-state.json");
NodeFS.writeFileSync(
  openCodeState,
  JSON.stringify({
    models: ["gpt-9", "gpt-8"].map((id) => ({
      id,
      modelID: id,
      providerID: "openai",
      name: id,
      capabilities: { tools: true, input: ["text"], output: ["text"] },
      variants: [{ id: "low" }, { id: "high" }],
      time: { released: 1_700_000_000_000 },
      cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
      status: "active",
      enabled: true,
      limit: { context: 200_000, output: 8_000 },
    })),
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
    agents: [
      { id: "build", permissions: [] },
      { id: "plan", permissions: [{ action: "edit", resource: "*", effect: "deny" }] },
    ],
  }),
);
const openCodeProgram = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  openCodeProgram,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(here, "fake-opencode.ts")}" "${openCodeState}" %*\r\n`,
);

type Entry = Record<string, unknown>;
const pick = (value: Entry | undefined, keys: ReadonlyArray<string>) =>
  Object.fromEntries(
    keys.flatMap((key) => (value?.[key] === undefined ? [] : [[key, value[key]]])),
  );

interface Agent {
  readonly instance: Json;
  readonly models: readonly [string, string];
  readonly option: { readonly id: string; readonly value: string };
  readonly also?: ReadonlyArray<Json>;
  /** The part of a logged line that decides what the agent may do or runs as. */
  readonly received: (line: Entry) => unknown;
  readonly log?: string;
  /** What the Node server is given where it starts the program another way. */
  readonly nodeConfig?: Json;
}

const AGENTS: Record<string, Agent> = {
  codex: {
    instance: {
      driver: "codex",
      config: { binaryPath: wrapper("codex", NodePath.join(here, "fake-codex.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("codex"), FAKE_UNIQUE_IDS: "1" }),
    },
    models: ["gpt-6.3-astra", "gpt-6-luna"],
    option: { id: "reasoningEffort", value: "low" },
    also: [{ id: "cyberAccessProgram", value: "daybreakBlue" }],
    received: (line) => {
      const method = String(line.method);
      if (!["thread/start", "thread/resume", "turn/start"].includes(method)) return undefined;
      const params = line.params as Entry;
      return {
        method,
        ...pick(params, [
          "approvalPolicy",
          "sandbox",
          "sandboxPolicy",
          "model",
          "effort",
          "serviceTier",
          "cyberAccessProgram",
        ]),
        ...(params.collaborationMode
          ? {
              mode: (params.collaborationMode as Entry).mode,
              settings: pick((params.collaborationMode as Entry).settings as Entry, [
                "model",
                "reasoning_effort",
              ]),
            }
          : {}),
      };
    },
  },
  claudeAgent: {
    instance: {
      driver: "claudeAgent",
      config: { binaryPath: wrapper("claude", NodePath.join(here, "fake-claude.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("claudeAgent") }),
    },
    // The Agent SDK runs a script with Node itself, and cannot start a command file.
    nodeConfig: { binaryPath: NodePath.join(here, "fake-claude.mjs") },
    models: ["claude-sonnet-4-6", "claude-opus-4-6"],
    option: { id: "effort", value: "low" },
    // Ports, tokens and MCP addresses are each server's own.
    received: (line) =>
      line.control === "mcp_set_servers"
        ? { control: line.control, servers: Object.keys(line.servers as Entry) }
        : line,
  },
  opencode: {
    instance: { driver: "opencode", config: { serverUrl: "", binaryPath: openCodeProgram } },
    models: ["openai/gpt-9", "openai/gpt-8"],
    option: { id: "variant", value: "high" },
    log: NodePath.join(run, "opencode-writes.log"),
    // Ocean's own MCP address and token are each server's own.
    received: (line) =>
      line.write === "mcp.add"
        ? { ...line, config: { ...(line.config as Entry), url: "<url>", headers: "<headers>" } }
        : line,
  },
  antigravity: {
    instance: {
      driver: "antigravity",
      config: {
        binaryPath: wrapper(
          "agy",
          NodePath.join(here, "../../apps/server/scripts/acp-mock-agent.ts"),
        ),
      },
      environment: environment({
        OCEAN_ACP_ANTIGRAVITY: "1",
        OCEAN_ACP_AGENT_VERSION: "1.5.30",
        OCEAN_ACP_ANTIGRAVITY_THOUGHT_LEVEL: "1",
        OCEAN_ACP_ANTIGRAVITY_MODES: "default,accept-edits,auto,plan",
        OCEAN_ACP_REQUEST_LOG_PATH: logOf("antigravity"),
      }),
    },
    models: ["gemini-test-low", "gemini-test-high"],
    option: { id: "thought_level", value: "low" },
    received: (line) => {
      const method = String(line.method);
      const told = ["session/new", "session/load", "session/resume", "session/prompt"];
      if (!told.includes(method) && !method.startsWith("session/set_")) return undefined;
      return {
        method,
        ...pick(line.params as Entry, ["modeId", "modelId", "configId", "value", "type"]),
      };
    },
  },
};

const only = args.includes("--agent") ? args[args.indexOf("--agent") + 1] : undefined;
const chosen = Object.entries(AGENTS).filter(([name]) => only === undefined || name === only);

interface Thread {
  readonly runs: ReadonlyArray<{ readonly ordinal: number; readonly status: string }>;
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
      providerInstances: Object.fromEntries(
        Object.entries(AGENTS).map(([name, agent]) => [
          name,
          {
            enabled: true,
            ...agent.instance,
            ...(kind === "node" && agent.nodeConfig ? { config: agent.nodeConfig } : {}),
          },
        ]),
      ),
    }),
  );
  const server = await start(kind, 0);
  /** Each server makes its own conversation ids and state folder. */
  const ids = new Map<string, string>();
  const own = (entry: unknown) =>
    JSON.parse(
      JSON.stringify(entry)
        .replaceAll(JSON.stringify(state).slice(1, -1), "<state>")
        .replaceAll(JSON.stringify(run).slice(1, -1), "<run>")
        .replaceAll(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) => {
          if (!ids.has(id)) ids.set(id, `<id${ids.size + 1}>`);
          return ids.get(id)!;
        }),
    ) as unknown;
  const steps: Array<readonly [string, unknown]> = [];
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
    const dispatch = (command: Json) => call("orchestration.dispatchCommand", command);
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    let command = 0;
    for (const [name, agent] of chosen) {
      const log = agent.log ?? logOf(name);
      NodeFS.writeFileSync(log, "");
      let seen = 0;
      const step = async (label: string) => {
        await sleep(1_500);
        const lines = NodeFS.readFileSync(log, "utf8").split("\n").filter(Boolean);
        steps.push([
          `${name}: ${label}`,
          lines
            .slice(seen)
            .map((line) => agent.received(JSON.parse(line) as Entry))
            .filter((entry) => entry !== undefined)
            .map(own),
        ]);
        seen = lines.length;
      };
      const chat = async (threadId: string) => {
        let ordinal = 0;
        await dispatch({
          type: "thread.create",
          commandId: `create-${threadId}`,
          threadId,
          projectId: "p1",
          title: "made up",
          modelSelection: { instanceId: name, model: agent.models[0] },
          runtimeMode: "full-access",
          interactionMode: "default",
          branch: null,
          worktreePath: null,
          createdBy: "user",
          creationSource: "web",
        });
        const turn = async (text: string, label: string) => {
          command += 1;
          ordinal += 1;
          await dispatch({
            type: "message.dispatch",
            commandId: `send${command}`,
            threadId,
            messageId: `m${command}`,
            text,
            attachments: [],
            dispatchMode: { type: "start_immediately" },
            createdBy: "user",
            creationSource: "web",
          });
          for (const deadline = Date.now() + 45_000; ; await sleep(100)) {
            const thread = (await call("orchestration.getThreadProjection", {
              threadId,
            })) as Thread;
            const status = thread.runs.find((entry) => entry.ordinal === ordinal)?.status;
            if (status === "completed") break;
            if (status === "failed" || Date.now() > deadline) {
              const why = JSON.stringify(thread).match(
                /"(?:detail|lastError|message)":"[^"]{10,300}"/g,
              );
              throw new Error(
                `turn ${ordinal} of ${threadId} is ${status}: ${why?.slice(-4).join(" ")}`,
              );
            }
          }
          await step(label);
        };
        const change = (type: string, fields: Json) => {
          command += 1;
          return dispatch({ type, commandId: `set${command}`, threadId, ...fields });
        };
        return { turn, change };
      };
      try {
        const { turn, change } = await chat(name);
        const mode = (runtimeMode: string) => change("thread.runtime-mode.set", { runtimeMode });
        const interaction = (interactionMode: string) =>
          change("thread.interaction-mode.set", { interactionMode });
        const selection = (model: string, options: ReadonlyArray<Json> = []) =>
          change("thread.model-selection.set", {
            modelSelection: { instanceId: name, model, options },
          });
        await turn("hello", "the first turn");
        await interaction("plan");
        await turn("again", "plan mode turned on");
        await interaction("default");
        await turn("again", "plan mode turned off");
        await mode("approval-required");
        await turn("again", "access lowered to asking");
        await mode("auto-accept-edits");
        await turn("again", "edits accepted");
        await mode("auto");
        await turn("again", "auto");
        await mode("full-access");
        await turn("again", "access raised to full");
        await selection(agent.models[1]);
        await turn("again", "model switched");
        await selection(agent.models[1], [agent.option, ...(agent.also ?? [])]);
        await turn("again", "effort switched");
        await turn("again", "nothing changed");
        if (name === "claudeAgent") {
          await turn("/clear", "the conversation cleared");
          await mode("approval-required");
          await turn("again", "a new process after clearing");
          const held = await chat("background");
          await held.turn("start a background job", "a job left running");
          // With the job running the change is refused, in both servers' own words.
          const refused = await held
            .change("thread.runtime-mode.set", { runtimeMode: "approval-required" })
            .then(
              () => "accepted",
              (error: Error) => /"message":"([^"]*)"/.exec(error.message)?.[1] ?? error.message,
            );
          steps.push([`${name}: access lowered with the job running`, refused]);
          await held.turn("again", "the next turn after that");
          // A new model or effort needs a new process, which would end the job.
          for (const [label, model, options] of [
            ["another model with the job running", agent.models[1], []],
            [
              "thinking off with the job running",
              "claude-haiku-4-5",
              [{ id: "thinking", value: false }],
            ],
          ] as const) {
            const answered = await held
              .change("thread.model-selection.set", {
                modelSelection: { instanceId: name, model, options },
              })
              .then(
                () => "accepted",
                (error: Error) => /"message":"([^"]*)"/.exec(error.message)?.[1] ?? error.message,
              );
            steps.push([`${name}: ${label}`, answered]);
            if (answered === "accepted") {
              await held.turn("again", `the turn after ${label}`).catch(async (error: Error) => {
                await step(`${label}: ${error.message.replaceAll(/run-attempt:\S+/g, "")}`);
              });
            }
          }
        }
      } catch (error) {
        // Both lists are still compared, up to where this one stopped.
        await step(`stopped: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
    socket.close();
  } finally {
    if (process.env.DEBUG_NODE && kind === "node") {
      console.log(
        server
          .output()
          .split("\n")
          .filter((line) => /error|cause/i.test(line))
          .slice(-40)
          .join("\n"),
      );
    }
    await server.stop();
  }
  return steps;
}

const node = await see("node");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
const rust = await see("rust");
let passed = 0;
let failed = 0;
const rustSteps = new Map(rust);
for (const [name, expected] of node) {
  const actual = rustSteps.get(name);
  try {
    NodeAssert.ok(!name.includes(": stopped"), "the Node server did not finish");
    NodeAssert.deepStrictEqual(actual, expected);
    passed += 1;
    console.log(`SAME    ${name}`);
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}
for (const [name] of rust.filter(([name]) => !node.some(([other]) => other === name))) {
  failed += 1;
  console.log(`ONLY RUST ${name}`);
}
console.log(`Between turns comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
