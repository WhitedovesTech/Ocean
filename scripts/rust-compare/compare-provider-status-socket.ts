#!/usr/bin/env node
// Gives the Node server and the Rust server the same provider instances, each
// run by a scripted stand-in (`fake_cli`), and compares what each says of them
// and how each ran them.
//
//   node scripts/rust-compare/compare-provider-status-socket.ts \
//     --rust-bin <ocean-server.exe> --fake <fake_cli.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args, outcomeOf, sleep, project } = openWorkspace("provider-status");
const fakeBin = args[args.indexOf("--fake") + 1];
if (!args.includes("--fake") || !fakeBin || !NodeFS.existsSync(fakeBin)) {
  throw new Error("Pass --fake <fake_cli.exe>");
}

const reasoning = ["low", "medium", "high"].map((reasoningEffort) => ({
  reasoningEffort,
  description: reasoningEffort,
}));
const codexModel = (model: string, extra: Json = {}) => ({
  id: model,
  model,
  displayName: model.toUpperCase(),
  description: "",
  hidden: false,
  isDefault: false,
  defaultReasoningEffort: "low",
  supportedReasoningEfforts: reasoning,
  ...extra,
});

/** A signed-in Codex with models, skills and limits. */
function codexReplies(change: Json = {}): Json {
  return {
    initialize: {
      result: {
        userAgent: "Ocean/0.159.0 (Windows 11; x86_64)",
        codexHome: NodePath.join(run, "no-catalog-cache"),
        platformFamily: "windows",
        platformOs: "windows",
      },
    },
    "account/read": {
      result: {
        account: { type: "apiKey" },
        requiresOpenaiAuth: true,
      },
    },
    "skills/list": {
      result: {
        data: [
          {
            cwd: project,
            errors: [],
            skills: [
              {
                name: "review",
                path: "C:/skills/review",
                enabled: true,
                description: "Reviews a change",
                scope: "user",
                interface: { displayName: "Review", shortDescription: "Review it" },
              },
              {
                name: "off",
                path: "C:/skills/off",
                enabled: false,
                description: "",
                scope: "repo",
              },
            ],
          },
        ],
      },
    },
    "model/list": {
      result: {
        data: [
          codexModel("gpt-5.6-sol", { isDefault: true, inputModalities: ["text", "audio"] }),
          codexModel("gpt-6-astra", {
            serviceTiers: [{ id: "priority", name: "Fast", description: "Faster" }],
            defaultServiceTier: "priority",
            availableAccessPrograms: { cyber: ["standard", "daybreakBlue"] },
          }),
        ],
        nextCursor: "second",
      },
      pages: {
        second: {
          result: {
            data: [codexModel("gpt-6-luna", { additionalSpeedTiers: ["fast"] })],
            nextCursor: null,
          },
        },
      },
    },
    "config/read": { result: { config: {}, origins: {} } },
    "account/rateLimits/read": {
      result: {
        accountId: "workspace-1",
        rateLimits: {
          limitId: "codex",
          planType: "pro",
          primary: { usedPercent: 25, resetsAt: 1_893_456_000, windowDurationMins: 300 },
          secondary: { usedPercent: 101, resetsAt: 1_893_456_000 },
          individualLimit: {
            limit: "100",
            used: "40",
            remainingPercent: 60,
            resetsAt: 1_893_456_000,
          },
        },
        rateLimitResetCredits: {
          availableCount: 2,
          credits: [
            {
              id: "credit-1",
              grantedAt: 1_800_000_000,
              resetType: "codexRateLimits",
              status: "available",
              expiresAt: 1_893_456_000,
            },
          ],
        },
      },
    },
    "configRequirements/read": {
      result: { requirements: { allowedSandboxModes: ["read-only", "workspace-write"] } },
    },
    ...change,
  };
}

const claudeControl = (account: Json, change: Json = {}): Json => ({
  initialize: {
    commands: [
      { name: "init", description: "Make a CLAUDE.md", argumentHint: "" },
      { name: "Compact", description: "Again", argumentHint: "<how>" },
      { name: " ", description: "blank", argumentHint: "" },
    ],
    agents: [],
    output_style: "default",
    available_output_styles: [],
    models: [],
    account,
    pid: 1,
  },
  get_usage: {
    rate_limits_available: true,
    rate_limits: {
      five_hour: { utilization: 12.5, resets_at: "2030-01-01T00:00:00+00:00" },
      seven_day: { utilization: 130, resets_at: null },
      model_scoped: [{ display_name: "Claude Opus 5.6", utilization: 3, resets_at: null }],
      spend: {
        enabled: true,
        used: { amount_minor: 250, currency: "USD", exponent: 2 },
        limit: { amount_minor: 1000, currency: "USD", exponent: 2 },
      },
      extra_usage: { is_enabled: true, monthly_limit: 0, used_credits: 0, utilization: 0 },
    },
  },
  get_settings: { effective: {}, sources: [] },
  ...change,
});

interface Instance {
  readonly driver: "codex" | "claudeAgent" | "antigravity";
  readonly scenario?: Json;
  readonly config?: Json;
  readonly entry?: Json;
  /** Whether the instance's private profile holds a sign-in. */
  readonly token?: boolean;
}

const fakeFolder = (id: string) => NodePath.join(run, "fakes", id);
const emptyFolder = NodePath.join(run, "empty-home");

/**
 * An `agy` found on this PATH alone. Its home and app data are empty folders, so
 * neither server can reach a real install; Node needs itself for its own check.
 */
const antigravityEnvironment = (id: string) =>
  Object.entries({
    PATH: [fakeFolder(id), NodePath.dirname(process.execPath)].join(NodePath.delimiter),
    USERPROFILE: emptyFolder,
    LOCALAPPDATA: emptyFolder,
    HOME: emptyFolder,
  }).map(([name, value]) => ({ name, value, sensitive: false }));

const antigravity = (
  id: string,
  change: Partial<Instance> & { readonly entry?: Json } = {},
): Instance => ({
  driver: "antigravity",
  ...change,
  entry: { enabled: true, environment: antigravityEnvironment(id), ...change.entry },
});

/** `agy usage --json`, with a family of each kind and one bucket never used. */
const usageOutput = {
  status: "SUCCESS",
  command: {
    name: "usage",
    data: {
      groups: [
        {
          name: "Claude and GPT models",
          buckets: [
            { id: "3p-weekly", window: "weekly", remaining_fraction: 0.4 },
            {
              id: "3p-5h",
              window: "5h",
              remaining_fraction: 1.5,
              reset_time: "2030-01-02T03:04:05Z",
            },
          ],
        },
        {
          name: "Gemini Models",
          buckets: [
            { id: "gemini-weekly", window: "weekly", remaining_fraction: 0.75 },
            {
              id: "gemini-5h",
              window: "5h",
              remaining_fraction: 0.2,
              reset_time: "1970-01-01T00:00:00Z",
            },
          ],
        },
        {
          buckets: [
            { id: "other-day", name: " Daily ", window: "24h", remaining_fraction: 0 },
            { id: "gemini-none", window: "5h" },
          ],
        },
      ],
    },
  },
};
const emailLog =
  "I0101 server_oauth.go:42] applyAuthResult: email=logged@example.invalid, authMethod=oauth\n";

/** An instance with usage access, whose `agy usage` answers as `usage` says. */
const limits = (id: string, usage: Json, change: Partial<Instance> = {}): Instance =>
  antigravity(id, {
    config: { binaryPath: "" },
    scenario: { version: "1.5.30", usage },
    token: true,
    ...change,
    entry: { usageAccess: "allowed", ...change.entry },
  });

const instances: Record<string, Instance> = {
  antigravityLimits: limits("antigravityLimits", { output: usageOutput, log: emailLog }),
  antigravityLimitsNoEmailLogged: limits("antigravityLimitsNoEmailLogged", { output: usageOutput }),
  antigravityLimitsNoToken: limits(
    "antigravityLimitsNoToken",
    { output: usageOutput },
    { token: false },
  ),
  antigravityLimitsOldCli: limits(
    "antigravityLimitsOldCli",
    { output: usageOutput },
    { scenario: { version: "1.5.10" } },
  ),
  antigravityLimitsSignedOut: limits("antigravityLimitsSignedOut", {
    stderr: "Error: Please sign in first",
    exit: 1,
  }),
  antigravityLimitsUnknownCommand: limits("antigravityLimitsUnknownCommand", {
    stderr: 'error: unexpected argument "usage" found',
    exit: 2,
  }),
  antigravityLimitsBroken: limits("antigravityLimitsBroken", { stderr: "boom", exit: 1 }),
  antigravityLimitsFailed: limits("antigravityLimitsFailed", {
    output: { ...usageOutput, status: "FAILED" },
  }),
  antigravityLimitsEmpty: limits("antigravityLimitsEmpty", {
    output: { status: "SUCCESS", command: { name: "usage", data: { groups: [] } } },
  }),
  antigravityLimitsDenied: limits(
    "antigravityLimitsDenied",
    { output: usageOutput },
    { entry: { usageAccess: "denied" } },
  ),
  antigravityLimitsKey: limits(
    "antigravityLimitsKey",
    { output: usageOutput },
    { config: { binaryPath: "", authMethod: "gemini-api-key", apiKey: "made-up" } },
  ),
  antigravityOnPath: antigravity("antigravityOnPath", {
    config: { binaryPath: "" },
    scenario: { version: "1.5.30" },
  }),
  antigravityOld: antigravity("antigravityOld", {
    config: { binaryPath: "" },
    scenario: { version: "1.4.0" },
  }),
  antigravityAbsent: antigravity("antigravityAbsent", { config: { binaryPath: "" } }),
  antigravityCustom: antigravity("antigravityCustom", { scenario: { version: "1.5.30" } }),
  antigravityCustomMissing: antigravity("antigravityCustomMissing"),
  antigravityNoKey: antigravity("antigravityNoKey", {
    config: { authMethod: "gemini-api-key" },
    scenario: { version: "1.5.30" },
  }),
  antigravityNoProject: antigravity("antigravityNoProject", {
    config: { authMethod: "oauth-business", gcpProject: "p" },
    scenario: { version: "1.5.30" },
  }),
  antigravityOff: antigravity("antigravityOff", { entry: { enabled: false } }),
  codex: {
    driver: "codex",
    scenario: { version: "codex-cli 0.159.0", replies: codexReplies() },
  },
  claudeAgent: {
    driver: "claudeAgent",
    scenario: {
      version: "2.1.301 (Claude Code)",
      control: claudeControl({
        email: "someone@example.invalid",
        subscriptionType: "Claude Max Subscription",
        tokenSource: "claude.ai",
      }),
    },
  },
  codexSubscription: {
    driver: "codex",
    entry: { displayName: "Work", accentColor: "#112233" },
    config: { homePath: NodePath.join(run, "work-home"), customModels: ["my-model"] },
    scenario: {
      version: "codex-cli 0.150.0",
      replies: codexReplies({
        initialize: {
          result: {
            userAgent: "Ocean/0.150.0 (Windows)",
            codexHome: NodePath.join(run, "no-catalog-cache"),
            platformFamily: "windows",
            platformOs: "windows",
          },
        },
        "account/read": {
          result: {
            account: { type: "chatgpt", email: "work@example.invalid", planType: "plus" },
            requiresOpenaiAuth: true,
          },
        },
        "config/read": {
          result: { config: { service_tier: "fast", daybreak: true }, origins: {} },
        },
      }),
    },
  },
  codexSignedOut: {
    driver: "codex",
    scenario: {
      version: "codex-cli 0.159.0",
      replies: codexReplies({
        "account/read": { result: { account: null, requiresOpenaiAuth: true } },
      }),
    },
  },
  codexRouted: {
    driver: "codex",
    scenario: {
      version: "codex-cli 0.140.0",
      replies: codexReplies({
        initialize: {
          result: {
            userAgent: "Ocean/0.140.0",
            codexHome: NodePath.join(run, "no-catalog-cache"),
            platformFamily: "windows",
            platformOs: "windows",
          },
        },
        "config/read": {
          result: {
            config: {
              model_provider: "proxy",
              model_providers: { proxy: { base_url: "https://user:key@proxy.invalid/v1?x=1" } },
              features: { api_key_cyber_access_programs: false },
            },
            origins: {},
          },
        },
        "configRequirements/read": { result: { requirements: null } },
      }),
    },
  },
  codexUsageRefused: {
    driver: "codex",
    scenario: {
      version: "codex-cli 0.159.0",
      replies: codexReplies({
        "account/rateLimits/read": { error: { code: -32001, message: "no usage here" } },
        "config/read": { error: { code: -32002, message: "unreadable config" } },
      }),
    },
  },
  codexRefused: {
    driver: "codex",
    scenario: {
      version: "codex-cli 0.159.0",
      replies: codexReplies({
        "account/read": { error: { code: -32000, message: "account store is broken" } },
      }),
    },
  },
  codexExits: {
    driver: "codex",
    scenario: { version: "codex-cli 0.159.0", exit: 3, stderr: "cannot start" },
  },
  codexMissing: { driver: "codex" },
  codexOff: { driver: "codex", entry: { enabled: false } },
  claudeSignedOut: {
    driver: "claudeAgent",
    scenario: {
      version: "2.1.280 (Claude Code)",
      control: claudeControl({ tokenSource: "none", apiKeySource: "none" }),
    },
  },
  claudeKey: {
    driver: "claudeAgent",
    config: { customModels: [{ slug: "my-claude", name: "Mine" }] },
    entry: {
      environment: [
        { name: "ANTHROPIC_BASE_URL", value: "https://gateway.invalid/v1", sensitive: false },
      ],
    },
    scenario: {
      version: "2.1.111 (Claude Code)",
      control: claudeControl(
        { tokenSource: "none", apiKeySource: "ANTHROPIC_API_KEY" },
        {
          initialize: {
            commands: [],
            account: { tokenSource: "none", apiKeySource: "ANTHROPIC_API_KEY" },
            models: [
              { value: "default", displayName: "Default", description: "" },
              {
                value: "vendor/big-model",
                displayName: "Big",
                description: "",
                supportsEffort: true,
                supportedEffortLevels: ["low", "high"],
              },
              {
                value: "opus",
                resolvedModel: "vendor/routed-20270101",
                displayName: "Opus",
                description: "",
              },
            ],
          },
          get_settings: {
            effective: {},
            sources: [
              { source: "userSettings", settings: { maxEffortLevel: "medium" } },
              {
                source: "projectSettings",
                settings: { modelSettings: { sonnet: { maxEffortLevel: "low" } } },
              },
            ],
          },
          get_usage: { rate_limits_available: false, rate_limits: null },
        },
      ),
    },
  },
  claudeSilentUsage: {
    driver: "claudeAgent",
    scenario: {
      version: "2.1.321 (Claude Code)",
      control: claudeControl(
        { subscriptionType: "team", apiProvider: "firstParty" },
        { get_usage: { error: "not here" } },
      ),
    },
  },
  claudeRefused: {
    driver: "claudeAgent",
    scenario: {
      version: "2.1.301 (Claude Code)",
      control: { initialize: { error: "no account" } },
    },
  },
  claudeBroken: {
    driver: "claudeAgent",
    scenario: { version: "2.1.301", versionExit: 2, versionDelayMs: 2_000, control: {} },
  },
  claudeMissing: { driver: "claudeAgent" },
  claudeLimited: {
    driver: "claudeAgent",
    config: { launchArgs: '--settings {"disableAutoMode":"disable"}' },
    entry: { enabled: false },
  },
  claudeOff: { driver: "claudeAgent", entry: { enabled: false } },
  claudeSkills: {
    driver: "claudeAgent",
    config: { homePath: NodePath.join(run, "claude-home") },
    scenario: {
      version: "2.1.301 (Claude Code)",
      control: claudeControl({ tokenSource: "claude.ai" }),
    },
  },
  claudeSkillsRefused: {
    driver: "claudeAgent",
    config: { homePath: NodePath.join(run, "claude-home") },
    scenario: {
      version: "2.1.301 (Claude Code)",
      control: { initialize: { error: "no account" } },
    },
  },
};

// Skills of a made-up person and project; neither server is shown a real folder.
for (const [folder, name, extra] of [
  ["claude-home/skills", "mine", ""],
  ["claude-home/.claude/skills", "mine-nested", ""],
  ["scan/.claude/skills", "project-one", ""],
  ["scan/.claude/skills", "asked-only", "disable-model-invocation: true\n"],
  ["scan/.claude/skills", "model-only", "user-invocable: false\n"],
  ["empty-home/.gemini/config/skills", "agy-user", ""],
  ["empty-home/extra-skills", "agy-home-config", ""],
  ["scan/.agent/skills", "agy-project", ""],
  ["scan/.agent/skills", "Beta", ""],
  ["scan/custom-skills", "agy-custom", ""],
  ["scan/custom-skills", "agy-excluded", ""],
] as const) {
  NodeFS.mkdirSync(NodePath.join(run, folder, name), { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(run, folder, name, "SKILL.md"),
    `---\nname: ${name}\ndescription: Does ${name}\n${extra}---\nBody.\n`,
  );
}

NodeFS.writeFileSync(
  NodePath.join(run, "scan", ".agent", "skills.json"),
  JSON.stringify({ inherits: [{ path: "inherited.json" }] }),
);
NodeFS.writeFileSync(
  NodePath.join(run, "empty-home", ".gemini", "config", "skills.json"),
  JSON.stringify({ entries: [{ path: "~/extra-skills" }] }),
);
NodeFS.writeFileSync(
  NodePath.join(run, "scan", "inherited.json"),
  JSON.stringify({ entries: [{ path: "custom-skills", exclude: ["agy-excluded"] }] }),
);
NodeFS.mkdirSync(NodePath.join(run, "scan", ".agents", "skills", "numeric"), { recursive: true });
NodeFS.writeFileSync(
  NodePath.join(run, "scan", ".agents", "skills", "numeric", "SKILL.md"),
  "---\nname: 2026\ndescription: Value: 1.0\n---\n",
);
NodeFS.mkdirSync(NodePath.join(run, "scan", ".agents", "skills", "multiline"), { recursive: true });
NodeFS.writeFileSync(
  NodePath.join(run, "scan", ".agents", "skills", "multiline", "SKILL.md"),
  "---\nname: multiline\ndescription: First line\n  second line\n---\n",
);

// Folders whose Claude settings do, and do not, turn auto mode off.
for (const [folder, file, text] of [
  ["limited", "settings.json", '{ "permissions": { "disableAutoMode": "disable" } }'],
  ["locally", "settings.local.json", '{ "disableAutoMode": "disable" }'],
  // Claude Code reads plain JSON only, so these two set no limit.
  ["comma", "settings.json", '{ "disableAutoMode": "disable", }'],
  ["comment", "settings.local.json", '// mine\n{ "disableAutoMode": "disable" }'],
  ["broken", "settings.json", "{ not json"],
  ["plain", "settings.json", "{}"],
] as const) {
  NodeFS.mkdirSync(NodePath.join(run, folder, ".claude"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(run, folder, ".claude", file), text);
}

const programNames = { codex: "codex.exe", claudeAgent: "claude.exe", antigravity: "agy.exe" };
const program = (id: string) => NodePath.join(fakeFolder(id), programNames[instances[id]!.driver]);
NodeFS.mkdirSync(emptyFolder, { recursive: true });

for (const [id, instance] of Object.entries(instances)) {
  NodeFS.mkdirSync(fakeFolder(id), { recursive: true });
  if (instance.scenario === undefined) continue;
  NodeFS.copyFileSync(fakeBin, program(id));
  NodeFS.writeFileSync(
    program(id).replace(/\.exe$/, ".scenario.json"),
    JSON.stringify(instance.scenario),
  );
}

const settings = {
  enableProviderUpdateChecks: false,
  providerInstances: Object.fromEntries(
    Object.entries(instances).map(([id, instance]) => [
      id,
      {
        driver: instance.driver,
        ...instance.entry,
        config: { binaryPath: program(id), ...instance.config },
      },
    ]),
  ),
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

/** Times are the run's own; the folders differ only in the state folder's name. */
function normalise(kind: Kind, value: unknown): unknown {
  const state = stateOf(kind);
  // Each server hashes its own catalog; only that it sends one is compared.
  const text = JSON.stringify(value, (key, part: unknown) =>
    (key === "checkedAt" || key === "catalogDigest") && typeof part === "string"
      ? `<${key}>`
      : part,
  );
  return JSON.parse(
    (text ?? "null")
      // Each server makes its own throwaway home for a usage read.
      .replace(/ocean-agy-usage-[A-Za-z0-9-]+/g, "ocean-agy-usage-<n>")
      .split(JSON.stringify(state).slice(1, -1))
      .join("<state>")
      .split(state.replaceAll("\\", "\\\\\\\\"))
      .join("<state>"),
  );
}

/** How a stand-in was run and what it was told, without ids or order. */
function journal(kind: Kind, id: string): string[] {
  const file = program(id).replace(/\.exe$/, ".log.jsonl");
  if (!NodeFS.existsSync(file)) return [];
  const lines = NodeFS.readFileSync(file, "utf8")
    .split("\n")
    .filter((line) => line.length > 0)
    .map((line) => {
      const entry = JSON.parse(line) as { in?: Json } & Json;
      if (entry.in) {
        const { id: _id, request_id: _request, ...rest } = entry.in;
        return JSON.stringify(normalise(kind, { in: rest }));
      }
      return JSON.stringify(normalise(kind, entry));
    });
  NodeFS.rmSync(file);
  return [...new Set(lines)].toSorted();
}

interface Seen {
  readonly providers: Record<string, unknown>;
  readonly order: string[];
  readonly journals: Record<string, string[]>;
  readonly pushed: Record<string, unknown>;
  readonly invalid: unknown;
  readonly limits: Record<string, unknown>;
  readonly folders: Record<string, unknown>;
}

async function see(kind: Kind): Promise<Seen> {
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  // Neither server may open the sign-in: the email inside it must never show.
  for (const [id, instance] of Object.entries(instances)) {
    if (instance.token !== true) continue;
    const key = NodeCrypto.createHash("sha256").update(id).digest("hex");
    const profile = NodePath.join(state, "providers", "antigravity", key, "antigravity-acp");
    NodeFS.mkdirSync(profile, { recursive: true });
    NodeFS.writeFileSync(
      NodePath.join(profile, "antigravity-oauth-token"),
      JSON.stringify({ id_token_email: "stored@example.invalid", access_token: "made-up" }),
    );
  }
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  const agyKey = NodeCrypto.createHash("sha256").update("antigravityCustom").digest("hex");
  const agyProfile = NodePath.join(state, "providers", "antigravity", agyKey);
  const plugin = NodePath.join(agyProfile, "config", "plugins", "example");
  NodeFS.mkdirSync(NodePath.join(plugin, "skills", "plugin-skill"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(plugin, "plugin.json"), "{}");
  NodeFS.writeFileSync(
    NodePath.join(plugin, "skills", "plugin-skill", "SKILL.md"),
    "---\nname: plugin-skill\ndescription: Plugin skill\n---\n",
  );
  const builtin = NodePath.join(agyProfile, "antigravity-acp", "builtin", "skills", "inactive");
  NodeFS.mkdirSync(builtin, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(builtin, "SKILL.md"), "---\nname: inactive\n---\n");
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const config = socket.send("subscribeServerConfig", {});
    const onDemand = socket.send("subscribeServerConfig", {
      workspaceSnapshotsOnDemand: true,
      providerCatalogsOnDemand: true,
      providerCatalogDigests: true,
    });
    const refresh = socket.send("server.refreshProviders", {});
    const [reply] = await socket.until(refresh, (queue) => queue.length > 0, "refresh");
    // A server that refuses the request lists nothing, which fails below.
    const listed =
      (reply as { exit?: { value?: { providers?: Json[] } } }).exit?.value?.providers ?? [];
    const mine = listed.filter((provider) => String(provider.instanceId) in instances);
    // The checks of the start and of the request have both finished by now.
    await sleep(2_000);
    const events = socket.events(config);
    const pushedList = events
      .flatMap((event) =>
        event.type === "providerStatuses"
          ? [(event.payload as { providers: Json[] }).providers]
          : [],
      )
      .at(-1);
    const limits: Record<string, unknown> = {};
    const asked: ReadonlyArray<readonly [string, string, string]> = [
      ["project settings", "claudeAgent", "limited"],
      ["local settings", "claudeAgent", "locally"],
      ["plain folder", "claudeAgent", "plain"],
      ["broken settings", "claudeAgent", "broken"],
      ["trailing comma", "claudeAgent", "comma"],
      ["comment", "claudeAgent", "comment"],
      ["launch settings", "claudeLimited", "plain"],
      ["launch over project", "claudeLimited", "limited"],
      ["codex", "codex", "limited"],
      ["unknown instance", "nobody", "limited"],
      ["blank folder", "claudeAgent", " "],
    ];
    for (const [name, instanceId, folder] of asked) {
      limits[name] = outcomeOf(
        await socket.call("server.getProviderRuntimeModeLimits", {
          instanceId,
          cwd: folder === " " ? folder : NodePath.join(run, folder),
        }),
        (value) => (folder === " " && value !== null ? "<refused>" : value),
      );
    }
    const invalid = outcomeOf(
      await socket.call("server.refreshProviders", { instanceId: 7 }),
      (value) => (value === null ? null : "<refused>"),
    );
    const rows = (value: unknown) =>
      ((value as { providers?: Json[] } | null)?.providers ?? []).filter(
        (provider) => String(provider.instanceId) in instances,
      );
    const folders: Record<string, unknown> = {};
    const scan = async (name: string, instanceId: string, folder: string, extra: Json = {}) => {
      folders[name] = outcomeOf(
        await socket.call("server.refreshProviders", {
          instanceId,
          cwd: folder,
          workspaceSnapshotsOnDemand: true,
          ...extra,
        }),
        (value) => normalise(kind, rows(value)),
      );
    };
    const scanned = NodePath.join(run, "scan");
    await scan("claude", "claudeSkills", scanned);
    await scan("claude again", "claudeSkills", scanned);
    await scan("claude machine catalog", "claudeSkills", scanned, {
      providerCatalogsOnDemand: true,
      machineCatalog: true,
    });
    await scan("claude fresh", "claudeSkills", scanned, { fresh: true });
    await scan("claude gone folder", "claudeSkills", NodePath.join(run, "gone"));
    await scan("claude refused", "claudeSkillsRefused", scanned, {
      providerCatalogsOnDemand: true,
    });
    await scan("claude off", "claudeOff", scanned, { providerCatalogsOnDemand: true });
    await scan("codex", "codex", project);
    await scan("codex that exits", "codexExits", project);
    await scan("antigravity", "antigravityCustom", scanned);
    await scan("antigravity on PATH", "antigravityOnPath", scanned);
    await scan("unknown instance", "nobody", project);
    // What another client, which holds every folder, is sent.
    folders.everything = outcomeOf(
      await socket.call("server.refreshProviders", { instanceId: "claudeSkills", cwd: scanned }),
      (value) =>
        normalise(
          kind,
          rows(value).map((provider) => [provider.instanceId, provider.workspaceSnapshots ?? []]),
        ),
    );
    folders.usageLimitsCommand = outcomeOf(
      await socket.call("server.refreshProviders", {
        instanceId: "antigravityLimits",
        usageLimitsCommand: true,
      }),
      (value) =>
        rows(value)
          .filter((provider) => String(provider.instanceId) in instances)
          .map((provider) => [
            provider.instanceId,
            ((provider.slashCommands as Json[] | undefined) ?? []).filter(
              (cmd) => cmd.name === "usage-limits",
            ),
          ]),
    );
    folders.usageLimitsCommandOnDemand = outcomeOf(
      await socket.call("server.refreshProviders", {
        instanceId: "antigravityLimits",
        workspaceSnapshotsOnDemand: true,
        usageLimitsCommand: true,
      }),
      (value) =>
        rows(value)
          .filter((provider) => String(provider.instanceId) in instances)
          .map((provider) => [
            provider.instanceId,
            ((provider.slashCommands as Json[] | undefined) ?? []).filter(
              (cmd) => cmd.name === "usage-limits",
            ),
          ]),
    );
    await sleep(1_000);
    folders.pushedOnDemand = normalise(
      kind,
      socket
        .events(onDemand)
        .filter((event) => event.type === "providerStatuses")
        .map((event) => rows(event.payload))
        .at(-1)
        ?.filter((provider) =>
          ["claudeSkills", "codex", "codexExits"].includes(String(provider.instanceId)),
        ) ?? null,
    );
    const folderJournals = Object.fromEntries(
      ["claudeSkills", "claudeSkillsRefused", "codex", "codexExits"].map((id) => [
        id,
        journal(kind, id),
      ]),
    );
    folders.runs = folderJournals;
    socket.close();
    return {
      providers: Object.fromEntries(
        mine.map((provider) => [String(provider.instanceId), normalise(kind, provider)]),
      ),
      order: mine.map((provider) => String(provider.instanceId)),
      journals: Object.fromEntries(Object.keys(instances).map((id) => [id, journal(kind, id)])),
      pushed: Object.fromEntries(
        (pushedList ?? [])
          .filter((provider) => String(provider.instanceId) in instances)
          .map((provider) => [String(provider.instanceId), normalise(kind, provider)]),
      ),
      invalid,
      limits,
      folders,
    };
  } finally {
    await server.stop();
  }
}

/** The first differences between two values, by path. */
function differences(path: string, node: unknown, rust: unknown, found: string[] = []): string[] {
  if (found.length >= 6) return found;
  const object = (value: unknown) => value !== null && typeof value === "object";
  if (object(node) && object(rust) && Array.isArray(node) === Array.isArray(rust)) {
    const keys = new Set([...Object.keys(node as Json), ...Object.keys(rust as Json)]);
    for (const key of keys) {
      differences(`${path}.${key}`, (node as Json)[key], (rust as Json)[key], found);
    }
  } else if (node !== rust) {
    found.push(`${path}: node=${JSON.stringify(node)} rust=${JSON.stringify(rust)}`);
  }
  return found;
}

let passed = 0;
let failed = 0;
function check(name: string, node: unknown, rust: unknown) {
  const found = differences(name, node, rust);
  if (found.length === 0) {
    passed++;
    console.log(`PASS ${name}`);
  } else {
    failed++;
    console.log(`FAIL ${name}\n  ${found.join("\n  ").slice(0, 1_500)}`);
  }
}

const node = await see("node");
const rust = await see("rust");
for (const id of Object.keys(instances)) {
  check(`snapshot ${id}`, node.providers[id], rust.providers[id]);
  check(`pushed ${id}`, node.pushed[id], rust.pushed[id]);
  if (instances[id]!.scenario) check(`run ${id}`, node.journals[id], rust.journals[id]);
}
for (const name of Object.keys(node.limits)) {
  check(`limits ${name}`, node.limits[name], rust.limits[name]);
}
for (const name of Object.keys(node.folders)) {
  check(`folder ${name}`, node.folders[name], rust.folders[name]);
}
check("order", node.order, rust.order);
check("refused payload", node.invalid, rust.invalid);
console.log(`\nProvider status socket comparison: ${passed} passed, ${failed} failed.`);
process.exit(failed === 0 ? 0 : 1);
