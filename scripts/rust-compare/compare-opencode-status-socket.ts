#!/usr/bin/env node
// Points both servers at the same fake OpenCode 2, as a configured server and as
// a program, and compares the OpenCode row each sends in every state.
//
//   node scripts/rust-compare/compare-opencode-status-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

import { createOpenCode } from "./fake-opencode.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-status");

const model = (providerID: string, id: string, name: string, more: Json = {}) => ({
  id,
  modelID: id,
  providerID,
  name,
  capabilities: { tools: true, input: ["text"], output: ["text"] },
  variants: [],
  time: { released: 1_700_000_000_000 },
  cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
  status: "active",
  enabled: true,
  limit: { context: 200_000, output: 8_000 },
  ...more,
});
const variants = (...ids: string[]) => ids.map((id) => ({ id }));

/** Names, families, prices and variants that each decide something. */
const models = [
  model("openai", "gpt-9", "GPT 9", {
    family: "gpt",
    variants: variants("low", "medium", "high", "xhigh"),
    time: { released: 1_800_000_000_000 },
  }),
  model("openai", "gpt-8", "gpt 8", { family: "gpt", variants: variants("low", "high") }),
  model("anthropic", "claude-opus-5", "Claude Opus 5", {
    family: "opus",
    variants: variants("high", "max"),
    cost: [{ input: 5, output: 25, cache: { read: 0, write: 0 } }],
  }),
  model("anthropic", "claude-opus-5-5", "Claude Opus 5.5", {
    family: "opus",
    variants: variants("only-one"),
    time: { released: 1_800_000_000_000 },
  }),
  model("google", "gemini-4-carbon", "Gemini 4 Carbon", { variants: variants("low", "none") }),
  model("local", "llama-3-8b", "Llama 3 8B", { family: "llama", cost: [] }),
  model("local", "llama-3-70b", "Llama 3 70B", {
    family: "llama",
    cost: [],
    time: { released: 1_800_000_000_000 },
  }),
  model("opencode", "zen", "Zen", { status: "deprecated", variants: variants("medium_x") }),
];
const providers = [
  ["openai", "OpenAI"],
  ["anthropic", "Anthropic"],
  ["google", " Google "],
  ["opencode", "OpenCode"],
].map(([id, name]) => ({ id, name, activation: "auto", package: "" }));
const catalog = { models, providers, fallback: model("google", "gemini-4-carbon", "Gemini") };

const free = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

/** What the configured server answers now. */
let serving: Json = catalog;
let serverPassword = "made-up-password";
const requests: string[] = [];
const fake = createOpenCode(
  () => serving,
  () => serverPassword,
  (line) => requests.push(line),
);
await new Promise<void>((resolve) => fake.listen(0, "127.0.0.1", () => resolve()));
const url = `http://127.0.0.1:${(fake.address() as NodeNet.AddressInfo).port}`;
const nobody = `http://127.0.0.1:${await free()}`;

// The program both servers can be given: a command file that runs the fake.
const stateFile = NodePath.join(run, "opencode-state.json");
const program = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  program,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-opencode.ts")}" "${stateFile}" %*\r\n`,
);
NodeFS.writeFileSync(stateFile, JSON.stringify(catalog));

interface Case {
  readonly name: string;
  readonly config: Json;
  readonly enabled?: boolean;
  readonly serving?: Json;
  readonly installed?: Json;
}
const configured = { serverUrl: url, serverPassword: "made-up-password", binaryPath: program };
const local = { serverUrl: "", binaryPath: program };
const CASES: ReadonlyArray<Case> = [
  { name: "turned off", config: configured, enabled: false },
  { name: "a configured server", config: configured },
  {
    name: "with models added in settings",
    config: {
      ...configured,
      customModels: [{ slug: "openai/gpt-9", name: "Nine" }, "local/mine", { slug: "x/y" }],
    },
  },
  { name: "a refused password", config: { ...configured, serverPassword: "wrong" } },
  { name: "nobody listening", config: { ...configured, serverUrl: nobody } },
  { name: "not an address", config: { ...configured, serverUrl: "ftp://files.invalid" } },
  { name: "something else listening", config: configured, serving: { page: true } },
  { name: "no models yet", config: configured, serving: { models: [], providers } },
  { name: "a model list that fails", config: configured, serving: { ...catalog, broken: true } },
  { name: "the program", config: local },
  {
    name: "a program that is not there",
    config: { ...local, binaryPath: NodePath.join(run, "missing.exe") },
  },
  {
    name: "a program that will not say its version",
    config: local,
    installed: { noVersion: true },
  },
  { name: "a program that prints no version", config: local, installed: { version: "soon" } },
];

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

async function see(kind: Kind) {
  const state = stateOf(kind);
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  const off = {
    codex: { driver: "codex", enabled: false },
    claudeAgent: { driver: "claudeAgent", enabled: false },
  };
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({ enableProviderUpdateChecks: false, providerInstances: off }),
  );
  const server = await start(kind, 0);
  const rows: Array<readonly [string, unknown]> = [];
  try {
    const socket = await connect(server);
    for (const [index, step] of CASES.entries()) {
      serving = step.serving ?? catalog;
      NodeFS.writeFileSync(stateFile, JSON.stringify(step.installed ?? catalog));
      // A new name each step, so neither server answers from what it had.
      const id = `opencode_${index}`;
      await socket.call("server.updateSettings", {
        patch: {
          providerInstances: {
            ...off,
            [id]: { driver: "opencode", enabled: step.enabled ?? true, config: step.config },
          },
        },
      });
      await sleep(500);
      await socket.call("server.refreshProviders", { instanceId: id });
      await sleep(1_000);
      const reply = (await socket.call("server.getConfig", {})) as {
        exit: { value: { providers: Array<Json> } };
      };
      const row = reply.exit.value.providers.find((entry) => entry.instanceId === id);
      // Times are the run's own, and only Node checks for usage and newer versions.
      const text = JSON.stringify(row ?? null, (key, value: unknown) =>
        key === "checkedAt" && typeof value === "string" ? "<time>" : value,
      );
      rows.push([step.name, JSON.parse(text)]);
    }
    // A thread on the last working server must run, not only be listed.
    serving = catalog;
    await socket.call("server.updateSettings", {
      patch: {
        providerInstances: {
          ...off,
          chat: { driver: "opencode", enabled: true, config: configured },
        },
      },
    });
    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await socket.call("orchestration.launchThread", {
      commandId: "launch",
      creationSource: "web",
      threadId: "t1",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "chat", model: "openai/gpt-9" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: "m1", text: "hello", attachments: [] },
    });
    const deadline = Date.now() + 60_000;
    let turn: unknown = "no reply";
    while (Date.now() < deadline) {
      const found = (await socket.call("orchestration.getThreadProjection", {
        threadId: "t1",
      })) as {
        exit: {
          value?: {
            runs: Array<{ status: string }>;
            messages: Array<{ role: string; text: string }>;
          };
        };
      };
      const thread = found.exit.value;
      turn = {
        runs: thread?.runs.map((run) => run.status),
        messages: thread?.messages.map((message) => [message.role, message.text]),
      };
      if (thread?.runs.some((run) => run.status === "completed" || run.status === "failed")) break;
      await sleep(200);
    }
    rows.push(["a turn", { turn }]);
    socket.close();
  } finally {
    if (process.env.DEBUG_NODE && kind === "node") {
      console.log(
        server
          .output()
          .split("\n")
          .filter((line) => /opencode|error|cause/i.test(line))
          .slice(-60)
          .join("\n"),
      );
    }
    await server.stop();
  }
  return rows;
}

const node = await see("node");
const rust = await see("rust");
fake.closeAllConnections();
fake.close();
let passed = 0;
let failed = 0;
for (const [index, [name, expected]] of node.entries()) {
  const actual = rust[index]![1] as Json | null;
  const fields = new Set([...Object.keys((expected ?? {}) as Json), ...Object.keys(actual ?? {})]);
  for (const field of fields) {
    try {
      NodeAssert.deepStrictEqual(actual?.[field], (expected as Json | null)?.[field]);
      passed += 1;
    } catch {
      failed += 1;
      console.log(
        `DIFFER  ${name}: ${field}\n  node=${JSON.stringify((expected as Json | null)?.[field])?.slice(0, 900)}\n  rust=${JSON.stringify(actual?.[field])?.slice(0, 900)}`,
      );
    }
  }
  console.log(`CHECKED ${name}: node says ${String((expected as Json | null)?.message)}`);
}
if (process.env.DEBUG_RUST) console.log([...new Set(requests)].join("\n"));
console.log(`OpenCode status socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
