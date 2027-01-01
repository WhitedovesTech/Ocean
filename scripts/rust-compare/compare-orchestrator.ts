#!/usr/bin/env node
// Runs the same command scripts through Node's OrchestratorV2 and through the
// Rust ocean-orchestrator, then compares every table of the two databases.
//
// Usage: node scripts/rust-compare/compare-orchestrator.ts --probe <orchestrator_probe>
//        [--scenario <name>] [--keep <dir>]
//
// Both sides get the same clock and the same counter for random ids.
//
// Normalisations (everything else is compared verbatim, row by row, in order):
//   - object key order inside JSON columns is ignored
//   - the replay harness gives a thread without a worktree a temporary folder as
//     its working folder; it is renamed to the project's workspace root
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  CommandId,
  EventId,
  OrchestrationV2DomainEvent,
  ProjectId,
  ProviderDriverKind,
  ProviderInstanceId,
} from "@ocean/contracts";
import * as GitVcsDriver from "../../apps/server/src/vcs/GitVcsDriver.ts";
import * as IdAllocator from "../../packages/provider-core/src/server/IdAllocator.ts";
import { ProviderAdapterEvent } from "../../packages/provider-core/src/server/ProviderAdapter.ts";
import { turnScopedSelectionTransition } from "../../packages/provider-core/src/server/selectionTransition.ts";
import * as SecureRandom from "effect/crypto/SecureRandom";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Random from "effect/Random";
import * as Schema from "effect/Schema";
import { TestClock } from "effect/testing";

import { OpenCode2ProviderCapabilities } from "../../packages/provider-opencode/src/server/capabilities.ts";
import { ClaudeProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts";
import { CodexProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapterSupport.ts";
import { DispatchModeLimit } from "../../apps/server/src/orchestration-v2/DispatchModeLimit.ts";
import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as ProviderEventIngestor from "../../apps/server/src/orchestration-v2/ProviderEventIngestor.ts";
import * as RuntimeLayer from "../../apps/server/src/orchestration-v2/runtimeLayer.ts";
import * as ThreadCommandExecutor from "../../apps/server/src/orchestration-v2/ThreadCommandExecutor.ts";
import * as ServerConfig from "../../apps/server/src/config.ts";
import * as ProviderInstanceRegistry from "../../apps/server/src/provider/ProviderInstanceRegistry.ts";
import { OrchestratorV2 } from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProjectStore from "../../apps/server/src/orchestration-v2/ProjectStore.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import * as OrchestrationEventStore from "../../apps/server/src/persistence/OrchestrationEventStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import * as ProviderReplayHarness from "../../apps/server/testkit/ProviderReplayHarness.ts";
import { compareDatabases } from "./db-compare.ts";
import {
  OTHER_PROJECT_ID,
  OTHER_PROJECT_ROOT,
  scripts,
  type Script,
  type Step,
} from "./orchestrator-scripts.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const probe = getFlag("--probe");
const only = getFlag("--scenario");
const keep = getFlag("--keep");
if (probe === undefined || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}

export const BASE_TIME_MS = Date.parse("2026-06-01T12:00:00.000Z");
const PROJECT_ID = ProjectId.make("project:ocmp");
const PROJECT_ROOT = "/tmp/ocmp-repo";

const HARNESS_CWD = /[^"]*ocean-orchestrator-v2-rust-orchestrator-compare-[A-Za-z0-9_-]+/g;

const PROVIDERS = {
  codex: { driver: "codex", capabilities: CodexProviderCapabilities },
  claudeAgent: { driver: "claudeAgent", capabilities: ClaudeProviderCapabilities },
  opencode: { driver: "opencode", capabilities: OpenCode2ProviderCapabilities },
} as const;

const adapters = Object.entries(PROVIDERS).map(([instanceId, provider]) => ({
  instanceId: ProviderInstanceId.make(instanceId),
  driver: ProviderDriverKind.make(provider.driver),
  getCapabilities: () => Effect.succeed(provider.capabilities),
  // What both of these providers' drivers answer.
  planSelectionTransition: () => Effect.succeed(turnScopedSelectionTransition()),
}));

/** The counter Rust's `CountingIds` also runs. */
function makeIds() {
  let counter = 0;
  const uuid = (version: "4" | "7") => {
    counter += 1;
    return `00000000-0000-${version}000-8000-${counter.toString(16).padStart(12, "0")}`;
  };
  // `randomUuidV4` draws sixteen bytes from Effect's Random, one at a time.
  let pending: number[] = [];
  const nextByte = () => {
    if (pending.length === 0) {
      const hex = uuid("4").replaceAll("-", "");
      pending = Array.from({ length: 16 }, (_, i) =>
        Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16),
      );
    }
    return pending.shift()!;
  };
  return {
    uuidV7: () => uuid("7"),
    random: {
      nextDoubleUnsafe: () => (nextByte() + 0.5) / 256,
      nextIntUnsafe: () => nextByte(),
    },
  };
}

/** The settings both sides read. */
function settingsOf(script?: Script) {
  return {
    providerInstances: {
      [ProviderInstanceId.make("codex")]: {
        driver: ProviderDriverKind.make("codex"),
        enabled: true,
      },
      [ProviderInstanceId.make("claudeAgent")]: {
        driver: ProviderDriverKind.make("claudeAgent"),
        enabled: true,
      },
      [ProviderInstanceId.make("opencode")]: {
        driver: ProviderDriverKind.make("opencode"),
        enabled: true,
      },
    },
    projectSettingsOverrides:
      script?.disabledForProject === undefined
        ? {}
        : {
            [PROJECT_ID]: {
              providerInstances: Object.fromEntries(
                script.disabledForProject.map((instance) => [instance, { enabled: false }]),
              ),
            },
          },
    ...(script?.threadGroups === true ? { threadGroupsEnabled: true } : {}),
  };
}

const ceilingOf = (script?: Script) =>
  script?.maxRuntimeMode === undefined
    ? undefined
    : { organization: "Example Corp", maxRuntimeMode: script.maxRuntimeMode };

function makeLayer(dbPath: string, ids: ReturnType<typeof makeIds>, script?: Script) {
  const ceiling = ceilingOf(script);
  const secureRandom = Layer.succeed(SecureRandom.SecureRandom, {
    ...SecureRandom.make((size) => new Uint8Array(size)),
    uuidV7: (() => Effect.sync(ids.uuidV7)) as never,
  });
  const databaseLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)),
  );
  const runtime = ProviderReplayHarness.layerWithRegistry(
    { name: "rust-orchestrator-compare" },
    ProviderAdapterRegistry.layerFromAdapters(adapters as never),
    {
      databaseLayer: Layer.merge(databaseLayer, secureRandom),
      runEffectWorker: false,
      settings: settingsOf(script),
      ...(ceiling === undefined
        ? {}
        : {
            managedPolicy: {
              schemaVersion: 1 as const,
              organization: ceiling.organization,
              limits: { maxRuntimeMode: ceiling.maxRuntimeMode },
            },
          }),
    },
  );
  // The same ingestor the runtime runs, reachable so a script can feed it.
  const ingestor = ProviderEventIngestor.layer.pipe(
    Layer.provide(
      Layer.mergeAll(
        RuntimeLayer.layerEventSink,
        IdAllocator.layer,
        ThreadCommandExecutor.layer,
        GitVcsDriver.layer,
        ProjectionStore.layer,
        ProviderInstanceRegistry.layerEmpty,
      ),
    ),
    Layer.provide(
      Layer.effect(
        ServerConfig.ServerConfig,
        ProviderReplayHarness.makeReplayServerConfig("rust-orchestrator-compare").pipe(
          Effect.orDie,
        ),
      ),
    ),
    Layer.provide(Layer.merge(databaseLayer, secureRandom)),
    Layer.provide(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)),
  );
  return Layer.mergeAll(
    ingestor,
    runtime,
    ProjectStore.layer.pipe(Layer.provide(databaseLayer)),
    OrchestrationEventStore.layer.pipe(Layer.provide(databaseLayer)),
    databaseLayer,
  );
}

async function seedBaseDb(dbPath: string): Promise<void> {
  const at = DateTime.formatIso(DateTime.makeUnsafe(BASE_TIME_MS));
  const program = Effect.gen(function* () {
    yield* TestClock.setTime(BASE_TIME_MS);
    const eventStore = yield* OrchestrationEventStore.OrchestrationEventStore;
    const projects = yield* ProjectStore.ProjectStoreV2;
    const created = yield* eventStore.appendProjectEvent({
      eventId: EventId.make("ev:ocmp:project"),
      type: "project.created",
      aggregateKind: "project",
      aggregateId: PROJECT_ID,
      occurredAt: at as never,
      commandId: CommandId.make("cmd:ocmp:project"),
      causationEventId: null,
      correlationId: null,
      payload: {
        projectId: PROJECT_ID,
        title: "Orchestrator Compare",
        workspaceRoot: PROJECT_ROOT,
        defaultModelSelection: null,
        defaultThreadEnvMode: "local",
        scripts: [],
        createdAt: at,
        updatedAt: at,
      },
      metadata: {},
    });
    yield* projects.apply(created);
    const other = yield* eventStore.appendProjectEvent({
      eventId: EventId.make("ev:ocmp:other-project"),
      type: "project.created",
      aggregateKind: "project",
      aggregateId: ProjectId.make(OTHER_PROJECT_ID),
      occurredAt: at as never,
      commandId: CommandId.make("cmd:ocmp:other-project"),
      causationEventId: null,
      correlationId: null,
      payload: {
        projectId: ProjectId.make(OTHER_PROJECT_ID),
        title: "Another Project",
        workspaceRoot: OTHER_PROJECT_ROOT,
        defaultModelSelection: null,
        defaultThreadEnvMode: "local",
        scripts: [],
        createdAt: at,
        updatedAt: at,
      },
      metadata: {},
    });
    yield* projects.apply(other);
  });
  await Effect.runPromise(
    program.pipe(
      Effect.provide(Layer.merge(makeLayer(dbPath, makeIds()), TestClock.layer())),
      Effect.scoped,
    ),
  );
}

/** The one internal command that carries times, which Node takes decoded. */
function decoded(command: unknown) {
  const { subagent } = command as {
    readonly subagent?: { stoppedAt: string; outcome: { completedAt: string } };
  };
  if (subagent === undefined) return command;
  const { stoppedAt, outcome } = subagent;
  return {
    ...(command as object),
    subagent: {
      ...subagent,
      stoppedAt: DateTime.makeUnsafe(stoppedAt),
      outcome: { ...outcome, completedAt: DateTime.makeUnsafe(outcome.completedAt) },
    },
  };
}

const eventCodec = Schema.toCodecJson(OrchestrationV2DomainEvent);
const decodeEvent = Schema.decodeUnknownEffect(eventCodec);
const encodeEvent = Schema.encodeEffect(eventCodec);

const adapterEventCodec = Schema.toCodecJson(ProviderAdapterEvent);
const decodeAdapterEvent = Schema.decodeUnknownEffect(adapterEventCodec);
const encodeAdapterEvent = Schema.encodeEffect(adapterEventCodec);

interface RecordedStep {
  readonly now: number;
  readonly limit?: unknown;
  readonly command?: unknown;
  readonly ingest?: unknown;
  readonly write?: { readonly events: unknown[]; readonly effects: unknown[] };
}

/** Rows of one query on the database as it is now, for scripts that build on it. */
function makeReader(dbPath: string) {
  return (sql: string, ...params: Array<string | number>) => {
    const database = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
    try {
      return database.prepare(sql).all(...params) as Array<Record<string, unknown>>;
    } finally {
      database.close();
    }
  };
}

async function runNode(script: Script, dbPath: string) {
  const ids = makeIds();
  const read = makeReader(dbPath);
  const recorded: RecordedStep[] = [];
  const results: Array<{ ok: boolean; error?: string }> = [];
  const program = Effect.gen(function* () {
    const orchestrator = yield* OrchestratorV2;
    const sink = yield* EventSink.EventSinkV2;
    const events = yield* ProviderEventIngestor.ProviderEventIngestorV2;
    let now = BASE_TIME_MS;
    for (const [index, step] of script.steps.entries()) {
      now += "advanceMs" in step && step.advanceMs !== undefined ? step.advanceMs : 1000;
      yield* TestClock.setTime(now);
      if ("command" in step) {
        const command =
          typeof step.command === "function"
            ? step.command({
                read,
                now: DateTime.formatIso(DateTime.makeUnsafe(now)),
                index,
              })
            : step.command;
        recorded.push({ now, command, limit: step.limit });
        const exit = yield* orchestrator
          .dispatch(decoded(command) as never)
          .pipe(Effect.provideService(DispatchModeLimit, step.limit), Effect.exit);
        results.push(
          Exit.isSuccess(exit) ? { ok: true } : { ok: false, error: String(exit.cause) },
        );
      } else if ("ingest" in step) {
        const input = step.ingest({
          read,
          now: DateTime.formatIso(DateTime.makeUnsafe(now)),
          index,
        });
        const event = yield* decodeAdapterEvent(input["event"]);
        recorded.push({ now, ingest: { ...input, event: yield* encodeAdapterEvent(event) } });
        const exit = yield* events.ingestNormalized({ ...input, event } as never).pipe(Effect.exit);
        if (step.settle === true) yield* TestClock.withLive(Effect.sleep("300 millis"));
        results.push(
          Exit.isSuccess(exit) ? { ok: true } : { ok: false, error: String(exit.cause) },
        );
      } else {
        const write = step.write({
          read,
          now: DateTime.formatIso(DateTime.makeUnsafe(now)),
          index,
        });
        const events = write.events ?? [];
        const effects = write.effects ?? [];
        const decoded = yield* Effect.forEach(events, (event) => decodeEvent(event));
        // Rust gets what Node would store: the schema fills in missing fields.
        const encoded = yield* Effect.forEach(decoded, (event) => encodeEvent(event));
        recorded.push({ now, write: { events: encoded, effects } });
        yield* sink.writeWithEffects({ events: decoded, effects: effects as never });
        results.push({ ok: true });
      }
    }
  });
  await Effect.runPromise(
    program.pipe(
      Effect.provideService(Random.Random, ids.random),
      Effect.provide(Layer.merge(makeLayer(dbPath, ids, script), TestClock.layer())),
      Effect.scoped,
    ),
  );
  return { recorded, results };
}

function runRust(script: Script, recorded: RecordedStep[], dbPath: string, scriptPath: string) {
  NodeFS.writeFileSync(
    scriptPath,
    JSON.stringify({
      providers: PROVIDERS,
      threadGroupsEnabled: false,
      ceiling: ceilingOf(script),
      ...settingsOf(script),
      steps: recorded,
    }),
  );
  const output = NodeChildProcess.execFileSync(probe!, [dbPath, scriptPath], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  return JSON.parse(output) as Array<{ ok?: boolean; error?: string }>;
}

async function main(): Promise<void> {
  const root = keep ?? NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocmp-"));
  NodeFS.mkdirSync(root, { recursive: true });
  const base = NodePath.join(root, "base.sqlite");
  NodeFS.rmSync(base, { force: true });
  await seedBaseDb(base);
  // Fold the write-ahead log into the file so a copy is complete.
  const checkpoint = new NodeSqlite.DatabaseSync(base);
  checkpoint.exec("PRAGMA wal_checkpoint(TRUNCATE)");
  checkpoint.close();

  const selected = scripts.filter((script) => only === undefined || script.name === only);
  let failures = 0;
  let steps = 0;
  let rows = 0;
  for (const script of selected) {
    const nodeDb = NodePath.join(root, `${script.name}-node.sqlite`);
    const rustDb = NodePath.join(root, `${script.name}-rust.sqlite`);
    for (const file of [nodeDb, rustDb]) {
      for (const suffix of ["", "-wal", "-shm"]) NodeFS.rmSync(`${file}${suffix}`, { force: true });
      NodeFS.copyFileSync(base, file);
    }
    const node = await runNode(script, nodeDb);
    const rust = runRust(script, node.recorded, rustDb, NodePath.join(root, `${script.name}.json`));
    const problems: string[] = [];
    for (const [index, result] of node.results.entries()) {
      const other = rust[index];
      const rustOk = other?.ok === true;
      if (result.ok !== rustOk) {
        problems.push(
          `step ${index}: node ${result.ok ? "accepted" : `refused: ${result.error?.slice(0, 600)}`}; rust ${rustOk ? "accepted" : `refused: ${other?.error}`}`,
        );
      }
    }
    // Node delivers a parked steer in the background on the wall clock, so only
    // its receipt's time differs; the order of the commits is still compared.
    for (const file of [nodeDb, rustDb]) {
      const database = new NodeSqlite.DatabaseSync(file);
      database.exec(
        `UPDATE orchestration_command_receipts SET accepted_at = 'wall-clock'
         WHERE command_id LIKE 'command:deferred-steer:%'`,
      );
      database.close();
    }
    const compared = compareDatabases(nodeDb, rustDb, {
      rename: (text) => text.replace(HARNESS_CWD, PROJECT_ROOT),
    });
    problems.push(...compared.problems);
    rows += compared.rows;
    steps += script.steps.length;
    const events = compared.events;
    console.log(
      `${problems.length === 0 ? "exact " : "DIFFER"} ${script.name}: ${script.steps.length} steps, ${events} events, ${node.results.filter((r) => !r.ok).length} refused`,
    );
    for (const problem of problems) console.log(`    ${problem}`);
    if (problems.length > 0) failures += 1;
  }
  console.log(
    `\n${selected.length - failures}/${selected.length} scripts exact, ${steps} steps, ${rows} rows compared`,
  );
  if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
  if (failures > 0) process.exitCode = 1;
}

export type { Step };

await main();
