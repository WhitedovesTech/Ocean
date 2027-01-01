// Node's real Codex and Claude adapters, pointed at the fake provider program
// (rust/ocean-providers/src/bin/fake_provider.rs) instead of a real one. The
// fake records how it was started and every line, which is what the Rust live
// adapters have to reproduce. Used by exact-parity.ts --fake.
// The gate bridge polls the fake's log from outside Effect's clock, which the
// replay scenarios hold still.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-timers-in-effect -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  ClaudeSettings,
  CodexSettings,
  type ProviderReplayTranscript,
} from "../../packages/contracts/src/index.ts";
import type { ProviderReplayGate } from "../../packages/provider-testing/src/replayGate.ts";
import * as McpProviderSessions from "../../packages/provider-core/src/server/McpProviderSessions.ts";
import * as IdAllocator from "../../packages/provider-core/src/server/IdAllocator.ts";
import * as ProviderEventLoggers from "../../packages/provider-core/src/server/ProviderEventLoggers.ts";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";
import * as TestClock from "effect/testing/TestClock";

import * as ClaudeAdapter from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts";
import * as CodexAdapter from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts";
import type * as ProviderAdapter from "../../packages/provider-core/src/server/ProviderAdapter.ts";
import * as CodexAdapterSupport from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapterSupport.ts";
import * as ClaudeAdapterSupport from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import * as ServerConfig from "../../apps/server/src/config.ts";
import * as ServerSettings from "../../apps/server/src/serverSettings.ts";
import * as PortScanner from "../../apps/server/src/preview/PortScanner.ts";
import * as AgentScope from "../../apps/server/src/process/agentScope.ts";
import * as ProviderInstallationGate from "../../apps/server/src/provider/ProviderInstallationGate.ts";
import { makeReplayServerConfig } from "../../apps/server/testkit/ProviderReplayHarness.ts";
import serverPackage from "../../apps/server/package.json" with { type: "json" };

export interface LiveContext {
  /** The fake provider executable. */
  readonly fake: string;
  /** A folder for this scenario's recording, log and state. */
  readonly dir: string;
  /** Receives what Rust needs to start the same way. */
  readonly record: (setup: Record<string, unknown>) => void;
  /** The scenario's gate, which holds some recorded frames until a step. */
  readonly gate?: ProviderReplayGate | undefined;
  /** A held frame was let go; Rust lets its own go at the same point. */
  readonly released: (label: string) => void;
  /** Give every thread an Ocean MCP session with two servers of the user's. */
  readonly mcp?: boolean | undefined;
  /** The recording pauses, so the harness's test clock has to move for timers to fire. */
  readonly ticking?: boolean | undefined;
  /** A restarted server: the program reads on from where it was. */
  readonly resumed?: boolean | undefined;
}

interface Variable {
  readonly name: string;
  readonly value: string;
  readonly sensitive: boolean;
}

/**
 * Claude Code has no user id on Windows, so neither server can follow a running
 * command's output there, and this recording's own check of that cannot pass in
 * Node either. The two servers are still compared.
 */
export const cannotStream = (driver: string, scenario: string) =>
  process.getuid === undefined &&
  driver === "claudeAgent" &&
  scenario === "command_output_streaming";

export function transcriptToNdjson(transcript: ProviderReplayTranscript): string {
  const { entries, ...header } = transcript;
  return [{ type: "transcript_start", ...header }, ...entries]
    .map((line) => JSON.stringify(line))
    .join("\n");
}

const variable = (name: string, value: string): Variable => ({ name, value, sensitive: false });

function prepare(context: LiveContext, transcript: ProviderReplayTranscript): Array<Variable> {
  NodeFS.mkdirSync(context.dir, { recursive: true });
  const script = NodePath.join(context.dir, "script.ndjson");
  const log = NodePath.join(context.dir, "node.log.ndjson");
  const state = NodePath.join(context.dir, "node.state");
  NodeFS.writeFileSync(script, transcriptToNdjson(transcript));
  if (context.resumed !== true) {
    NodeFS.rmSync(log, { force: true });
    NodeFS.rmSync(state, { force: true });
  }
  for (const file of NodeFS.readdirSync(context.dir)) {
    if (file.includes(".release.")) NodeFS.rmSync(NodePath.join(context.dir, file));
  }
  return [
    variable("OCEAN_FAKE_SCRIPT", script),
    variable("OCEAN_FAKE_LOG", log),
    variable("OCEAN_FAKE_STATE", state),
  ];
}

const DEFAULT_CODEX_SETTINGS = Schema.decodeSync(CodexSettings)({});
const DEFAULT_CLAUDE_SETTINGS = Schema.decodeSync(ClaudeSettings)({});

/** An Ocean MCP session as the server would mint it, with made-up addresses. */
const MCP_SESSION = {
  endpoint: "http://127.0.0.1:9/mcp",
  authorizationHeader: "Bearer made-up-token",
  browserToolsAvailable: true,
  capabilities: ["preview", "device"],
  tools: {
    servers: [
      {
        name: "local",
        transport: {
          type: "stdio",
          command: "made-up-server",
          args: ["--serve"],
          env: [{ name: "LOCAL_KEY", value: "made-up-key" }],
        },
      },
      {
        name: "remote",
        transport: {
          type: "http",
          url: "http://127.0.0.1:9/remote",
          headers: [{ name: "X-Key", value: "made-up-header" }],
        },
      },
    ],
    disabledSkills: [],
    fingerprint: "made-up",
  },
};

/** Gives the adapter a session for every thread; the orchestrator keeps its own view. */
const layerMcpSession = Layer.effect(
  McpProviderSessions.McpProviderSessions,
  Effect.map(McpProviderSessions.McpProviderSessions, (sessions) => ({
    ...sessions,
    read: (threadId: string) =>
      Effect.succeed({
        ...MCP_SESSION,
        capabilities: new Set(MCP_SESSION.capabilities),
        environmentId: "environment:live" as never,
        threadId,
        providerSessionId: "mcp-session:live",
        providerInstanceId: "live" as never,
      } as never),
  })),
);

/** Moves the test clock at the pace of the real one, as Node's own flush timers need. */
const layerTicking = Layer.effectDiscard(
  Effect.forkScoped(
    Effect.gen(function* () {
      let last = performance.now();
      while (true) {
        yield* Effect.promise(
          // The test clock is what stands still, so the wait has to be a real one.
          // oxlint-disable-next-line effecttsgo/global-timers
          () => new Promise<void>((resolve) => setTimeout(resolve, 5)),
        );
        const now = performance.now();
        yield* TestClock.adjust(Math.round(now - last));
        last = now;
      }
    }),
  ),
);

const releaseFile = (state: string, label: string) =>
  `${state}.release.${label.replace(/[^a-zA-Z0-9]/g, "_")}`;

/** The recorded labels the scenario holds back. Asking releases nothing. */
export async function gatedLabels(
  transcript: ProviderReplayTranscript,
  gate: ProviderReplayGate | undefined,
): Promise<Array<string>> {
  if (gate === undefined) return [];
  const labels = new Set(
    transcript.entries.flatMap((entry) =>
      entry.type === "emit_inbound" && entry.label !== undefined ? [entry.label] : [],
    ),
  );
  const gated: Array<string> = [];
  for (const label of labels) {
    // An unknown label resolves at once with false; a gated one is still waiting.
    const unknown = await Promise.race([
      gate.waitForReached(label).then((known) => !known),
      new Promise<boolean>((resolve) => setImmediate(() => resolve(false))),
    ]);
    if (!unknown) gated.push(label);
  }
  return gated;
}

/** Lets a frame the fake holds go when the scenario releases it. */
function bridgeGate(context: LiveContext, labels: ReadonlyArray<string>) {
  const gate = context.gate;
  const log = NodePath.join(context.dir, "node.log.ndjson");
  const state = NodePath.join(context.dir, "node.state");
  const waiting = new Set<string>();
  return Effect.acquireRelease(
    Effect.sync(() =>
      setInterval(() => {
        if (gate === undefined || !NodeFS.existsSync(log)) return;
        const text = NodeFS.readFileSync(log, "utf8");
        for (const label of labels) {
          if (waiting.has(label) || !text.includes(JSON.stringify({ gate: label }))) continue;
          waiting.add(label);
          void gate.beforeEmit(label).then(() => {
            context.released(label);
            NodeFS.writeFileSync(releaseFile(state, label), "");
          });
        }
      }, 20),
    ),
    (timer) => Effect.sync(() => clearInterval(timer)),
  );
}

/** The layer for one scenario, once its gated frames are known. */
const gatedLayer = Effect.fn("LiveParity.gatedLayer")(function* <A>(
  transcript: ProviderReplayTranscript,
  context: LiveContext,
  build: (environment: Array<Variable>) => A,
) {
  const labels = yield* Effect.promise(() => gatedLabels(transcript, context.gate));
  const environment = prepare(context, transcript);
  if (labels.length > 0) {
    environment.push(variable("OCEAN_FAKE_GATED", labels.join("|")));
    yield* bridgeGate(context, labels);
  }
  return build(environment);
});

const layerBase = Layer.mergeAll(NodeServices.layer, NodeCrypto.layer);

const layerServerConfig = (
  scenario: string,
  context: LiveContext,
  setup: object,
  files?: Record<string, string>,
) =>
  Layer.effect(
    ServerConfig.ServerConfig,
    makeReplayServerConfig(scenario).pipe(
      // A made-up case brings its attachment files, kept where both sides can read them.
      Effect.map((config) => {
        if (files === undefined) return config;
        const attachmentsDir = NodePath.join(context.dir, "attachments");
        NodeFS.mkdirSync(attachmentsDir, { recursive: true });
        for (const [name, contents] of Object.entries(files)) {
          NodeFS.writeFileSync(NodePath.join(attachmentsDir, name), contents, "latin1");
        }
        return { ...config, attachmentsDir };
      }),
      Effect.tap((config) =>
        Effect.sync(() =>
          context.record({
            ...setup,
            ...(context.mcp ? { mcpSession: MCP_SESSION } : {}),
            attachmentsDir: config.attachmentsDir,
            hostEnvironment: process.env,
            serverCwd: process.cwd(),
            version: serverPackage.version,
          }),
        ),
      ),
      Effect.orDie,
    ),
  ).pipe(Layer.provide(layerBase));

// A made-up case can turn prompt suggestions on for the server.
const suggests = (transcript: ProviderReplayTranscript) =>
  (transcript.metadata as { promptSuggestions?: boolean } | undefined)?.promptSuggestions === true;

/** The host says at open whether to ask for suggestions. */
function withSuggestions<Adapter extends ProviderAdapter.ProviderAdapter["Service"]>(
  transcript: ProviderReplayTranscript,
  adapter: Adapter,
) {
  return suggests(transcript)
    ? {
        ...adapter,
        openSession: (input: Parameters<Adapter["openSession"]>[0]) =>
          adapter.openSession({ ...input, promptSuggestions: Effect.succeed(true) }),
      }
    : adapter;
}

const layerShared = Layer.mergeAll(
  ServerSettings.layerTest().pipe(Layer.orDie),
  IdAllocator.layer,
  PortScanner.layerTest,
  ProviderInstallationGate.layer,
  Layer.succeed(
    ProviderEventLoggers.ProviderEventLoggers,
    ProviderEventLoggers.NoOpProviderEventLoggers,
  ),
);

function codexLayer(
  transcript: ProviderReplayTranscript,
  context: LiveContext,
  environment: Array<Variable>,
) {
  const config = {
    ...DEFAULT_CODEX_SETTINGS,
    binaryPath: context.fake,
  };
  return ProviderAdapterRegistry.layerFromAdaptersEffect(
    CodexAdapter.createCodexAdapter({
      instanceId: CodexAdapterSupport.CODEX_DEFAULT_INSTANCE_ID,
      displayName: undefined,
      environment,
      enabled: true,
      config,
    }).pipe(Effect.map((adapter) => [withSuggestions(transcript, adapter)])),
  ).pipe(
    Layer.provide(
      Layer.mergeAll(
        CodexAdapterSupport.layerAppServerClientFactory,
        layerServerConfig(
          transcript.scenario,
          context,
          {
            instanceEnvironment: environment,
            binaryPath: context.fake,
            ...(suggests(transcript) ? { promptSuggestions: true } : {}),
          },
          (transcript.metadata as { attachmentFiles?: Record<string, string> } | undefined)
            ?.attachmentFiles,
        ),
      ).pipe(
        Layer.provideMerge(layerShared),
        Layer.provideMerge(AgentScope.layer),
        Layer.provideMerge(layerBase),
      ),
    ),
  );
}

/** A Claude home holding the skills a made-up case names. */
function writeSkills(transcript: ProviderReplayTranscript, dir: string): string | null {
  const skills = (transcript.metadata as { claudeSkills?: Record<string, string> } | undefined)
    ?.claudeSkills;
  if (skills === undefined) return null;
  const configDir = NodePath.join(dir, "claude-home");
  for (const [name, frontmatter] of Object.entries(skills)) {
    const folder = NodePath.join(configDir, "skills", name);
    NodeFS.mkdirSync(folder, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(folder, "SKILL.md"), `---\n${frontmatter}\n---\n`);
  }
  return configDir;
}

/** A Claude home holding a saved conversation for each session the replay resumes. */
function writeResumedSessions(transcript: ProviderReplayTranscript, dir: string): string | null {
  const resumed = new Set<string>();
  for (const entry of transcript.entries) {
    if (entry.type !== "expect_outbound") continue;
    const frame = entry.frame as { type?: unknown; options?: { resume?: unknown } };
    if (frame.type === "query.open" && typeof frame.options?.resume === "string") {
      resumed.add(frame.options.resume);
    }
  }
  if (resumed.size === 0) return null;
  const configDir = NodePath.join(dir, "claude-home");
  const projectDir = NodePath.join(configDir, "projects", "replay-project");
  NodeFS.mkdirSync(projectDir, { recursive: true });
  for (const sessionId of resumed) {
    NodeFS.writeFileSync(
      NodePath.join(projectDir, `${sessionId}.jsonl`),
      `{"type":"user","message":{"role":"user","content":"replay"},"sessionId":"${sessionId}"}\n`,
    );
  }
  return configDir;
}

function claudeLayer(
  transcript: ProviderReplayTranscript,
  context: LiveContext,
  environment: Array<Variable>,
) {
  // The replay also writes task output files, which the CLI only has on Unix.
  environment.push(variable("CLAUDE_CODE_TMPDIR", NodePath.join(context.dir, "claude-tmp")));
  const configDir =
    writeSkills(transcript, context.dir) ?? writeResumedSessions(transcript, context.dir);
  if (configDir !== null) environment.push(variable("CLAUDE_CONFIG_DIR", configDir));
  // A made-up case can bring launch arguments and the files they name.
  const made = transcript.metadata as
    | { launchArgs?: string; scenarioFiles?: Record<string, string> }
    | undefined;
  const folder = context.dir.replaceAll("\\", "/");
  for (const [name, contents] of Object.entries(made?.scenarioFiles ?? {})) {
    NodeFS.writeFileSync(NodePath.join(context.dir, name), contents);
  }
  const launchArgs = made?.launchArgs?.replaceAll("{dir}", folder);
  const config = {
    ...DEFAULT_CLAUDE_SETTINGS,
    binaryPath: context.fake,
    ...(launchArgs === undefined ? {} : { launchArgs }),
  };
  return ProviderAdapterRegistry.layerFromAdaptersEffect(
    ClaudeAdapter.createClaudeAdapter(
      {
        instanceId: ClaudeAdapterSupport.CLAUDE_DEFAULT_INSTANCE_ID,
        displayName: undefined,
        environment,
        enabled: true,
        config,
      },
      {},
    ).pipe(Effect.map((adapter) => [withSuggestions(transcript, adapter)])),
  ).pipe(
    Layer.provide(
      Layer.mergeAll(
        ClaudeAdapter.makeLayerQueryRunner(),
        layerServerConfig(
          transcript.scenario,
          context,
          {
            instanceEnvironment: environment,
            binaryPath: context.fake,
            ...(launchArgs === undefined ? {} : { launchArgs }),
            ...(suggests(transcript) ? { promptSuggestions: true } : {}),
          },
          (transcript.metadata as { attachmentFiles?: Record<string, string> } | undefined)
            ?.attachmentFiles,
        ),
      ).pipe(
        Layer.provideMerge(layerShared),
        Layer.provideMerge(AgentScope.layer),
        Layer.provideMerge(layerBase),
      ),
    ),
  );
}

function paced<A, E, R>(context: LiveContext, layer: Layer.Layer<A, E, R>): Layer.Layer<A, E, R> {
  return context.ticking ? Layer.merge(layer, layerTicking) : layer;
}

type Driver = "codex" | "claudeAgent";

/** Both adapters in one registry, for a thread that changes provider. */
export function pairedRegistryLayer(
  first: { readonly driver: Driver; readonly transcript: ProviderReplayTranscript },
  second: { readonly driver: Driver; readonly transcript: ProviderReplayTranscript },
  context: LiveContext,
) {
  // The second program keeps its own recording, log and state.
  const secondContext = { ...context, dir: NodePath.join(context.dir, "second") };
  const environment = prepare(context, first.transcript);
  const other = prepare(secondContext, second.transcript);
  if (second.driver === "claudeAgent" || first.driver === "claudeAgent") {
    const claude = second.driver === "claudeAgent" ? other : environment;
    claude.push(variable("CLAUDE_CODE_TMPDIR", NodePath.join(context.dir, "claude-tmp")));
  }
  const environments = {
    [first.driver]: environment,
    [second.driver]: other,
  } as Record<Driver, Array<Variable>>;
  const codex = CodexAdapter.createCodexAdapter({
    instanceId: CodexAdapterSupport.CODEX_DEFAULT_INSTANCE_ID,
    displayName: undefined,
    environment: environments.codex,
    enabled: true,
    config: { ...DEFAULT_CODEX_SETTINGS, binaryPath: context.fake },
  });
  const claude = ClaudeAdapter.createClaudeAdapter(
    {
      instanceId: ClaudeAdapterSupport.CLAUDE_DEFAULT_INSTANCE_ID,
      displayName: undefined,
      environment: environments.claudeAgent,
      enabled: true,
      config: { ...DEFAULT_CLAUDE_SETTINGS, binaryPath: context.fake },
    },
    {},
  );
  return ProviderAdapterRegistry.layerFromAdaptersEffect(Effect.all([codex, claude])).pipe(
    Layer.provide(
      Layer.mergeAll(
        CodexAdapterSupport.layerAppServerClientFactory,
        ClaudeAdapter.makeLayerQueryRunner(),
        layerServerConfig(first.transcript.scenario, context, {
          instanceEnvironment: environment,
          binaryPath: context.fake,
          also: { driver: second.driver, instanceEnvironment: other },
        }),
      ).pipe(
        Layer.provideMerge(layerShared),
        Layer.provideMerge(AgentScope.layer),
        Layer.provideMerge(layerBase),
      ),
    ),
  );
}

export function codexRegistryLayer(transcript: ProviderReplayTranscript, context: LiveContext) {
  const layer = Layer.unwrap(
    gatedLayer(transcript, context, (environment) => codexLayer(transcript, context, environment)),
  );
  return paced(context, context.mcp ? layer.pipe(Layer.provide(layerMcpSession)) : layer);
}

export function claudeRegistryLayer(transcript: ProviderReplayTranscript, context: LiveContext) {
  const layer = Layer.unwrap(
    gatedLayer(transcript, context, (environment) => claudeLayer(transcript, context, environment)),
  );
  return paced(context, context.mcp ? layer.pipe(Layer.provide(layerMcpSession)) : layer);
}
