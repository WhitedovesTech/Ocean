#!/usr/bin/env node
// Deterministic Package 06 write-core comparison harness: Node OrchestratorV2 vs Rust write_probe.
// Usage: node scripts/rust-compare/compare-writes.ts [--family organization|lifecycle|create_and_modes|all] --rust-probe <exe> [--out-dir <dir>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-timers, effecttsgo/effect-fn-opportunity -- Standalone CLI comparison harness driving a spawned Rust binary and Node OrchestratorV2.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  CommandId,
  EventId,
  ProjectId,
  ProviderDriverKind,
  ProviderInstanceId,
  ThreadId,
} from "@ocean/contracts";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as PubSub from "effect/PubSub";
import { TestClock } from "effect/testing";

import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import { OrchestratorV2 } from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProjectStore from "../../apps/server/src/orchestration-v2/ProjectStore.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import * as ThreadManagementService from "../../apps/server/src/orchestration-v2/ThreadManagementService.ts";
import * as OrchestrationEventStore from "../../apps/server/src/persistence/OrchestrationEventStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import * as ProjectEnrichmentService from "../../apps/server/src/project/ProjectEnrichmentService.ts";
import * as ProjectService from "../../apps/server/src/project/ProjectService.ts";
import { provideDeterministicTestRuntime } from "../../apps/server/testkit/DeterministicRuntime.ts";
import * as ProviderReplayHarness from "../../apps/server/testkit/ProviderReplayHarness.ts";
import { guardEnvironment } from "./fake-agents.ts";
import * as Stream from "effect/Stream";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const FIXED_TIME = "2026-06-01T12:00:00.000Z";
const FIXED_AT = DateTime.makeUnsafe(FIXED_TIME);
function readDiscoveryPath(): string {
  const wireNames = NodeFS.readFileSync(
    NodePath.resolve(import.meta.dirname, "../../rust/ocean-server/src/wire_names.rs"),
    "utf8",
  );
  const match = wireNames.match(/pub const DISCOVERY_PATH:\s*&str\s*=\s*"([^"]+)"/);
  if (!match?.[1]) {
    throw new Error("Could not read DISCOVERY_PATH from wire_names.rs");
  }
  return match[1];
}
const DISCOVERY_PATH = readDiscoveryPath();
const DRIVER = ProviderDriverKind.make("acpRegistry");
const INSTANCE = ProviderInstanceId.make("replayFixture");
const OTHER_INSTANCE = ProviderInstanceId.make("otherInstance");
const MODEL_SELECTION = { instanceId: INSTANCE, model: "fixture-model" };
const ALT_MODEL_SELECTION = { instanceId: INSTANCE, model: "fixture-model-v2" };
const PROJECT_ID = ProjectId.make("project:wcmp:main");

const THREAD_MAIN = ThreadId.make("thread:wcmp:main");
const THREAD_UNFINISHED = ThreadId.make("thread:wcmp:unfinished");
const THREAD_APPROVAL = ThreadId.make("thread:wcmp:approval");
const THREAD_QUEUED = ThreadId.make("thread:wcmp:queued");
const THREAD_EMPTY = ThreadId.make("thread:wcmp:empty");
const THREAD_ARCHIVE_PARENT = ThreadId.make("thread:wcmp:archive-parent");
const THREAD_ARCHIVE_SIDE = ThreadId.make("thread:wcmp:archive-side");
const THREAD_NEW = ThreadId.make("thread:wcmp:new");

const NORMALISATIONS = [
  "orchestration_events.event_id: generated per-write ID (ev:<cmd>:<i> in Rust vs UUID in Node)",
  "orchestration_v2_effect_outbox.effect_id: compared by effect_type/thread_id/command_id/payload_json (generated ID may differ)",
] as const;

const TRACKED_TABLES = [
  "orchestration_events",
  "orchestration_command_receipts",
  "orchestration_v2_effect_outbox",
  "pending_settle_scripts",
  "orchestration_v2_projection_threads",
  "orchestration_v2_projection_runs",
  "orchestration_v2_projection_run_attempts",
  "orchestration_v2_projection_runtime_requests",
  "orchestration_v2_projection_provider_sessions",
  "orchestration_v2_projection_provider_session_bindings",
] as const;

const THREAD_SETTLE_SESSION = ThreadId.make("thread:wcmp:settle-session");
const THREAD_NEW_PR = ThreadId.make("thread:wcmp:new-pr");

const SEED_CAPABILITIES = {
  sessions: {
    supportsMultipleProviderThreadsPerSession: true,
    supportsModelSwitchInSession: false,
    supportsProviderSwitchingViaHandoff: false,
    supportsRuntimeModeSwitchInSession: false,
    pendingRequestsSurviveRestart: false,
  },
  threads: {
    canCreateEmptyThread: true,
    canReadThreadSnapshot: true,
    canRollbackThread: false,
    canForkThread: false,
    canForkFromTurn: false,
    canForkFromSubagentThread: false,
    exposesNativeThreadId: false,
  },
  turns: {
    exposesNativeTurnId: false,
    emitsTurnStarted: true,
    emitsTurnCompleted: true,
    supportsInterrupt: true,
    supportsActiveSteering: false,
    supportsSteeringByInterruptRestart: false,
    supportsQueuedMessages: false,
    terminalStatusQuality: "strong",
  },
  streaming: {
    streamsAssistantText: true,
    streamsReasoning: false,
    streamsToolOutput: false,
    streamsPlanText: false,
    emitsMessageCompleted: true,
  },
  tools: {
    exposesToolItemIds: false,
    emitsToolStarted: false,
    emitsToolCompleted: false,
    emitsToolOutput: false,
    supportsMcpTools: false,
    supportsDynamicToolCallbacks: false,
  },
  approvals: {
    supportsCommandApproval: false,
    supportsFileReadApproval: false,
    supportsFileChangeApproval: false,
    supportsApplyPatchApproval: false,
    approvalsHaveNativeRequestIds: false,
    approvalCallbacksAreLiveOnly: false,
    approvalsCanOriginateFromSubagents: false,
  },
  planning: {
    emitsPlanUpdated: false,
    emitsTodoList: false,
    emitsProposedPlan: false,
    supportsStructuredQuestions: false,
    planDeltasHaveItemIds: false,
  },
  subagents: {
    supportsSubagents: false,
    exposesSubagentThreadIds: false,
    emitsSubagentLifecycle: false,
    canWaitForSubagents: false,
    canCloseSubagents: false,
    canForkSubagentThread: false,
  },
  context: {
    acceptsSystemContext: false,
    acceptsDeveloperContext: false,
    acceptsSyntheticUserContext: false,
    canGenerateSummaries: false,
    canConsumeHandoffSummaries: false,
    supportsDeltaHandoff: false,
    supportsFullThreadHandoff: false,
    maxRecommendedHandoffChars: null,
  },
  checkpointing: {
    appCanCheckpointFilesystem: false,
    supportsNestedCheckpointScopes: false,
    providerCanRollbackConversation: false,
    providerRollbackReturnsSnapshot: false,
    providerCanReadConversationSnapshot: false,
  },
  identity: {
    nativeThreadIds: "none",
    nativeTurnIds: "none",
    nativeItemIds: "none",
    nativeRequestIds: "none",
  },
  runtimePolicy: { enforcement: "client-boundary" },
};

type DiffEntry = { path: string; node: unknown; rust: unknown };

function parseJsonMaybe(value: unknown): unknown {
  if (typeof value !== "string") return value;
  const trimmed = value.trim();
  if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return value;
  try {
    return JSON.parse(trimmed);
  } catch {
    return value;
  }
}

function diffExact(
  nodeVal: unknown,
  rustVal: unknown,
  at: string,
  out: DiffEntry[],
  limit = 25,
): void {
  if (out.length >= limit) return;
  if (Object.is(nodeVal, rustVal)) return;
  if (
    typeof nodeVal !== typeof rustVal ||
    nodeVal === null ||
    rustVal === null ||
    typeof nodeVal !== "object" ||
    typeof rustVal !== "object"
  ) {
    out.push({ path: at, node: nodeVal, rust: rustVal });
    return;
  }
  if (Array.isArray(nodeVal) || Array.isArray(rustVal)) {
    if (!Array.isArray(nodeVal) || !Array.isArray(rustVal)) {
      out.push({ path: at, node: nodeVal, rust: rustVal });
      return;
    }
    if (nodeVal.length !== rustVal.length) {
      out.push({ path: `${at}.length`, node: nodeVal.length, rust: rustVal.length });
    }
    const min = Math.min(nodeVal.length, rustVal.length);
    for (let i = 0; i < min; i++) {
      diffExact(nodeVal[i], rustVal[i], `${at}[${i}]`, out, limit);
    }
    return;
  }
  const nObj = nodeVal as Record<string, unknown>;
  const rObj = rustVal as Record<string, unknown>;
  const keys = new Set([...Object.keys(nObj), ...Object.keys(rObj)]);
  for (const key of [...keys].sort()) {
    const hasN = Object.hasOwn(nObj, key);
    const hasR = Object.hasOwn(rObj, key);
    if (!hasN || !hasR) {
      out.push({
        path: `${at}.${key}`,
        node: hasN ? nObj[key] : "<MISSING>",
        rust: hasR ? rObj[key] : "<MISSING>",
      });
      continue;
    }
    diffExact(nObj[key], rObj[key], `${at}.${key}`, out, limit);
  }
}

function normaliseTableRows(
  table: string,
  rows: Array<Record<string, unknown>>,
): Array<Record<string, unknown>> {
  return rows.map((row) => {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(row)) {
      if (table === "orchestration_events" && k === "event_id") continue;
      if (table === "orchestration_v2_effect_outbox" && k === "effect_id") continue;
      if (k.endsWith("_json")) {
        out[k] = parseJsonMaybe(v);
      } else {
        out[k] = v;
      }
    }
    return out;
  });
}

function snapshotTables(dbPath: string): Record<string, Array<Record<string, unknown>>> {
  const db = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    const out: Record<string, Array<Record<string, unknown>>> = {};
    for (const table of TRACKED_TABLES) {
      const exists = db
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
        .get(table);
      if (!exists) {
        out[table] = [];
        continue;
      }
      const orderCol =
        table === "orchestration_events"
          ? "ORDER BY sequence ASC"
          : table === "orchestration_v2_effect_outbox"
            ? "ORDER BY command_id ASC, effect_type ASC, thread_id ASC"
            : table === "orchestration_command_receipts"
              ? "ORDER BY accepted_at ASC, command_id ASC"
              : "";
      out[table] = normaliseTableRows(
        table,
        db.prepare(`SELECT * FROM ${table} ${orderCol}`).all() as Array<Record<string, unknown>>,
      );
    }
    return out;
  } finally {
    db.close();
  }
}

function fileSize(p: string): number {
  try {
    return NodeFS.statSync(p).size;
  } catch {
    return 0;
  }
}

function makeNoopProjectEnrichment() {
  const empty = {
    repositoryIdentity: null,
    faviconPath: null,
    repositoryIdentityResolved: false,
  };
  return Layer.effect(
    ProjectEnrichmentService.ProjectEnrichmentService,
    Effect.gen(function* () {
      const changes = yield* PubSub.unbounded<ProjectEnrichmentService.ProjectEnrichmentChange>();
      return ProjectEnrichmentService.ProjectEnrichmentService.of({
        peek: () => Effect.succeed(empty),
        request: () => Effect.void,
        getAvailable: () => Effect.succeed(empty),
        readRepositoryIdentity: () => Effect.succeed(null),
        invalidate: () => Effect.void,
        refreshRepositoryIdentity: () => Effect.void,
        subscribeChanges: PubSub.subscribe(changes),
      });
    }),
  );
}

function makeStubProjectService() {
  return Layer.effect(
    ProjectService.ProjectService,
    Effect.gen(function* () {
      const projects = yield* ProjectStore.ProjectStoreV2;
      return {
        getShell: (id: ProjectId) => projects.getShell(id),
        getById: (id: ProjectId) => projects.get(id),
      } as unknown as ProjectService.ProjectService["Service"];
    }),
  );
}

function baseThread(id: string, title: string, extra: Record<string, unknown> = {}) {
  return {
    createdBy: "user",
    creationSource: "web",
    id,
    projectId: PROJECT_ID,
    title,
    providerInstanceId: INSTANCE,
    modelSelection: MODEL_SELECTION,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: "main",
    worktreePath: "/tmp/wcmp-wt",
    pullRequests: [],
    lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: id },
    forkedFrom: null,
    activeProviderThreadId: null,
    createdAt: FIXED_AT,
    updatedAt: FIXED_AT,
    archivedAt: null,
    settledOverride: null,
    settledAt: null,
    snoozedUntil: null,
    snoozedAt: null,
    lastVisitedAt: null,
    deletedAt: null,
    ...extra,
  };
}

function makeLayer(dbPath: string, threadGroupsEnabled = true) {
  const databaseLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const baseRuntime = ProviderReplayHarness.layerWithRegistry(
    { name: "rust-write-compare" },
    ProviderAdapterRegistry.layerFromAdapters([]),
    {
      databaseLayer,
      runEffectWorker: false,
      settings: {
        threadGroupsEnabled,
        providerInstances: {
          [INSTANCE]: { driver: DRIVER, enabled: true },
          [OTHER_INSTANCE]: { driver: DRIVER, enabled: true },
        },
      },
    },
  );
  const managementLayer = Layer.effect(
    ThreadManagementService.ThreadManagementService,
    Effect.gen(function* () {
      const threads = yield* ThreadManagementService.ThreadManagementService;
      return ThreadManagementService.ThreadManagementService.of({
        ...threads,
        ensureLegacyTranscript: () => Effect.void,
        streamStoredEventsFrom: () => Stream.empty,
      });
    }),
  ).pipe(Layer.provide(baseRuntime));
  const projectStoreLayer = ProjectStore.layer.pipe(Layer.provide(databaseLayer));
  const eventStoreLayer = OrchestrationEventStore.layer.pipe(Layer.provide(databaseLayer));
  const stubProjectServiceLayer = makeStubProjectService().pipe(Layer.provide(projectStoreLayer));
  return Layer.mergeAll(
    baseRuntime,
    managementLayer,
    projectStoreLayer,
    stubProjectServiceLayer,
    eventStoreLayer,
    makeNoopProjectEnrichment(),
    databaseLayer,
  );
}

async function seedBaseDb(dbPath: string): Promise<void> {
  NodeFS.rmSync(dbPath, { force: true });
  NodeFS.rmSync(`${dbPath}-wal`, { force: true });
  NodeFS.rmSync(`${dbPath}-shm`, { force: true });

  const layer = makeLayer(dbPath, true);
  const program = Effect.gen(function* () {
    yield* TestClock.setTime(Date.parse(FIXED_TIME));
    const eventStore = yield* OrchestrationEventStore.OrchestrationEventStore;
    const projectStore = yield* ProjectStore.ProjectStoreV2;
    const sink = yield* EventSink.EventSinkV2;

    const projectCreated = yield* eventStore.appendProjectEvent({
      eventId: EventId.make("ev:wcmp:project:1"),
      type: "project.created",
      aggregateKind: "project",
      aggregateId: PROJECT_ID,
      occurredAt: FIXED_TIME as never,
      commandId: CommandId.make("cmd:wcmp:project:1"),
      causationEventId: null,
      correlationId: null,
      payload: {
        projectId: PROJECT_ID,
        title: "Write Compare Project",
        workspaceRoot: "/tmp/wcmp-repo",
        defaultModelSelection: MODEL_SELECTION,
        defaultThreadEnvMode: "local",
        scripts: [],
        createdAt: FIXED_TIME,
        updatedAt: FIXED_TIME,
      },
      metadata: {},
    });
    yield* projectStore.apply(projectCreated);

    const threads: Array<Record<string, unknown>> = [
      baseThread(THREAD_MAIN, "Main thread", {
        pullRequests: [
          {
            host: "github.com",
            repository: "example/repo",
            number: 42,
            url: "https://github.com/example/repo/pull/42",
            source: "agent",
            linkedAt: FIXED_TIME,
            snapshot: null,
            stack: null,
          },
        ],
      }),
      baseThread(THREAD_UNFINISHED, "Unfinished work thread"),
      baseThread(THREAD_APPROVAL, "Pending approval thread"),
      baseThread(THREAD_QUEUED, "Queued run thread"),
      baseThread(THREAD_EMPTY, "Empty thread", { worktreePath: null }),
      baseThread(THREAD_ARCHIVE_PARENT, "Archive parent"),
      baseThread(THREAD_ARCHIVE_SIDE, "Archive side chat", {
        lineage: {
          parentThreadId: THREAD_ARCHIVE_PARENT,
          relationshipToParent: "fork",
          rootThreadId: THREAD_ARCHIVE_PARENT,
          sideChat: true,
        },
      }),
      baseThread(THREAD_SETTLE_SESSION, "Settle with session"),
    ];

    for (let i = 0; i < threads.length; i++) {
      const th = threads[i]!;
      yield* sink.write({
        events: [
          {
            id: EventId.make(`ev:wcmp:seed:th:${i}`),
            threadId: ThreadId.make(String(th.id)),
            type: "thread.created",
            occurredAt: FIXED_AT,
            providerInstanceId: INSTANCE,
            payload: th as never,
          },
        ],
      });
    }

    // Completed run on THREAD_MAIN (enables thread.mark-unread).
    yield* sink.write({
      events: [
        {
          id: EventId.make("ev:wcmp:seed:run:main"),
          threadId: THREAD_MAIN,
          runId: "run:wcmp:main:1" as never,
          type: "run.updated",
          occurredAt: FIXED_AT,
          providerInstanceId: INSTANCE,
          payload: {
            id: "run:wcmp:main:1",
            threadId: THREAD_MAIN,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: "msg:wcmp:main:1",
            rootNodeId: "node:wcmp:main:1",
            activeAttemptId: null,
            status: "completed",
            requestedAt: FIXED_AT,
            startedAt: FIXED_AT,
            completedAt: DateTime.makeUnsafe("2026-06-01T11:50:00.000Z"),
            checkpointId: null,
            contextHandoffId: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:run:unfinished"),
          threadId: THREAD_UNFINISHED,
          runId: "run:wcmp:unfinished:1" as never,
          type: "run.updated",
          occurredAt: FIXED_AT,
          providerInstanceId: INSTANCE,
          payload: {
            id: "run:wcmp:unfinished:1",
            threadId: THREAD_UNFINISHED,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: "msg:wcmp:unfinished:1",
            rootNodeId: "node:wcmp:unfinished:1",
            activeAttemptId: null,
            status: "running",
            requestedAt: FIXED_AT,
            startedAt: FIXED_AT,
            completedAt: null,
            checkpointId: null,
            contextHandoffId: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:run:queued"),
          threadId: THREAD_QUEUED,
          runId: "run:wcmp:queued:1" as never,
          type: "run.updated",
          occurredAt: FIXED_AT,
          providerInstanceId: INSTANCE,
          payload: {
            id: "run:wcmp:queued:1",
            threadId: THREAD_QUEUED,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: "msg:wcmp:queued:1",
            rootNodeId: "node:wcmp:queued:1",
            activeAttemptId: null,
            status: "queued",
            queuePosition: 1,
            requestedAt: FIXED_AT,
            startedAt: null,
            completedAt: null,
            checkpointId: null,
            contextHandoffId: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:run:ap"),
          threadId: THREAD_ARCHIVE_PARENT,
          runId: "run:wcmp:ap:1" as never,
          type: "run.updated",
          occurredAt: FIXED_AT,
          providerInstanceId: INSTANCE,
          payload: {
            id: "run:wcmp:ap:1",
            threadId: THREAD_ARCHIVE_PARENT,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: "msg:wcmp:ap:1",
            rootNodeId: "node:wcmp:ap:1",
            activeAttemptId: "att:wcmp:ap:1",
            status: "queued",
            queuePosition: 1,
            requestedAt: FIXED_AT,
            startedAt: null,
            completedAt: null,
            checkpointId: null,
            contextHandoffId: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:att:ap"),
          threadId: THREAD_ARCHIVE_PARENT,
          runId: "run:wcmp:ap:1" as never,
          nodeId: "node:wcmp:ap:1" as never,
          type: "run-attempt.updated",
          occurredAt: FIXED_AT,
          payload: {
            id: "att:wcmp:ap:1",
            runId: "run:wcmp:ap:1",
            rootNodeId: "node:wcmp:ap:1",
            attemptOrdinal: 1,
            providerInstanceId: INSTANCE,
            providerThreadId: "pt:wcmp:ap:1",
            providerTurnId: null,
            reason: "initial",
            status: "pending",
            startedAt: FIXED_AT,
            completedAt: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:req:approval"),
          threadId: THREAD_APPROVAL,
          nodeId: "node:wcmp:approval:1" as never,
          type: "runtime-request.updated",
          occurredAt: FIXED_AT,
          payload: {
            id: "req:wcmp:approval:1",
            nodeId: "node:wcmp:approval:1",
            providerTurnId: null,
            nativeRequestRef: null,
            kind: "command",
            status: "pending",
            responseCapability: { type: "live", providerSessionId: "ps:wcmp:approval:1" },
            createdAt: FIXED_AT,
            resolvedAt: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:ct:side"),
          threadId: THREAD_ARCHIVE_SIDE,
          type: "context-transfer.created",
          occurredAt: FIXED_AT,
          payload: {
            id: "ct:wcmp:archive:side",
            type: "fork",
            sourceThreadId: THREAD_ARCHIVE_PARENT,
            targetThreadId: THREAD_ARCHIVE_SIDE,
            sourcePoint: { threadId: THREAD_ARCHIVE_PARENT },
            basePoint: null,
            sourceProviderInstanceId: INSTANCE,
            targetProviderInstanceId: INSTANCE,
            targetRunId: null,
            status: "resolved_portable",
            resolution: null,
            createdBy: "user",
            error: null,
            createdAt: FIXED_AT,
            updatedAt: FIXED_AT,
            consumedAt: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:ps:archive"),
          threadId: THREAD_ARCHIVE_PARENT,
          type: "provider-session.attached",
          occurredAt: FIXED_AT,
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          payload: {
            id: "ps:wcmp:archive:1",
            driver: DRIVER,
            providerInstanceId: INSTANCE,
            status: "ready",
            cwd: "/tmp/wcmp-wt",
            model: "fixture-model",
            capabilities: SEED_CAPABILITIES,
            extensionStatuses: [],
            createdAt: FIXED_AT,
            updatedAt: FIXED_AT,
            lastError: null,
          } as never,
        },
        {
          id: EventId.make("ev:wcmp:seed:ps:settle"),
          threadId: THREAD_SETTLE_SESSION,
          type: "provider-session.attached",
          occurredAt: FIXED_AT,
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          payload: {
            id: "ps:wcmp:settle:1",
            driver: DRIVER,
            providerInstanceId: INSTANCE,
            status: "ready",
            cwd: "/tmp/wcmp-wt",
            model: "fixture-model",
            capabilities: SEED_CAPABILITIES,
            extensionStatuses: [],
            createdAt: FIXED_AT,
            updatedAt: FIXED_AT,
            lastError: null,
          } as never,
        },
      ],
    });
  });

  await Effect.runPromise(
    provideDeterministicTestRuntime(program).pipe(Effect.provide(layer), Effect.scoped),
  );
}

interface TestCommandCase {
  name: string;
  family: "organization" | "lifecycle" | "create_and_modes" | "refusal";
  command: Record<string, unknown>;
  expectAccepted: boolean;
  repeatForIdempotency?: boolean;
}

const CASES: TestCommandCase[] = [
  // Family 1: organization
  {
    name: "visit.initial",
    family: "organization",
    command: {
      type: "thread.visit",
      commandId: "cmd:org:visit:1",
      threadId: THREAD_MAIN,
      visitedAt: "2026-06-01T11:55:00.000Z",
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "visit.opened.withSearch",
    family: "organization",
    command: {
      type: "thread.visit",
      commandId: "cmd:org:visit:2",
      threadId: THREAD_MAIN,
      visitedAt: "2026-06-01T11:56:00.000Z",
      opened: true,
      searchQuery: "  Hello World  ",
    },
    expectAccepted: true,
  },
  {
    name: "markUnread.ok",
    family: "organization",
    command: {
      type: "thread.mark-unread",
      commandId: "cmd:org:unread:1",
      threadId: THREAD_MAIN,
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "markUnread.noCompletedRun",
    family: "organization",
    command: {
      type: "thread.mark-unread",
      commandId: "cmd:org:unread:fail",
      threadId: THREAD_EMPTY,
    },
    expectAccepted: false,
  },
  {
    name: "metadata.renameTitle",
    family: "organization",
    command: {
      type: "thread.metadata.update",
      commandId: "cmd:org:meta:title",
      threadId: THREAD_MAIN,
      title: "Renamed Main",
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "metadata.regenerateTitle",
    family: "organization",
    command: {
      type: "thread.metadata.update",
      commandId: "cmd:org:meta:regen",
      threadId: THREAD_MAIN,
      regenerateTitle: true,
    },
    expectAccepted: true,
  },
  {
    name: "metadata.expectedWorktreeMismatch",
    family: "organization",
    command: {
      type: "thread.metadata.update",
      commandId: "cmd:org:meta:wt-fail",
      threadId: THREAD_MAIN,
      title: "Should Fail",
      expectedWorktreePath: "/tmp/wrong-wt",
    },
    expectAccepted: false,
  },
  {
    name: "metadata.expectedBranchMismatch",
    family: "organization",
    command: {
      type: "thread.metadata.update",
      commandId: "cmd:org:meta:br-fail",
      threadId: THREAD_MAIN,
      title: "Should Fail",
      expectedBranch: "wrong-branch",
    },
    expectAccepted: false,
  },
  {
    name: "metadata.expectedEmptyFail",
    family: "organization",
    command: {
      type: "thread.metadata.update",
      commandId: "cmd:org:meta:empty-fail",
      threadId: THREAD_MAIN,
      title: "Should Fail",
      expectedEmpty: true,
    },
    expectAccepted: false,
  },
  {
    name: "pin.ok",
    family: "organization",
    command: {
      type: "thread.pin",
      commandId: "cmd:org:pin:1",
      threadId: THREAD_MAIN,
      orderKey: "a0",
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "pin.reorder.ok",
    family: "organization",
    command: {
      type: "thread.pin.reorder",
      commandId: "cmd:org:pin-reorder:1",
      threadId: THREAD_MAIN,
      orderKey: "a1",
    },
    expectAccepted: true,
  },
  {
    name: "unpin.ok",
    family: "organization",
    command: {
      type: "thread.unpin",
      commandId: "cmd:org:unpin:1",
      threadId: THREAD_MAIN,
    },
    expectAccepted: true,
  },
  {
    name: "pin.reorder.notPinned",
    family: "organization",
    command: {
      type: "thread.pin.reorder",
      commandId: "cmd:org:pin-reorder:fail",
      threadId: THREAD_MAIN,
      orderKey: "a2",
    },
    expectAccepted: false,
  },
  {
    name: "active.reorder.ok",
    family: "organization",
    command: {
      type: "thread.active.reorder",
      commandId: "cmd:org:active-reorder:1",
      threadId: THREAD_MAIN,
      orderKey: "b0",
    },
    expectAccepted: true,
  },
  {
    name: "tag.set.add",
    family: "organization",
    command: {
      type: "thread.tag.set",
      commandId: "cmd:org:tag:add",
      threadId: THREAD_MAIN,
      tag: "focus",
      tagged: true,
    },
    expectAccepted: true,
  },
  {
    name: "tag.set.remove",
    family: "organization",
    command: {
      type: "thread.tag.set",
      commandId: "cmd:org:tag:rm",
      threadId: THREAD_MAIN,
      tag: "focus",
      tagged: false,
    },
    expectAccepted: true,
  },
  {
    name: "group.set",
    family: "organization",
    command: {
      type: "thread.group.set",
      commandId: "cmd:org:group:1",
      threadId: THREAD_MAIN,
      group: { id: "backend", name: "Backend" },
    },
    expectAccepted: true,
  },
  {
    name: "toolOverrides.unfinishedRefused",
    family: "organization",
    command: {
      type: "thread.tool-overrides.set",
      commandId: "cmd:org:tools:fail",
      threadId: THREAD_UNFINISHED,
      toolOverrides: { mcpServers: { srv1: false } },
    },
    expectAccepted: false,
  },

  // Family 2: lifecycle
  {
    name: "snooze.pastRefused",
    family: "lifecycle",
    command: {
      type: "thread.snooze",
      commandId: "cmd:life:snooze:past",
      threadId: THREAD_MAIN,
      snoozedUntil: "2026-06-01T11:00:00.000Z",
    },
    expectAccepted: false,
  },
  {
    name: "snooze.approvalRefused",
    family: "lifecycle",
    command: {
      type: "thread.snooze",
      commandId: "cmd:life:snooze:approval",
      threadId: THREAD_APPROVAL,
      snoozedUntil: "2026-06-02T12:00:00.000Z",
    },
    expectAccepted: false,
  },
  {
    name: "snooze.queuedRefused",
    family: "lifecycle",
    command: {
      type: "thread.snooze",
      commandId: "cmd:life:snooze:queued",
      threadId: THREAD_QUEUED,
      snoozedUntil: "2026-06-02T12:00:00.000Z",
    },
    expectAccepted: false,
  },
  {
    name: "snooze.ok",
    family: "lifecycle",
    command: {
      type: "thread.snooze",
      commandId: "cmd:life:snooze:ok",
      threadId: THREAD_MAIN,
      snoozedUntil: "2026-06-02T12:00:00.000Z",
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "unsnooze.ok",
    family: "lifecycle",
    command: {
      type: "thread.unsnooze",
      commandId: "cmd:life:unsnooze:ok",
      threadId: THREAD_MAIN,
    },
    expectAccepted: true,
  },
  {
    name: "autoSettle.disable",
    family: "lifecycle",
    command: {
      type: "thread.auto-settle.set",
      commandId: "cmd:life:autosettle:off",
      threadId: THREAD_MAIN,
      enabled: false,
    },
    expectAccepted: true,
  },
  {
    name: "autoSettle.enable",
    family: "lifecycle",
    command: {
      type: "thread.auto-settle.set",
      commandId: "cmd:life:autosettle:on",
      threadId: THREAD_MAIN,
      enabled: true,
    },
    expectAccepted: true,
  },
  {
    name: "settle.runningRefused",
    family: "lifecycle",
    command: {
      type: "thread.settle",
      commandId: "cmd:life:settle:running",
      threadId: THREAD_UNFINISHED,
    },
    expectAccepted: false,
  },
  {
    name: "settle.queuedRefused",
    family: "lifecycle",
    command: {
      type: "thread.settle",
      commandId: "cmd:life:settle:queued",
      threadId: THREAD_QUEUED,
    },
    expectAccepted: false,
  },
  {
    name: "settle.approvalRefused",
    family: "lifecycle",
    command: {
      type: "thread.settle",
      commandId: "cmd:life:settle:approval",
      threadId: THREAD_APPROVAL,
    },
    expectAccepted: false,
  },
  {
    name: "settle.ok",
    family: "lifecycle",
    command: {
      type: "thread.settle",
      commandId: "cmd:life:settle:ok",
      threadId: THREAD_MAIN,
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "settle.withActiveSession",
    family: "lifecycle",
    command: {
      type: "thread.settle",
      commandId: "cmd:life:settle:session",
      threadId: THREAD_SETTLE_SESSION,
    },
    expectAccepted: true,
  },
  {
    name: "unsettle.ok",
    family: "lifecycle",
    command: {
      type: "thread.unsettle",
      commandId: "cmd:life:unsettle:ok",
      threadId: THREAD_MAIN,
    },
    expectAccepted: true,
  },
  {
    name: "archive.cascadeSideChat",
    family: "lifecycle",
    command: {
      type: "thread.archive",
      commandId: "cmd:life:archive:parent",
      threadId: THREAD_ARCHIVE_PARENT,
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "archive.alreadyArchivedRefused",
    family: "lifecycle",
    command: {
      type: "thread.archive",
      commandId: "cmd:life:archive:again",
      threadId: THREAD_ARCHIVE_PARENT,
    },
    expectAccepted: false,
  },
  {
    name: "unarchive.cascadeSideChat",
    family: "lifecycle",
    command: {
      type: "thread.unarchive",
      commandId: "cmd:life:unarchive:parent",
      threadId: THREAD_ARCHIVE_PARENT,
    },
    expectAccepted: true,
  },
  {
    name: "unarchive.notArchivedRefused",
    family: "lifecycle",
    command: {
      type: "thread.unarchive",
      commandId: "cmd:life:unarchive:again",
      threadId: THREAD_ARCHIVE_PARENT,
    },
    expectAccepted: false,
  },

  // Family 3: create_and_modes
  {
    name: "create.ok",
    family: "create_and_modes",
    command: {
      type: "thread.create",
      commandId: "cmd:cm:create:ok",
      threadId: THREAD_NEW,
      projectId: PROJECT_ID,
      title: "Created Thread",
      modelSelection: MODEL_SELECTION,
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
      createdAt: FIXED_TIME,
    },
    expectAccepted: true,
    repeatForIdempotency: true,
  },
  {
    name: "create.reviewPullRequest",
    family: "create_and_modes",
    command: {
      type: "thread.create",
      commandId: "cmd:cm:create:pr",
      threadId: THREAD_NEW_PR,
      projectId: PROJECT_ID,
      title: "Review PR Thread",
      modelSelection: MODEL_SELECTION,
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      reviewPullRequest: {
        host: "github.com",
        repository: "example/repo",
        number: 99,
        url: "https://github.com/example/repo/pull/99",
      },
      createdBy: "user",
      creationSource: "web",
      createdAt: FIXED_TIME,
    },
    expectAccepted: true,
  },
  {
    name: "create.duplicateRefused",
    family: "create_and_modes",
    command: {
      type: "thread.create",
      commandId: "cmd:cm:create:dup",
      threadId: THREAD_NEW,
      projectId: PROJECT_ID,
      title: "Duplicate",
      modelSelection: MODEL_SELECTION,
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
      createdAt: FIXED_TIME,
    },
    expectAccepted: false,
  },
  {
    name: "runtimeMode.set",
    family: "create_and_modes",
    command: {
      type: "thread.runtime-mode.set",
      commandId: "cmd:cm:rt:1",
      threadId: THREAD_NEW,
      runtimeMode: "full-access",
    },
    expectAccepted: true,
  },
  {
    name: "interactionMode.set",
    family: "create_and_modes",
    command: {
      type: "thread.interaction-mode.set",
      commandId: "cmd:cm:int:1",
      threadId: THREAD_NEW,
      interactionMode: "plan",
    },
    expectAccepted: true,
  },
  // Unsupported command refusals (Rust must refuse cleanly, never accept)
  {
    name: "refusal.modelSelectionSameInstance",
    family: "refusal",
    command: {
      type: "thread.model-selection.set",
      commandId: "cmd:ref:model-same",
      threadId: THREAD_NEW,
      modelSelection: ALT_MODEL_SELECTION,
    },
    expectAccepted: false,
  },
  {
    name: "refusal.modelSwitchInstance",
    family: "refusal",
    command: {
      type: "thread.model-selection.set",
      commandId: "cmd:ref:model-switch",
      threadId: THREAD_NEW,
      modelSelection: { instanceId: OTHER_INSTANCE, model: "other" },
    },
    expectAccepted: false,
  },
  {
    name: "refusal.messageDispatch",
    family: "refusal",
    command: {
      type: "message.dispatch",
      commandId: "cmd:ref:msg",
      threadId: THREAD_MAIN,
      text: "hello",
    },
    expectAccepted: false,
  },
  {
    name: "refusal.threadDelete",
    family: "refusal",
    command: {
      type: "thread.delete",
      commandId: "cmd:ref:del",
      threadId: THREAD_EMPTY,
    },
    expectAccepted: false,
  },
];

async function runFamilyCompare(
  family: "organization" | "lifecycle" | "create_and_modes" | "all",
  rustProbe: string,
  outDir: string,
): Promise<boolean> {
  const selected = CASES.filter((c) => family === "all" || c.family === family);
  const workDir = NodePath.join(outDir, `family-${family}`);
  NodeFS.rmSync(workDir, { recursive: true, force: true });
  NodeFS.mkdirSync(workDir, { recursive: true });
  const seedPath = NodePath.join(workDir, "seed.sqlite");
  await seedBaseDb(seedPath);

  const nodeDb = NodePath.join(workDir, "node.sqlite");
  const rustDb = NodePath.join(workDir, "rust.sqlite");
  NodeFS.copyFileSync(seedPath, nodeDb);
  NodeFS.copyFileSync(seedPath, rustDb);
  const rustStateDir = NodePath.join(workDir, "rust-state");
  NodeFS.mkdirSync(rustStateDir, { recursive: true });

  // Run Node OrchestratorV2 on nodeDb
  const nodeOutcomes: Array<{
    name: string;
    accepted: boolean;
    message?: string;
    walDelta: number;
    dbDelta: number;
  }> = [];
  const nodeLayer = makeLayer(nodeDb, true);
  const nodeProgram = Effect.gen(function* () {
    yield* TestClock.setTime(Date.parse(FIXED_TIME));
    const orchestrator = yield* OrchestratorV2;
    for (const c of selected) {
      if (c.family === "refusal") continue;
      const walBefore = fileSize(`${nodeDb}-wal`);
      const dbBefore = fileSize(nodeDb);
      const exit = yield* orchestrator.dispatch(c.command as never).pipe(Effect.exit);
      const walAfter = fileSize(`${nodeDb}-wal`);
      const dbAfter = fileSize(nodeDb);
      if (Exit.isSuccess(exit)) {
        nodeOutcomes.push({
          name: c.name,
          accepted: true,
          walDelta: walAfter - walBefore,
          dbDelta: dbAfter - dbBefore,
        });
        if (c.repeatForIdempotency) {
          yield* orchestrator.dispatch(c.command as never).pipe(Effect.exit);
        }
      } else {
        nodeOutcomes.push({
          name: c.name,
          accepted: false,
          message: String(exit.cause),
          walDelta: walAfter - walBefore,
          dbDelta: dbAfter - dbBefore,
        });
      }
    }
  });
  await Effect.runPromise(
    provideDeterministicTestRuntime(nodeProgram).pipe(Effect.provide(nodeLayer), Effect.scoped),
  );

  // Run Rust write_probe dispatch-batch on rustDb
  const rustStdinLines = selected.flatMap((c) => {
    const line = JSON.stringify({
      command: c.command,
      clock: FIXED_TIME,
      threadGroupsEnabled: true,
      recordRejection: c.family !== "refusal",
    });
    return c.repeatForIdempotency && c.expectAccepted ? [line, line] : [line];
  });
  const rustOut = NodeChildProcess.execFileSync(
    rustProbe,
    [
      "dispatch-batch",
      "--db",
      rustDb,
      "--state-dir",
      rustStateDir,
      "--clock",
      FIXED_TIME,
      "--thread-groups",
    ],
    {
      input: `${rustStdinLines.join("\n")}\n`,
      encoding: "utf8",
    },
  )
    .trim()
    .split(/\r?\n/)
    .filter(Boolean)
    .map((l) => JSON.parse(l) as Record<string, unknown>);

  let rustIdx = 0;
  let passed = 0;
  let failed = 0;
  const diskRows: string[] = [];
  for (const c of selected) {
    const rRes = rustOut[rustIdx++]!;
    if (c.family === "refusal") {
      if (rRes.ok === false && rRes.kind === "rejected") {
        console.log(`PASS refusal:${c.name} -> ${String(rRes.message)}`);
        passed++;
      } else {
        console.log(
          `FAIL refusal:${c.name}: expected clean rejection, got ${JSON.stringify(rRes)}`,
        );
        failed++;
      }
      continue;
    }
    const nRes = nodeOutcomes.find((o) => o.name === c.name)!;
    const rustAccepted = rRes.ok === true;
    const rStats = (rRes.stats ?? {}) as Record<string, number>;
    const rWalDelta = (rStats.walBytesAfter ?? 0) - (rStats.walBytesBefore ?? 0);
    const rDbDelta = (rStats.dbBytesAfter ?? 0) - (rStats.dbBytesBefore ?? 0);
    if (nRes.accepted !== rustAccepted) {
      console.log(
        `FAIL outcome:${c.name}: node=${nRes.accepted} (${nRes.message ?? "ok"}) rust=${rustAccepted} (${String(rRes.message ?? "ok")})`,
      );
      failed++;
    } else {
      console.log(`PASS outcome:${c.name} (accepted=${rustAccepted})`);
      passed++;
    }
    diskRows.push(
      `  ${c.name}: rust(wal=${rWalDelta >= 0 ? "+" : ""}${rWalDelta}B, db=${rDbDelta >= 0 ? "+" : ""}${rDbDelta}B, ${rStats.elapsedUs ?? 0}us) node(wal=${nRes.walDelta >= 0 ? "+" : ""}${nRes.walDelta}B, db=${nRes.dbDelta >= 0 ? "+" : ""}${nRes.dbDelta}B)`,
    );
    if (c.repeatForIdempotency && c.expectAccepted) {
      const replay = rustOut[rustIdx++]!;
      if (replay.ok === true && replay.replayed === true) {
        console.log(`PASS idempotency:${c.name}`);
        passed++;
      } else {
        console.log(`FAIL idempotency:${c.name}: got ${JSON.stringify(replay)}`);
        failed++;
      }
    }
  }

  console.log("\nNormalisations applied:");
  for (const n of NORMALISATIONS) console.log(`  - ${n}`);

  const nSnap = snapshotTables(nodeDb);
  const rSnap = snapshotTables(rustDb);
  console.log("\nReceipt error text comparison:");
  const rReceipts = new Map(
    (rSnap.orchestration_command_receipts ?? []).map((row) => [String(row.command_id), row.error]),
  );
  let errorDiffs = 0;
  for (const nRow of nSnap.orchestration_command_receipts ?? []) {
    if (nRow.status !== "rejected") continue;
    const cid = String(nRow.command_id);
    const nErr = nRow.error ?? null;
    const rErr = rReceipts.get(cid) ?? null;
    if (nErr === rErr) {
      console.log(`  EQUAL ${cid}: ${JSON.stringify(nErr)}`);
    } else {
      errorDiffs++;
      console.log(
        `  DIFF  ${cid}:\n    node=${JSON.stringify(nErr)}\n    rust=${JSON.stringify(rErr)}`,
      );
    }
  }
  console.log(`  Receipt error diffs: ${errorDiffs}`);
  for (const table of TRACKED_TABLES) {
    const diffs: DiffEntry[] = [];
    diffExact(nSnap[table], rSnap[table], table, diffs, 20);
    if (diffs.length === 0) {
      console.log(`PASS table.${table} (${nSnap[table]!.length} rows)`);
      passed++;
    } else {
      console.log(
        `FAIL table.${table} (${diffs.length} diffs; node=${nSnap[table]!.length} rust=${rSnap[table]!.length})`,
      );
      for (const d of diffs.slice(0, 12)) {
        console.log(`  - ${d.path}: node=${JSON.stringify(d.node)} rust=${JSON.stringify(d.rust)}`);
      }
      failed++;
    }
  }

  console.log("\nDisk-write baseline:");
  for (const line of diskRows) console.log(line);
  console.log(`\nSummary (${family}): ${passed} passed, ${failed} failed.`);
  return failed === 0;
}

async function waitHttp200(url: string, timeoutMs = 15_000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const ok = await new Promise<boolean>((resolve) => {
      const req = NodeHttp.get(url, (res) => {
        res.resume();
        resolve(res.statusCode === 200);
      });
      req.on("error", () => resolve(false));
    });
    if (ok) return true;
    await new Promise<void>((r) => setTimeout(r, 50));
  }
  return false;
}

async function runSafetyMatrix(rustProbe: string, outDir: string): Promise<boolean> {
  const nodeBundle = NodePath.join(process.cwd(), "apps", "server", "dist", "bin.mjs");
  if (!NodeFS.existsSync(nodeBundle)) {
    throw new Error(`Missing bundled Node server at ${nodeBundle}`);
  }
  const workDir = NodePath.join(outDir, "safety");
  NodeFS.rmSync(workDir, { recursive: true, force: true });
  NodeFS.mkdirSync(workDir, { recursive: true });
  let passed = 0;
  let failed = 0;
  const check = (name: string, ok: boolean, detail: string) => {
    if (ok) {
      console.log(`PASS ${name}: ${detail}`);
      passed++;
    } else {
      console.log(`FAIL ${name}: ${detail}`);
      failed++;
    }
  };

  // 1a. Rust holds server-owner.sqlite -> Node must refuse to start.
  const lockDir1 = NodePath.join(workDir, "lock-rust-first");
  const lockState1 = NodePath.join(lockDir1, "userdata");
  NodeFS.mkdirSync(lockState1, { recursive: true });
  const rustHolder = NodeChildProcess.spawn(rustProbe, ["hold-lock", lockState1], {
    stdio: ["pipe", "pipe", "pipe"],
  });
  try {
    await new Promise<void>((resolve, reject) => {
      const to = setTimeout(() => reject(new Error("rust holder timeout")), 5000);
      rustHolder.stdout.once("data", (d) => {
        if (String(d).includes("LOCKED")) {
          clearTimeout(to);
          resolve();
        }
      });
    });
    const nodeTry = NodeChildProcess.spawnSync(
      process.execPath,
      [
        nodeBundle,
        "--mode",
        "web",
        "--base-dir",
        lockDir1,
        "--host",
        "127.0.0.1",
        "--port",
        "4941",
        "--no-browser",
      ],
      { encoding: "utf8", timeout: 15_000 },
    );
    const nodeOut = `${nodeTry.stdout ?? ""}\n${nodeTry.stderr ?? ""}`;
    check(
      "ownership.rustBlocksNode",
      nodeTry.status !== 0 && /already owns|server-owner\.sqlite/i.test(nodeOut),
      `exit=${nodeTry.status}`,
    );
  } finally {
    rustHolder.stdin.end();
    rustHolder.kill();
  }

  // 1b. Node holds server-owner.sqlite -> Rust must refuse.
  const lockDir2 = NodePath.join(workDir, "lock-node-first");
  const lockState2 = NodePath.join(lockDir2, "userdata");
  NodeFS.mkdirSync(lockState2, { recursive: true });
  const nodeHolder = NodeChildProcess.spawn(
    process.execPath,
    [
      nodeBundle,
      "--mode",
      "web",
      "--base-dir",
      lockDir2,
      "--host",
      "127.0.0.1",
      "--port",
      "4942",
      "--no-browser",
    ],
    { stdio: ["ignore", "pipe", "pipe"], env: guardEnvironment(workDir, { ...process.env }) },
  );
  try {
    const ready = await waitHttp200(`http://127.0.0.1:4942${DISCOVERY_PATH}`, 20_000);
    if (!ready) throw new Error("Node holder did not start on 4942");
    const rustTry = NodeChildProcess.spawnSync(rustProbe, ["hold-lock", lockState2], {
      encoding: "utf8",
      timeout: 5000,
    });
    const rustErr = `${rustTry.stdout ?? ""}\n${rustTry.stderr ?? ""}`;
    check(
      "ownership.nodeBlocksRust",
      rustTry.status === 78 && /already owns|server-owner\.sqlite/i.test(rustErr),
      `exit=${rustTry.status} err=${rustErr.trim()}`,
    );
  } finally {
    nodeHolder.kill();
    await new Promise<void>((r) => setTimeout(r, 300));
  }

  // 2. Crash tests: before-begin, after-events-before-commit, after-commit.
  const baseSeed = NodePath.join(workDir, "crash-seed.sqlite");
  await seedBaseDb(baseSeed);
  for (const point of ["before-begin", "after-events-before-commit", "after-commit"] as const) {
    const cDb = NodePath.join(workDir, `crash-${point}.sqlite`);
    const cState = NodePath.join(workDir, `crash-state-${point}`);
    NodeFS.copyFileSync(baseSeed, cDb);
    NodeFS.mkdirSync(cState, { recursive: true });
    const cmd = JSON.stringify({
      type: "thread.metadata.update",
      commandId: `cmd:crash:${point}`,
      threadId: THREAD_MAIN,
      title: `Crash ${point}`,
    });
    const proc = NodeChildProcess.spawnSync(
      rustProbe,
      [
        "dispatch",
        "--db",
        cDb,
        "--state-dir",
        cState,
        "--clock",
        FIXED_TIME,
        "--fault",
        point,
        "--crash-on-fault",
        cmd,
      ],
      { encoding: "utf8" },
    );
    const db = new NodeSqlite.DatabaseSync(cDb, { readOnly: true });
    const evCount = (
      db
        .prepare("SELECT COUNT(*) AS n FROM orchestration_events WHERE command_id = ?")
        .get(`cmd:crash:${point}`) as { n: number }
    ).n;
    const title = (
      db
        .prepare("SELECT title FROM orchestration_v2_projection_threads WHERE thread_id = ?")
        .get(THREAD_MAIN) as { title: string }
    ).title;
    db.close();
    const expectedCommitted = point === "after-commit";
    check(
      `crash.${point}`,
      proc.status === 99 &&
        (expectedCommitted
          ? evCount === 1 && title === `Crash ${point}`
          : evCount === 0 && title === "Main thread"),
      `exit=${proc.status} evCount=${evCount} title=${title}`,
    );
    // Reopen a copy with Rust and confirm readable and writable.
    const rDb = NodePath.join(workDir, `crash-${point}-rust.sqlite`);
    const rState = NodePath.join(workDir, `crash-state-${point}-rust`);
    NodeFS.copyFileSync(cDb, rDb);
    NodeFS.mkdirSync(rState, { recursive: true });
    const rustReopen = NodeChildProcess.spawnSync(
      rustProbe,
      [
        "dispatch",
        "--db",
        rDb,
        "--state-dir",
        rState,
        "--clock",
        FIXED_TIME,
        JSON.stringify({
          type: "thread.pin",
          commandId: `cmd:crash:rust-reopen:${point}`,
          threadId: THREAD_MAIN,
        }),
      ],
      { encoding: "utf8", timeout: 15_000 },
    );
    const rustReopenParsed =
      rustReopen.error === undefined && rustReopen.stdout.trim().length > 0
        ? (JSON.parse(rustReopen.stdout.trim()) as Record<string, unknown>)
        : undefined;
    check(
      `crash.${point}.rustReopenWrite`,
      rustReopen.status === 0 && rustReopenParsed?.ok === true,
      `status=${rustReopen.status} out=${rustReopen.stdout?.trim() ?? ""}`,
    );
    // Reopen with Node OrchestratorV2 and confirm readable.
    const nodeReadOk = await Effect.runPromise(
      provideDeterministicTestRuntime(
        Effect.gen(function* () {
          const orchestrator = yield* OrchestratorV2;
          const exit = yield* orchestrator
            .dispatch({
              type: "thread.pin",
              commandId: `cmd:crash:reopen:${point}`,
              threadId: THREAD_MAIN,
            } as never)
            .pipe(Effect.exit);
          return Exit.isSuccess(exit);
        }),
      ).pipe(Effect.provide(makeLayer(cDb, true)), Effect.scoped),
    );
    check(`crash.${point}.nodeReopenWrite`, nodeReadOk, "Node reopened and wrote cleanly");
  }

  // 3. Locked DB refusal.
  const lockedDb = NodePath.join(workDir, "locked.sqlite");
  const lockedState = NodePath.join(workDir, "locked-state");
  NodeFS.copyFileSync(baseSeed, lockedDb);
  NodeFS.mkdirSync(lockedState, { recursive: true });
  const blocker = new NodeSqlite.DatabaseSync(lockedDb);
  blocker.exec("BEGIN EXCLUSIVE;");
  try {
    const busyTry = NodeChildProcess.spawnSync(
      rustProbe,
      [
        "dispatch",
        "--db",
        lockedDb,
        "--state-dir",
        lockedState,
        "--clock",
        FIXED_TIME,
        JSON.stringify({
          type: "thread.pin",
          commandId: "cmd:locked:1",
          threadId: THREAD_MAIN,
        }),
      ],
      { encoding: "utf8", timeout: 15_000 },
    );
    const parsed = JSON.parse(busyTry.stdout.trim()) as Record<string, unknown>;
    check(
      "db.lockedRefused",
      parsed.ok === false && parsed.kind === "busy",
      JSON.stringify(parsed),
    );
  } finally {
    blocker.exec("ROLLBACK;");
    blocker.close();
  }

  // 4. Full-disk simulation via PRAGMA max_page_count.
  const fullDb = NodePath.join(workDir, "full.sqlite");
  const fullState = NodePath.join(workDir, "full-state");
  NodeFS.copyFileSync(baseSeed, fullDb);
  NodeFS.mkdirSync(fullState, { recursive: true });
  const pageCheck = new NodeSqlite.DatabaseSync(fullDb, { readOnly: true });
  const pageCount = (pageCheck.prepare("PRAGMA page_count").get() as { page_count: number })
    .page_count;
  pageCheck.close();
  const fullTry = NodeChildProcess.spawnSync(
    rustProbe,
    [
      "dispatch",
      "--db",
      fullDb,
      "--state-dir",
      fullState,
      "--clock",
      FIXED_TIME,
      "--max-pages",
      String(pageCount),
      "-",
    ],
    {
      encoding: "utf8",
      timeout: 15_000,
      input: JSON.stringify({
        type: "thread.metadata.update",
        commandId: "cmd:full:1",
        threadId: THREAD_MAIN,
        title: "X".repeat(200_000),
      }),
    },
  );
  if (fullTry.error) {
    throw fullTry.error;
  }
  const fullParsed = JSON.parse(fullTry.stdout.trim()) as Record<string, unknown>;
  const afterFull = new NodeSqlite.DatabaseSync(fullDb, { readOnly: true });
  const fullEvCount = (
    afterFull
      .prepare("SELECT COUNT(*) AS n FROM orchestration_events WHERE command_id = 'cmd:full:1'")
      .get() as { n: number }
  ).n;
  afterFull.close();
  check(
    "db.fullDiskSimulated",
    fullParsed.ok === false && fullParsed.kind === "full" && fullEvCount === 0,
    `res=${JSON.stringify(fullParsed)} evCount=${fullEvCount}`,
  );

  // 5. Bidirectional round-trip: Rust writes -> Node opens & writes -> Rust opens & writes.
  const rtDb = NodePath.join(workDir, "roundtrip.sqlite");
  const rtState = NodePath.join(workDir, "roundtrip-state");
  NodeFS.copyFileSync(baseSeed, rtDb);
  NodeFS.mkdirSync(rtState, { recursive: true });
  const r1 = JSON.parse(
    NodeChildProcess.execFileSync(
      rustProbe,
      [
        "dispatch",
        "--db",
        rtDb,
        "--state-dir",
        rtState,
        "--clock",
        FIXED_TIME,
        JSON.stringify({
          type: "thread.create",
          commandId: "cmd:rt:rust:1",
          threadId: "thread:rt:from-rust",
          projectId: PROJECT_ID,
          title: "From Rust",
          modelSelection: MODEL_SELECTION,
          runtimeMode: "approval-required",
          interactionMode: "default",
          branch: null,
          worktreePath: null,
          createdBy: "user",
          creationSource: "web",
          createdAt: FIXED_TIME,
        }),
      ],
      { encoding: "utf8" },
    ).trim(),
  ) as Record<string, unknown>;
  const n2 = await Effect.runPromise(
    provideDeterministicTestRuntime(
      Effect.gen(function* () {
        const orchestrator = yield* OrchestratorV2;
        const exit = yield* orchestrator
          .dispatch({
            type: "thread.metadata.update",
            commandId: "cmd:rt:node:2",
            threadId: ThreadId.make("thread:rt:from-rust"),
            title: "Edited by Node",
          } as never)
          .pipe(Effect.exit);
        return Exit.isSuccess(exit);
      }),
    ).pipe(Effect.provide(makeLayer(rtDb, true)), Effect.scoped),
  );
  const r3 = JSON.parse(
    NodeChildProcess.execFileSync(
      rustProbe,
      [
        "dispatch",
        "--db",
        rtDb,
        "--state-dir",
        rtState,
        "--clock",
        FIXED_TIME,
        JSON.stringify({
          type: "thread.pin",
          commandId: "cmd:rt:rust:3",
          threadId: "thread:rt:from-rust",
          orderKey: "z0",
        }),
      ],
      { encoding: "utf8" },
    ).trim(),
  ) as Record<string, unknown>;
  const rtCheck = new NodeSqlite.DatabaseSync(rtDb, { readOnly: true });
  const rtRow = rtCheck
    .prepare(
      "SELECT title, json_extract(payload_json, '$.pinnedAt') AS pinned FROM orchestration_v2_projection_threads WHERE thread_id = 'thread:rt:from-rust'",
    )
    .get() as { title: string; pinned: string | null } | undefined;
  rtCheck.close();
  check(
    "roundtrip.rustNodeRust",
    r1.ok === true &&
      n2 &&
      r3.ok === true &&
      rtRow?.title === "Edited by Node" &&
      rtRow?.pinned === FIXED_TIME,
    JSON.stringify(rtRow),
  );

  console.log(`\nSafety matrix summary: ${passed} passed, ${failed} failed.`);
  return failed === 0;
}

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const idx = args.indexOf(name);
  return idx === -1 ? undefined : args[idx + 1];
};
const mode = getFlag("--mode") ?? "families";
const family = (getFlag("--family") ?? "all") as
  | "organization"
  | "lifecycle"
  | "create_and_modes"
  | "all";
const rustProbe = getFlag("--rust-probe");
const outDir =
  getFlag("--out-dir") ??
  NodePath.join(process.env.OCEAN_TEST_PARENT ?? NodeOS.tmpdir(), "ocean-write-compare");
if (!rustProbe || !NodeFS.existsSync(rustProbe)) {
  throw new Error(`Missing --rust-probe binary: ${rustProbe ?? "<unset>"}`);
}

let ok = true;
if (mode === "families" || mode === "all") {
  ok = (await runFamilyCompare(family, rustProbe, outDir)) && ok;
}
if (mode === "safety" || mode === "all") {
  ok = (await runSafetyMatrix(rustProbe, outDir)) && ok;
}
if (!ok) {
  process.exit(1);
}
