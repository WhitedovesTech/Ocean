#!/usr/bin/env node
// Sends the Node server and the Rust server the same settings changes and
// compares each answer, the settings file it leaves, and the secrets it stores.
//
//   node scripts/rust-compare/compare-settings-write-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { ServerSettings } from "@ocean/contracts";
import * as Schema from "effect/Schema";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args, restrictedCookie, outcomeOf } = openWorkspace("settings-write");
const decode = Schema.decodeUnknownSync(ServerSettings);
const encode = Schema.encodeSync(ServerSettings);

type Step = readonly [name: string, payload: Json];
const patch = (name: string, value: Json, extra: Json = {}): Step => [
  name,
  { patch: value, ...extra },
];
const mutate = (name: string, providerInstanceMutation: Json): Step => [
  name,
  { patch: {}, providerInstanceMutation },
];

const hidden = "\u2022".repeat(6);
const variable = (name: string, value: string, sensitive: boolean, more: Json = {}) => ({
  name,
  value,
  sensitive,
  ...more,
});
const instance = (driver: string, more: Json = {}) => ({ driver, enabled: true, ...more });
const stdio = (env: Json[], command = "tool") => ({
  transport: { type: "stdio", command, args: [], env },
});
const approval = (tool: string, server = "ocean") => ({
  projectId: "project-1",
  instanceId: "codex",
  server,
  tool,
});

const STEPS: Step[] = [
  patch("plain", { environmentName: "compare", defaultAutoPull: true }),
  patch("back to default", { defaultAutoPull: false }),
  patch("padded text", { branchNamePrefix: "  mine  " }),
  patch("favorite", { setModelFavorites: [{ provider: "codex", model: "a", favorite: true }] }),
  patch("another favorite", {
    setModelFavorites: [
      { provider: "codex", model: "b", favorite: true },
      { provider: "codex", model: "a", favorite: false },
    ],
  }),
  patch("hide", { setModelsHidden: [{ provider: "codex", model: "a", hidden: true }] }),
  patch("order", { setProviderModelOrder: { provider: "claudeAgent", modelOrder: ["x", "y"] } }),
  patch("migrate over saved", {
    migrateModelPreferences: { favorites: [{ provider: "codex", model: "old" }] },
  }),
  patch("replace preferences", {
    providerModelPreferences: { codex: { hiddenModels: ["z"], modelOrder: [] } },
  }),
  patch("text generation options", {
    textGenerationModelSelection: { options: [{ id: "reasoningEffort", value: "high" }] },
  }),
  patch("text generation model", { textGenerationModelSelection: { model: "another" } }),
  patch("background profile", { backgroundActivityProfile: "battery-saver" }),
  patch("fetch interval", { automaticGitFetchInterval: 45_000 }),
  patch("background overrides", {
    backgroundActivity: { overrides: { pauseWhenOnBattery: false } },
  }),
  patch("background balanced", { backgroundActivityProfile: "balanced" }),
  patch("old compaction switch", { compactIdleThreads: true }),
  patch("old compaction off", { compactIdleThreads: false }),
  patch("compaction mode", { idleCompaction: "off" }),
  patch("cleanup rules", { storageCleanup: { worktreeAfterDays: 14, logsAfterDays: 30 } }),
  patch("worktree cleanup", { worktreeCleanup: { mode: "custom", rules: {} } }),
  patch("worktree cleanup rule", {
    worktreeCleanup: { mode: "custom", rules: { worktreeOnMerge: true } },
  }),
  patch("worktree cleanup off", { worktreeCleanup: { mode: "off" } }),
  patch("worktree cleanup unset", { worktreeCleanup: null }),
  patch("worktrees folder", { worktreesDirectory: "C:\\trees-one" }),
  patch("worktrees folder again", { worktreesDirectory: "C:\\trees-two" }),
  patch("worktrees folder back", { worktreesDirectory: "C:\\trees-one" }),
  patch("voice key", { cloudSpeechCredentials: { openai: "speech-one", gemini: "speech-two" } }),
  patch("voice key echoed", { cloudSpeechCredentials: { openai: hidden } }),
  patch("voice key cleared", { cloudSpeechCredentials: { gemini: "" } }),
  patch("secret provider", {
    secretProviders: {
      op: { kind: "one_password", label: "Passwords", config: { account: "my-team" } },
    },
  }),
  patch("voice reference", {
    cloudSpeechCredentials: {
      elevenlabs: { provider: "op", reference: "op://vault/item/field" },
    },
  }),
  patch("reference echoed", { cloudSpeechCredentials: { elevenlabs: hidden } }),
  patch("unknown secret provider", {
    secretProviders: { later: { kind: "later_kind", label: "Later", config: {} } },
  }),
  patch("bad account", {
    secretProviders: { bad: { kind: "one_password", label: "Bad", config: { account: "-x" } } },
  }),
  patch("secret provider removed", { secretProviders: { op: null } }),
  mutate("create instance", {
    operation: "create",
    instanceId: "open",
    instance: instance("opencode", {
      config: { serverUrl: "http://127.0.0.1:1", serverPassword: "server-secret" },
      environment: [variable("FLAG", "visible", false), variable("TOKEN", "variable-secret", true)],
    }),
  }),
  mutate("create it again", {
    operation: "create",
    instanceId: "open",
    instance: instance("opencode"),
  }),
  mutate("save echoed", {
    operation: "upsert",
    instanceId: "open",
    instance: instance("opencode", {
      config: { serverUrl: "http://127.0.0.1:1", serverPassword: hidden },
      environment: [
        variable("FLAG", "visible", false),
        variable("TOKEN", "", true, { valueRedacted: true }),
      ],
    }),
  }),
  mutate("address changed", {
    operation: "upsert",
    instanceId: "open",
    instance: instance("opencode", {
      config: { serverUrl: "http://127.0.0.1:2", serverPassword: hidden },
      environment: [variable("TOKEN", "new-variable-secret", true)],
    }),
  }),
  mutate("variable made plain", {
    operation: "upsert",
    instanceId: "open",
    instance: instance("opencode", { environment: [variable("TOKEN", "shown", false)] }),
  }),
  mutate("work instance", {
    operation: "create",
    instanceId: "work",
    instance: instance("codex", { environment: [variable("KEY", "work-secret", true)] }),
  }),
  patch("name the work instance", {
    defaultModelSelection: { instanceId: "work", model: "a" },
    textGenerationModelSelection: { instanceId: "work", model: "a" },
    setModelFavorites: [{ provider: "work", model: "a", favorite: true }],
    setModelsHidden: [{ provider: "work", model: "a", hidden: true }],
  }),
  mutate("remove the work instance", { operation: "remove", instanceId: "work" }),
  mutate("reset a built-in", {
    operation: "upsert",
    instanceId: "codex",
    instance: instance("codex"),
  }),
  mutate("remove the built-in", { operation: "remove", instanceId: "codex" }),
  patch("source control tokens", {
    sourceControlHosts: { github: { tokens: { "Example.Invalid": "github-secret" } } },
  }),
  patch("another host token", {
    sourceControlHosts: {
      github: { tokens: { "other.invalid": "github-two", "example.invalid": hidden } },
    },
  }),
  patch("bitbucket", {
    sourceControlHosts: {
      bitbucket: { email: "someone@example.invalid", apiToken: "bitbucket-secret" },
    },
  }),
  patch("tokens cleared", { sourceControlHosts: { github: { tokens: {} } } }),
  patch("usage source", {
    usageLimitSources: {
      proxy: { kind: "cliproxy", url: "http://127.0.0.1:1", managementKey: "proxy-secret" },
    },
  }),
  patch("usage source moved", {
    usageLimitSources: {
      proxy: { kind: "cliproxy", url: "http://127.0.0.1:2", managementKey: hidden },
    },
  }),
  patch("usage source removed", { usageLimitSources: { proxy: null } }),
  patch("mcp server", {
    mcpServers: {
      files: stdio([variable("KEY", "mcp-secret", true), variable("PLAIN", "p", false)]),
    },
  }),
  patch("mcp server renamed", {
    mcpServers: {
      files: null,
      moved: stdio([
        variable("KEY", "", true, {
          valueRedacted: true,
          storedAs: { server: "files", variable: "KEY" },
        }),
      ]),
    },
  }),
  patch("mcp server removed", { mcpServers: { moved: null } }),
  patch("mcp off", { setAgentMcpServerOff: { name: "files", off: true } }),
  patch("mcp eager", { setMcpServerEager: { name: "files", eager: true } }),
  patch("mcp not eager", { setMcpServerEager: { name: "files", eager: false } }),
  patch("approve", { rememberCodexMcpToolApproval: approval("read") }),
  patch("approve twice", { rememberCodexMcpToolApproval: approval("read") }),
  patch("revoke", { revokeCodexMcpToolApprovals: [approval("read")] }),
  patch("revoke unknown server", {
    revokeCodexMcpToolApprovals: [approval("read", "files")],
  }),
  patch("theme from a client", { defaultTheme: "mine", defaultSidebarRowLayout: {} }),
  patch("project overrides", {
    projectSettingsOverrides: {
      "project-1": {
        branchNamePrefix: "p",
        providerInstances: { codex: { enabled: false } },
        mcpServers: { web: stdio([variable("K", "project-secret", true)]) },
      },
    },
  }),
  patch("project override replaced", {
    projectSettingsOverrides: { "project-1": { defaultAutoPull: true } },
  }),
  patch("legacy project map", { projectAutoPullOverrides: { "project-1": false } }),
  patch("project mcp removed", {
    removeProjectMcpServer: { projectId: "project-1", name: "web" },
  }),
  patch("project overrides removed", { projectSettingsOverrides: { "project-1": null } }),
  patch("prices", {
    usagePriceOverrides: {
      model: { inputCostPerMillionTokens: 1, outputCostPerMillionTokens: 2 },
    },
  }),
  patch("wrong price", { usagePriceOverrides: { model: { inputCostPerMillionTokens: 1 } } }),
  patch("price removed", { usagePriceOverrides: { model: null } }),
  patch("observability", { observability: { otlpTracesUrl: "http://u:otlp@127.0.0.1:1/v1" } }),
  patch("unknown key", { notASetting: 1 }),
  patch("wrong type", { defaultAutoPull: "yes" }),
  patch("wrong nested", { textGenerationModelSelection: { model: 3 } }),
  patch("wrong map entry", { mcpServers: { files: { transport: { type: "carrier" } } } }),
  patch("sparse result", { environmentName: "sparse" }, { sparseResult: true }),
];

const sorted = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => [key, sorted(entry)]),
  );
};

const SETTING_SECRETS =
  /^(provider-|voice-|source-control-|usage-limit-|text-generator-|mcp-env-|mcp-project-)/;

async function changes(kind: Kind) {
  const state = NodePath.join(run, kind === "node" ? "node/userdata" : "rust-state");
  const server = await start(kind, 0);
  const results: Array<[string, unknown]> = [];
  const readFile = () => {
    const path = NodePath.join(state, "settings.json");
    const text = NodeFS.existsSync(path) ? NodeFS.readFileSync(path, "utf8") : "{}";
    return JSON.parse(text) as Json;
  };
  const secrets = () => {
    const folder = NodePath.join(state, "secrets");
    return Object.fromEntries(
      (NodeFS.existsSync(folder) ? NodeFS.readdirSync(folder) : [])
        .filter((name) => SETTING_SECRETS.test(name))
        .map((name) => [name, NodeFS.readFileSync(NodePath.join(folder, name), "utf8")]),
    );
  };
  // What a client makes of a reply: the contract fills what is left out.
  const decoded = (value: unknown) => {
    if (value === null) return null;
    const { sparseWire, ...settings } = value as Json;
    try {
      return { sparseWire: sparseWire ?? null, settings: encode(decode(settings)) };
    } catch (error) {
      // Kept as sent, so the difference is reported.
      return { unreadable: String(error).slice(0, 300), settings };
    }
  };
  try {
    const socket = await connect(
      server,
      server.cookie,
      "&clientCapabilities=settingsSecretReferences",
    );
    for (const [name, payload] of STEPS) {
      const reply = await socket.call("server.updateSettings", payload);
      results.push([`${name}: reply`, outcomeOf(reply, decoded)]);
      // Node fills defaults into what it reads; the file is compared as written.
      const file = readFile();
      // Markers of the load-time migrations, which run on Node's first start.
      delete file.providerDisplayNamesMigrated;
      delete file.projectSettingsFolded;
      results.push([`${name}: file`, file]);
      results.push([`${name}: secrets`, secrets()]);
    }
    const read = await socket.call("server.getSettings", {});
    results.push(["read back", outcomeOf(read, decoded)]);
    socket.close();
    const limited = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    for (const [name, payload] of [
      STEPS[0]!,
      patch("providers without permission", { providerInstances: {} }),
    ]) {
      const reply = await limited.call("server.updateSettings", payload);
      results.push([`${name} without permission`, outcomeOf(reply, (value) => value)]);
    }
    limited.close();
  } finally {
    await server.stop();
  }
  return results;
}

const node = await changes("node");
const rust = await changes("rust");
let passed = 0;
let failed = 0;
const show = (value: unknown) =>
  JSON.stringify(sorted(value))
    .replaceAll(JSON.stringify(run).slice(1, -1), "<run>")
    .replace(/(node\\\\userdata|rust-state)/g, "<state>");
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const step = node[index]?.[0] ?? rust[index]![0];
  const expected = show(node[index]?.[1] ?? null);
  const actual = show(rust[index]?.[1] ?? null);
  if (expected === actual) {
    passed++;
    console.log(`PASS ${step}${args.includes("--show") ? ` ${actual}` : ""}`);
  } else {
    failed++;
    if (args.includes("--full")) console.log(`FULL ${step} ${actual}`);
    let at = 0;
    while (expected[at] === actual[at]) at++;
    const from = Math.max(0, at - 200);
    console.log(
      `FAIL ${step}\n  node=…${expected.slice(from, at + 400)}\n  rust=…${actual.slice(from, at + 400)}`,
    );
  }
}
console.log(`\nSettings write comparison: ${passed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
