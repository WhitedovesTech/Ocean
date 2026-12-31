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
import * as NodeSqlite from "node:sqlite";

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
  /** Usage access is on. Neither server may read OpenCode's stored key even so. */
  readonly allowed?: boolean;
  /** Checks the instance of an earlier step again, so it has limits to keep. */
  readonly again?: string;
  /** OpenCode's data folder; none of these cases may hold a usable key. */
  readonly data?: string;
  readonly environment?: Record<string, string>;
}

const dataFolder = (name: string, files: { auth?: string; stored?: Json } = {}) => {
  const home = NodePath.join(run, "data", name);
  NodeFS.mkdirSync(NodePath.join(home, "opencode"), { recursive: true });
  if (files.auth !== undefined) {
    NodeFS.writeFileSync(NodePath.join(home, "opencode", "auth.json"), files.auth);
  }
  if (files.stored) {
    const database = new NodeSqlite.DatabaseSync(NodePath.join(home, "opencode", "opencode.db"));
    database.exec(
      "CREATE TABLE credential (id TEXT, integration_id TEXT, value TEXT, active INTEGER, time_created INTEGER)",
    );
    const add = database.prepare("INSERT INTO credential VALUES (?, ?, ?, ?, ?)");
    for (const [index, [integration, value]] of Object.entries(files.stored).entries()) {
      add.run(`c${index}`, integration, JSON.stringify(value), null, index);
    }
    database.close();
  }
  return home;
};
const noData = dataFolder("none");

const AT = 1_900_000_000_000;
const meter = (percent: number, limited = false) => ({ percent, limited, resetsAt: AT + percent });
const spend = (id: string, more: Json) => ({
  id,
  limit: 20,
  spent: 5,
  scope: "each",
  per: "set",
  coverage: "all",
  models: [],
  shared: false,
  resetsAt: AT + 0.5,
  ...more,
});
const used = (modelID: string, spent?: number) => ({
  providerID: "openai",
  modelID,
  name: modelID.toUpperCase(),
  ...(spent === undefined ? {} : { spent }),
});
const workspace = (data: Json, more: Json = {}) => ({
  usage: {
    body: {
      location: { directory: "C:\\fake" },
      data: {
        workspace: { id: "w1", name: " Made up ", usageURL: "https://console.invalid/usage" },
        budgets: [],
        ...data,
        ...more,
      },
    },
  },
});
const go = { rolling: meter(12.5), weekly: meter(140), monthly: meter(3, true) };
const everything = workspace({
  go,
  budgets: [
    spend("z-each-model", {
      per: "model",
      coverage: "models",
      models: [used("gpt-9", 30), used("gpt-8", 1)],
    }),
    spend("unknown-spend", {
      per: "model",
      coverage: "models",
      models: [used("gpt-9", 30), used("gpt-8")],
    }),
    spend("set", { coverage: "models", scope: "combined", models: [used("gpt-9")] }),
    spend("nothing-chosen", { coverage: "models", shared: true }),
    spend("most", { per: "model" }),
    spend("all", { spent: 7, limit: 0 }),
  ],
});
const withConsole = {
  ...catalog,
  providers: [
    ...providers,
    { id: "zen", name: "Zen", integrationID: "opencode", activation: "auto", package: "" },
    { id: "opencode-go", name: "Go", integrationID: "opencode", activation: "auto", package: "" },
  ],
};
const configured = { serverUrl: url, serverPassword: "made-up-password", binaryPath: program };
const local = { serverUrl: "", binaryPath: program };
/** A server too old for limits, so there are none to show. */
const tooOld = { ...catalog, usage: { status: 404, body: {} } };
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
  { name: "limits of a workspace", config: configured, serving: { ...withConsole, ...everything } },
  {
    name: "limits that then fail",
    config: configured,
    again: "limits of a workspace",
    serving: { ...catalog, usage: { status: 500, body: "broken" } },
  },
  {
    name: "a workspace that only pays as it goes",
    config: configured,
    serving: { ...catalog, ...workspace({}) },
  },
  {
    name: "that workspace with sign-in files allowed",
    config: configured,
    serving: { ...catalog, ...workspace({}) },
    allowed: true,
  },
  {
    name: "a Go plan and no web address",
    config: configured,
    serving: {
      ...catalog,
      ...workspace({ go }, { workspace: { id: "w2", usageURL: "file:///nowhere" }, budgets: [] }),
    },
  },
  {
    name: "no workspace",
    config: configured,
    serving: {
      ...catalog,
      usage: { body: { location: { directory: "x" }, data: null } },
    },
  },
  {
    name: "a sign-in that ran out",
    config: configured,
    serving: {
      ...catalog,
      usage: { status: 401, body: { message: " Console sign-in expired. " } },
    },
  },
  {
    name: "a budget Ocean cannot read",
    config: configured,
    serving: { ...catalog, ...workspace({ budgets: [spend("odd", { scope: "everyone" })] }) },
  },
  {
    name: "an answer without its data",
    config: configured,
    serving: { ...catalog, usage: { body: { location: { directory: "x" } } } },
  },
  {
    name: "a server too old for limits",
    config: configured,
    serving: { ...catalog, usage: { status: 404, body: {} } },
  },
  {
    name: "a server that shows its page instead",
    config: configured,
    serving: {
      ...catalog,
      usage: { type: "text/html; charset=utf-8", body: "<html></html>" },
    },
    allowed: true,
  },
  { name: "the program with a workspace", config: local, installed: { ...catalog, ...everything } },
  { name: "the program, no key filed", config: local, installed: tooOld, allowed: true },
  {
    name: "the program, a sign-in that is no key",
    config: local,
    installed: tooOld,
    allowed: true,
    data: dataFolder("oauth", { auth: JSON.stringify({ "opencode-go": { type: "oauth" } }) }),
  },
  {
    name: "the program, a sign-in file that is broken",
    config: local,
    installed: tooOld,
    allowed: true,
    data: dataFolder("broken", { auth: "{" }),
  },
  {
    name: "the program, a sign-in given inline that is broken",
    config: local,
    installed: tooOld,
    allowed: true,
    environment: { OPENCODE_AUTH_CONTENT: "[]" },
  },
  {
    name: "the program, an account on another server",
    config: local,
    installed: tooOld,
    allowed: true,
    data: dataFolder("elsewhere", {
      stored: {
        opencode: {
          type: "key",
          key: "made-up",
          metadata: { server: "https://console.invalid/console" },
        },
        "opencode-go": { type: "oauth" },
      },
    }),
  },
  { name: "turned off, files allowed", config: local, enabled: false, allowed: true },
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
      const id = step.again
        ? `opencode_${CASES.findIndex((other) => other.name === step.again)}`
        : `opencode_${index}`;
      const environment = {
        // Never the real folders or keys of whoever runs this.
        XDG_DATA_HOME: step.data ?? noData,
        OPENCODE_API_KEY: "",
        OPENCODE_AUTH_CONTENT: "",
        OPENCODE_DB: "opencode.db",
        ...step.environment,
      };
      const asked = requests.length;
      const programLog = NodePath.join(run, "opencode-requests.log");
      NodeFS.writeFileSync(programLog, "");
      await socket.call("server.updateSettings", {
        patch: {
          providerInstances: {
            ...off,
            [id]: {
              driver: "opencode",
              enabled: step.enabled ?? true,
              config: step.config,
              ...(step.allowed ? { usageAccess: "allowed" } : {}),
              environment: Object.entries(environment).map(([name, value]) => ({
                name,
                value,
                sensitive: false,
              })),
            },
          },
        },
      });
      await sleep(500);
      await socket.call("server.refreshProviders", { instanceId: id });
      await sleep(1_000);
      let row: Json | undefined;
      // A new instance can still be on its first check when the refresh returns.
      for (const deadline = Date.now() + 30_000; ; await sleep(250)) {
        const reply = (await socket.call("server.getConfig", {})) as {
          exit: { value: { providers: Array<Json> } };
        };
        row = reply.exit.value.providers.find((entry) => entry.instanceId === id);
        if (!String(row?.message).includes("has not been checked") || Date.now() > deadline) break;
      }
      // Times are the run's own, and only Node checks for usage and newer versions.
      const text = JSON.stringify(row ?? null, (key, value: unknown) =>
        key === "checkedAt" && typeof value === "string" ? "<time>" : value,
      );
      const lines = [
        ...requests.slice(asked),
        ...NodeFS.readFileSync(programLog, "utf8").split("\n"),
      ];
      const limitsAsked = [...new Set(lines.filter((line) => line.includes("/usage/limits")))];
      rows.push([step.name, { ...JSON.parse(text), limitsAsked }]);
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
