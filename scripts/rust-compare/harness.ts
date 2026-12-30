#!/usr/bin/env node
// Deterministic Node vs Rust comparison harness over apps/server/testkit.
// Usage: node scripts/rust-compare/harness.ts <generate|compare|run> [--out-dir <dir>] [--rust-bin <exe>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-timers, effecttsgo/effect-fn-opportunity -- Standalone CLI harness driving a spawned Rust binary over raw HTTP/WS.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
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
  MessageId,
  NodeId,
  OrchestrationV2ShellStreamItem,
  OrchestrationV2ThreadStreamItem,
  ProjectId,
  ProviderDriverKind,
  ProviderInstanceId,
  RunId,
  ThreadId,
  TurnItemId,
  type OrchestrationV2DomainEvent,
} from "@ocean/contracts";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as PubSub from "effect/PubSub";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { TestClock } from "effect/testing";

import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import { OrchestratorV2 } from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as ProjectStore from "../../apps/server/src/orchestration-v2/ProjectStore.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import * as ThreadManagementService from "../../apps/server/src/orchestration-v2/ThreadManagementService.ts";
import * as ProjectService from "../../apps/server/src/project/ProjectService.ts";
import * as ProjectEnrichmentService from "../../apps/server/src/project/ProjectEnrichmentService.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import * as OrchestrationEventStore from "../../apps/server/src/persistence/OrchestrationEventStore.ts";
import {
  subscribeOrchestrationV2Shell,
  subscribeOrchestrationV2Thread,
} from "../../apps/server/src/ws.ts";
import { guardEnvironment } from "./fake-agents.ts";
import { provideDeterministicTestRuntime } from "../../apps/server/testkit/DeterministicRuntime.ts";
import * as ProviderReplayHarness from "../../apps/server/testkit/ProviderReplayHarness.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const DEFAULT_OUT_DIR = NodePath.join(
  process.env.OCEAN_TEST_PARENT ?? NodeOS.tmpdir(),
  "ocean-rust-compare",
);
function readWireConst(name: string): string {
  const wireNames = NodeFS.readFileSync(
    NodePath.resolve(import.meta.dirname, "../../rust/ocean-server/src/wire_names.rs"),
    "utf8",
  );
  const match = wireNames.match(new RegExp(`pub const ${name}:\\s*&str\\s*=\\s*"([^"]+)"`));
  if (!match?.[1]) {
    throw new Error(`Could not read ${name} from wire_names.rs`);
  }
  return match[1];
}
const DISCOVERY_PATH = readWireConst("DISCOVERY_PATH");
const SESSION_COOKIE_PREFIX = readWireConst("SESSION_COOKIE_PREFIX");
const FIXED_TIME = "2026-06-01T12:00:00.000Z";
const FIXED_AT = DateTime.makeUnsafe(FIXED_TIME);
const DRIVER = ProviderDriverKind.make("acpRegistry");
const INSTANCE = ProviderInstanceId.make("replayFixture");
const MODEL_SELECTION = { instanceId: INSTANCE, model: "fixture-model" };

const PROJECT_ID = ProjectId.make("project:compare:main");
const PARENT_THREAD = ThreadId.make("thread:compare:parent");
const FORK_THREAD = ThreadId.make("thread:compare:fork");
const GRANDCHILD_THREAD = ThreadId.make("thread:compare:grandchild");
const ARCHIVED_THREAD = ThreadId.make("thread:compare:archived");
const SETTLED_THREAD = ThreadId.make("thread:compare:settled");
const PARENT_RUN = RunId.make("run:compare:parent:1");
const PARENT_NODE = NodeId.make("node:compare:parent:1");
const ROLLED_BACK_RUN = RunId.make("run:compare:parent:rb");
const ROLLED_BACK_NODE = NodeId.make("node:compare:parent:rb");
const QUEUED_RUN = RunId.make("run:compare:parent:queued");
const QUEUED_NODE = NodeId.make("node:compare:parent:queued");
const CANCELLED_HELD_RUN = RunId.make("run:compare:parent:cancel_held");
const CANCELLED_HELD_NODE = NodeId.make("node:compare:parent:cancel_held");
const SUP_HIDE_RUN = RunId.make("run:compare:parent:sup_hide");
const SUP_HIDE_NODE = NodeId.make("node:compare:parent:sup_hide");
const SUP_SHOW_RUN = RunId.make("run:compare:parent:sup_show");
const SUP_SHOW_NODE = NodeId.make("node:compare:parent:sup_show");
const FORK_RUN = RunId.make("run:compare:fork:1");
const FORK_NODE = NodeId.make("node:compare:fork:1");
const GRANDCHILD_RUN = RunId.make("run:compare:grandchild:1");
const GRANDCHILD_NODE = NodeId.make("node:compare:grandchild:1");
const ARCHIVED_RUN = RunId.make("run:compare:archived:1");
const ARCHIVED_NODE = NodeId.make("node:compare:archived:1");

/**
 * Every normalisation applied when comparing Node and Rust responses.
 * Anything not listed here is compared literally (including missing vs null).
 */
export const NORMALISATIONS = [
  "olderSettled.before: wall-clock timestamp generated at response time when no TestClock drives the Rust server",
  "idTable expansion: resolve top-level ids[] integer references back to literal IDs before comparing records so interning order does not mask real ID differences",
  "serverTime: omit wall-clock serverTime from config comparison",
] as const;

const THREAD_STREAM_OPTS = {
  requestCompletionMarker: true,
  acceptBoundedSnapshot: true,
  acceptCompactTurnItems: true,
  acceptDedupedBodies: true,
  acceptCompactIds: true,
  acceptCompactItemBodies: true,
} as const;

const encodeShellItem = Schema.encodeSync(Schema.toCodecJson(OrchestrationV2ShellStreamItem));
const encodeThreadItem = Schema.encodeSync(Schema.toCodecJson(OrchestrationV2ThreadStreamItem));

const AFFECTED_TABLES = [
  "projection_projects",
  "orchestration_events",
  "orchestration_v2_projection_threads",
  "orchestration_v2_projection_runs",
  "orchestration_v2_projection_messages",
  "orchestration_v2_projection_turn_items",
  "orchestration_v2_projection_subagents",
] as const;

function baseThreadPayload(
  threadId: ThreadId,
  title: string,
  extra: Record<string, unknown> = {},
): Record<string, unknown> {
  return {
    createdBy: "user",
    creationSource: "web",
    id: threadId,
    projectId: PROJECT_ID,
    title,
    providerInstanceId: INSTANCE,
    modelSelection: MODEL_SELECTION,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: "main",
    worktreePath: null,
    pullRequests: [],
    lineage: {
      parentThreadId: null,
      relationshipToParent: null,
      rootThreadId: threadId,
    },
    forkedFrom: null,
    activeProviderThreadId: null,
    createdAt: FIXED_AT,
    updatedAt: FIXED_AT,
    archivedAt: null,
    settledOverride: null,
    settledAt: null,
    lastVisitedAt: null,
    deletedAt: null,
    ...extra,
  };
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

function dumpDbRows(dbPath: string): Record<string, Array<Record<string, unknown>>> {
  const db = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    const out: Record<string, Array<Record<string, unknown>>> = {};
    for (const table of AFFECTED_TABLES) {
      out[table] = db.prepare(`SELECT * FROM "${table}"`).all() as Array<Record<string, unknown>>;
    }
    return out;
  } finally {
    db.close();
  }
}

function expandIdsInContainer(container: unknown, ids: unknown): void {
  if (!container || typeof container !== "object" || !Array.isArray(ids)) return;
  const expandRecord = (rec: Record<string, unknown>) => {
    for (const [k, v] of Object.entries(rec)) {
      if ((k === "id" || k.endsWith("Id")) && typeof v === "number" && v < ids.length) {
        rec[k] = ids[v];
      } else if (k.endsWith("Ids") && Array.isArray(v)) {
        rec[k] = v.map((entry) =>
          typeof entry === "number" && entry < ids.length ? ids[entry] : entry,
        );
      } else if (k === "item" && v && typeof v === "object" && !Array.isArray(v)) {
        expandRecord(v as Record<string, unknown>);
      }
    }
  };
  for (const val of Object.values(container as Record<string, unknown>)) {
    if (Array.isArray(val)) {
      for (const item of val) {
        if (item && typeof item === "object" && !Array.isArray(item)) {
          expandRecord(item as Record<string, unknown>);
        }
      }
    } else if (val && typeof val === "object") {
      expandRecord(val as Record<string, unknown>);
    }
  }
}

function normaliseSnapshotItem(raw: unknown): unknown {
  const cloned = structuredClone(raw) as Record<string, unknown>;
  if (Array.isArray(cloned.ids)) {
    const ids = cloned.ids;
    delete cloned.ids;
    if (cloned.projection && typeof cloned.projection === "object") {
      expandIdsInContainer(cloned.projection, ids);
    } else if (cloned.snapshot && typeof cloned.snapshot === "object") {
      expandIdsInContainer(cloned.snapshot, ids);
    }
  }
  if (
    cloned.snapshot &&
    typeof cloned.snapshot === "object" &&
    (cloned.snapshot as Record<string, unknown>).olderSettled &&
    typeof (cloned.snapshot as Record<string, unknown>).olderSettled === "object"
  ) {
    const older = (cloned.snapshot as Record<string, unknown>).olderSettled as Record<
      string,
      unknown
    >;
    if ("before" in older) older.before = "<NORMALISED_WALL_CLOCK>";
  }
  return cloned;
}

interface DiffEntry {
  path: string;
  node: unknown;
  rust: unknown;
}

function diffExact(
  nodeVal: unknown,
  rustVal: unknown,
  at: string,
  out: DiffEntry[],
  limit = 40,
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

async function generateDeterministic(outDir: string): Promise<void> {
  NodeFS.rmSync(outDir, { recursive: true, force: true });
  NodeFS.mkdirSync(outDir, { recursive: true });
  const dbPath = NodePath.join(outDir, "deterministic.sqlite");

  const databaseLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const baseRuntime = ProviderReplayHarness.layerWithRegistry(
    { name: "rust-compare-deterministic" },
    ProviderAdapterRegistry.layerFromAdapters([]),
    {
      databaseLayer,
      runEffectWorker: false,
      settings: {
        providerInstances: {
          [INSTANCE]: { driver: DRIVER, enabled: true },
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
  const fullLayer = Layer.mergeAll(
    baseRuntime,
    managementLayer,
    projectStoreLayer,
    stubProjectServiceLayer,
    eventStoreLayer,
    makeNoopProjectEnrichment(),
    databaseLayer,
  );

  const program = Effect.gen(function* () {
    yield* TestClock.setTime(Date.parse(FIXED_TIME));
    const sink = yield* EventSink.EventSinkV2;
    const projectStore = yield* ProjectStore.ProjectStoreV2;
    const orchestrator = yield* OrchestratorV2;
    const projections = yield* ProjectionStore.ProjectionStoreV2;

    // 1. Seed project via OrchestrationEventStore + ProjectStoreV2.apply.
    const eventStore = yield* OrchestrationEventStore.OrchestrationEventStore;
    const projectCreated = yield* eventStore.appendProjectEvent({
      eventId: EventId.make("event:compare:project:created"),
      type: "project.created",
      aggregateKind: "project",
      aggregateId: PROJECT_ID,
      occurredAt: FIXED_TIME as never,
      commandId: CommandId.make("cmd:compare:project:create"),
      causationEventId: null,
      correlationId: null,
      payload: {
        projectId: PROJECT_ID,
        title: "Compare Project",
        workspaceRoot: "/compare-workspace",
        defaultModelSelection: MODEL_SELECTION,
        defaultThreadEnvMode: null,
        scripts: [],
        createdAt: FIXED_TIME as never,
        updatedAt: FIXED_TIME as never,
      },
      metadata: {},
    });
    yield* projectStore.apply(projectCreated);

    const events: OrchestrationV2DomainEvent[] = [
      // Parent thread + completed run + prompt + assistant + subagent (with promptSequence anchor).
      {
        id: EventId.make("event:compare:parent:created"),
        type: "thread.created",
        threadId: PARENT_THREAD,
        occurredAt: FIXED_AT,
        payload: baseThreadPayload(PARENT_THREAD, "Parent compare thread") as never,
      },
      {
        id: EventId.make("event:compare:parent:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: PARENT_RUN,
          threadId: PARENT_THREAD,
          ordinal: 1,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:user"),
          rootNodeId: PARENT_NODE,
          activeAttemptId: null,
          status: "completed",
          requestedAt: FIXED_AT,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:msg:user"),
        type: "message.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        occurredAt: FIXED_AT,
        payload: {
          createdBy: "user",
          creationSource: "web",
          id: MessageId.make("msg:compare:parent:user"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          nodeId: PARENT_NODE,
          role: "user",
          text: "Deterministic parent prompt",
          attachments: [],
          streaming: false,
          createdAt: FIXED_AT,
          updatedAt: FIXED_AT,
        },
      },
      {
        id: EventId.make("event:compare:parent:ti:user"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:user"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          nodeId: PARENT_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "completed",
          title: null,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "user_message",
          createdBy: "user",
          creationSource: "web",
          messageId: MessageId.make("msg:compare:parent:user"),
          inputIntent: "turn_start",
          text: "Deterministic parent prompt",
          attachments: [],
        },
      },
      {
        id: EventId.make("event:compare:parent:ti:cmd"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:cmd"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          nodeId: PARENT_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 2,
          status: "completed",
          title: "Check status",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "command_execution",
          input: "echo ok",
          output: "ok\n",
          exitCode: 0,
        },
      },
      {
        id: EventId.make("event:compare:parent:msg:asst"),
        type: "message.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        occurredAt: FIXED_AT,
        payload: {
          createdBy: "agent",
          creationSource: "provider",
          id: MessageId.make("msg:compare:parent:asst"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          nodeId: PARENT_NODE,
          role: "assistant",
          text: "Deterministic parent reply",
          attachments: [],
          streaming: false,
          createdAt: FIXED_AT,
          updatedAt: FIXED_AT,
        },
      },
      {
        id: EventId.make("event:compare:parent:ti:asst"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:asst"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          nodeId: PARENT_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 3,
          status: "completed",
          title: null,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "assistant_message",
          messageId: MessageId.make("msg:compare:parent:asst"),
          text: "Deterministic parent reply",
          streaming: false,
        },
      },
      // Subagent running (anchor for promptSequence) then updated with empty prompt.
      {
        id: EventId.make("event:compare:parent:sub:start"),
        type: "subagent.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: NodeId.make("sub:compare:1"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          parentNodeId: PARENT_NODE,
          origin: "provider_native",
          createdBy: "agent",
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          providerThreadId: null,
          childThreadId: null,
          nativeTaskRef: null,
          prompt: "Inspect deterministic fixture",
          title: "Fixture inspector",
          model: null,
          status: "running",
          result: null,
          startedAt: FIXED_AT,
          completedAt: null,
          updatedAt: FIXED_AT,
        },
      },
      {
        id: EventId.make("event:compare:parent:sub:update"),
        type: "subagent.updated",
        threadId: PARENT_THREAD,
        runId: PARENT_RUN,
        nodeId: PARENT_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: NodeId.make("sub:compare:1"),
          threadId: PARENT_THREAD,
          runId: PARENT_RUN,
          parentNodeId: PARENT_NODE,
          origin: "provider_native",
          createdBy: "agent",
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          providerThreadId: null,
          childThreadId: null,
          nativeTaskRef: null,
          prompt: "Inspect deterministic fixture",
          title: "Fixture inspector",
          model: null,
          status: "running",
          progress: "halfway",
          result: null,
          startedAt: FIXED_AT,
          completedAt: null,
          updatedAt: FIXED_AT,
        },
      },
      // Rolled-back run (must stay hidden from visibleTurnItems).
      {
        id: EventId.make("event:compare:parent:rb:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: ROLLED_BACK_RUN,
        nodeId: ROLLED_BACK_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: ROLLED_BACK_RUN,
          threadId: PARENT_THREAD,
          ordinal: 2,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:rb"),
          rootNodeId: ROLLED_BACK_NODE,
          activeAttemptId: null,
          status: "rolled_back",
          requestedAt: FIXED_AT,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:rb:ti"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: ROLLED_BACK_RUN,
        nodeId: ROLLED_BACK_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:rb"),
          threadId: PARENT_THREAD,
          runId: ROLLED_BACK_RUN,
          nodeId: ROLLED_BACK_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "completed",
          title: null,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "assistant_message",
          messageId: MessageId.make("msg:compare:parent:rb"),
          text: "Rolled back hidden text",
          streaming: false,
        },
      },
      // Held queued run + unstarted cancelled run with queued_turn messages (must stay hidden).
      {
        id: EventId.make("event:compare:parent:queued:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: QUEUED_RUN,
        nodeId: QUEUED_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: QUEUED_RUN,
          threadId: PARENT_THREAD,
          ordinal: 3,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:queued"),
          rootNodeId: QUEUED_NODE,
          activeAttemptId: null,
          status: "queued",
          requestedAt: FIXED_AT,
          startedAt: null,
          completedAt: null,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:queued:ti"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: QUEUED_RUN,
        nodeId: QUEUED_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:queued"),
          threadId: PARENT_THREAD,
          runId: QUEUED_RUN,
          nodeId: QUEUED_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "pending",
          title: null,
          startedAt: null,
          completedAt: null,
          updatedAt: FIXED_AT,
          type: "user_message",
          createdBy: "user",
          creationSource: "web",
          messageId: MessageId.make("msg:compare:parent:queued"),
          inputIntent: "queued_turn",
          text: "Held queued message",
          attachments: [],
        },
      },
      {
        id: EventId.make("event:compare:parent:cancel_held:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: CANCELLED_HELD_RUN,
        nodeId: CANCELLED_HELD_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: CANCELLED_HELD_RUN,
          threadId: PARENT_THREAD,
          ordinal: 4,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:cancel_held"),
          rootNodeId: CANCELLED_HELD_NODE,
          activeAttemptId: null,
          status: "cancelled",
          requestedAt: FIXED_AT,
          startedAt: null,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:cancel_held:ti"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: CANCELLED_HELD_RUN,
        nodeId: CANCELLED_HELD_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:cancel_held"),
          threadId: PARENT_THREAD,
          runId: CANCELLED_HELD_RUN,
          nodeId: CANCELLED_HELD_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "cancelled",
          title: null,
          startedAt: null,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "user_message",
          createdBy: "user",
          creationSource: "web",
          messageId: MessageId.make("msg:compare:parent:cancel_held"),
          inputIntent: "queued_turn",
          text: "Cancelled unstarted queued message",
          attachments: [],
        },
      },
      // Superseded interrupt WITHOUT request (hidden) vs WITH request (visible).
      {
        id: EventId.make("event:compare:parent:sup_hide:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: SUP_HIDE_RUN,
        nodeId: SUP_HIDE_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: SUP_HIDE_RUN,
          threadId: PARENT_THREAD,
          ordinal: 5,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:sup_hide"),
          rootNodeId: SUP_HIDE_NODE,
          activeAttemptId: null,
          status: "interrupted",
          requestedAt: FIXED_AT,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_hide:att"),
        type: "run-attempt.updated",
        threadId: PARENT_THREAD,
        runId: SUP_HIDE_RUN,
        nodeId: SUP_HIDE_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: "attempt:compare:sup_hide" as never,
          runId: SUP_HIDE_RUN,
          attemptOrdinal: 1,
          rootNodeId: SUP_HIDE_NODE,
          providerInstanceId: INSTANCE,
          providerThreadId: "pt:compare:sup_hide" as never,
          providerTurnId: null,
          reason: "steering_restart",
          status: "superseded",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_hide:ti"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: SUP_HIDE_RUN,
        nodeId: SUP_HIDE_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:sup_hide"),
          threadId: PARENT_THREAD,
          runId: SUP_HIDE_RUN,
          nodeId: SUP_HIDE_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "interrupted",
          title: "Superseded without request",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "run_interrupt_result",
          message: "Superseded without request",
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_show:run"),
        type: "run.created",
        threadId: PARENT_THREAD,
        runId: SUP_SHOW_RUN,
        nodeId: SUP_SHOW_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: SUP_SHOW_RUN,
          threadId: PARENT_THREAD,
          ordinal: 6,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:parent:sup_show"),
          rootNodeId: SUP_SHOW_NODE,
          activeAttemptId: null,
          status: "interrupted",
          requestedAt: FIXED_AT,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_show:att"),
        type: "run-attempt.updated",
        threadId: PARENT_THREAD,
        runId: SUP_SHOW_RUN,
        nodeId: SUP_SHOW_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: "attempt:compare:sup_show" as never,
          runId: SUP_SHOW_RUN,
          attemptOrdinal: 1,
          rootNodeId: SUP_SHOW_NODE,
          providerInstanceId: INSTANCE,
          providerThreadId: "pt:compare:sup_show" as never,
          providerTurnId: null,
          reason: "steering_restart",
          status: "superseded",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_show:req"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: SUP_SHOW_RUN,
        nodeId: SUP_SHOW_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:sup_show:req"),
          threadId: PARENT_THREAD,
          runId: SUP_SHOW_RUN,
          nodeId: SUP_SHOW_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          status: "completed",
          title: "Stop requested",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "run_interrupt_request",
          message: "Stop requested",
        },
      },
      {
        id: EventId.make("event:compare:parent:sup_show:res"),
        type: "turn-item.updated",
        threadId: PARENT_THREAD,
        runId: SUP_SHOW_RUN,
        nodeId: SUP_SHOW_NODE,
        occurredAt: FIXED_AT,
        payload: {
          id: TurnItemId.make("ti:compare:parent:sup_show:res"),
          threadId: PARENT_THREAD,
          runId: SUP_SHOW_RUN,
          nodeId: SUP_SHOW_NODE,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 2,
          status: "interrupted",
          title: "Superseded with request",
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          updatedAt: FIXED_AT,
          type: "run_interrupt_result",
          message: "Superseded with request",
        },
      },
      // Older settled thread for getOlderSettledThreads.
      {
        id: EventId.make("event:compare:settled:created"),
        type: "thread.created",
        threadId: SETTLED_THREAD,
        occurredAt: FIXED_AT,
        payload: baseThreadPayload(SETTLED_THREAD, "Older settled compare thread", {
          settledOverride: "settled",
          settledAt: DateTime.makeUnsafe("2026-01-15T00:00:00.000Z"),
        }) as never,
      },
      // Archived thread + run.
      {
        id: EventId.make("event:compare:archived:created"),
        type: "thread.created",
        threadId: ARCHIVED_THREAD,
        occurredAt: FIXED_AT,
        payload: baseThreadPayload(ARCHIVED_THREAD, "Archived compare thread") as never,
      },
      {
        id: EventId.make("event:compare:archived:run"),
        type: "run.created",
        threadId: ARCHIVED_THREAD,
        runId: ARCHIVED_RUN,
        nodeId: ARCHIVED_NODE,
        driver: DRIVER,
        providerInstanceId: INSTANCE,
        occurredAt: FIXED_AT,
        payload: {
          id: ARCHIVED_RUN,
          threadId: ARCHIVED_THREAD,
          ordinal: 1,
          providerInstanceId: INSTANCE,
          modelSelection: MODEL_SELECTION,
          providerThreadId: null,
          userMessageId: MessageId.make("msg:compare:archived:user"),
          rootNodeId: ARCHIVED_NODE,
          activeAttemptId: null,
          status: "completed",
          requestedAt: FIXED_AT,
          startedAt: FIXED_AT,
          completedAt: FIXED_AT,
          checkpointId: null,
          contextHandoffId: null,
        },
      },
    ];

    yield* sink.write({ events });

    // Archive via real OrchestratorV2 command.
    yield* orchestrator.dispatch({
      type: "thread.archive",
      commandId: CommandId.make("cmd:compare:archive"),
      threadId: ARCHIVED_THREAD,
    });

    // Fork parent thread run 1 via real OrchestratorV2 command (creates inherited items!).
    yield* orchestrator.dispatch({
      type: "thread.fork",
      createdBy: "user",
      creationSource: "web",
      commandId: CommandId.make("cmd:compare:fork"),
      sourceThreadId: PARENT_THREAD,
      targetThreadId: FORK_THREAD,
      sourcePoint: { type: "run", runId: PARENT_RUN },
      title: "Forked compare thread",
      createdAt: FIXED_AT,
    });

    // Add one local message to the fork so it has inherited + synthetic + local items.
    yield* sink.write({
      events: [
        {
          id: EventId.make("event:compare:fork:run"),
          type: "run.created",
          threadId: FORK_THREAD,
          runId: FORK_RUN,
          nodeId: FORK_NODE,
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          occurredAt: FIXED_AT,
          payload: {
            id: FORK_RUN,
            threadId: FORK_THREAD,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: MessageId.make("msg:compare:fork:user"),
            rootNodeId: FORK_NODE,
            activeAttemptId: null,
            status: "completed",
            requestedAt: FIXED_AT,
            startedAt: FIXED_AT,
            completedAt: FIXED_AT,
            checkpointId: null,
            contextHandoffId: null,
          },
        },
        {
          id: EventId.make("event:compare:fork:msg:user"),
          type: "message.updated",
          threadId: FORK_THREAD,
          runId: FORK_RUN,
          nodeId: FORK_NODE,
          occurredAt: FIXED_AT,
          payload: {
            createdBy: "user",
            creationSource: "web",
            id: MessageId.make("msg:compare:fork:user"),
            threadId: FORK_THREAD,
            runId: FORK_RUN,
            nodeId: FORK_NODE,
            role: "user",
            text: "Follow-up inside fork",
            attachments: [],
            streaming: false,
            createdAt: FIXED_AT,
            updatedAt: FIXED_AT,
          },
        },
        {
          id: EventId.make("event:compare:fork:ti:user"),
          type: "turn-item.updated",
          threadId: FORK_THREAD,
          runId: FORK_RUN,
          nodeId: FORK_NODE,
          occurredAt: FIXED_AT,
          payload: {
            id: TurnItemId.make("ti:compare:fork:user"),
            threadId: FORK_THREAD,
            runId: FORK_RUN,
            nodeId: FORK_NODE,
            providerThreadId: null,
            providerTurnId: null,
            nativeItemRef: null,
            parentItemId: null,
            ordinal: 1,
            status: "completed",
            title: null,
            startedAt: FIXED_AT,
            completedAt: FIXED_AT,
            updatedAt: FIXED_AT,
            type: "user_message",
            createdBy: "user",
            creationSource: "web",
            messageId: MessageId.make("msg:compare:fork:user"),
            inputIntent: "turn_start",
            text: "Follow-up inside fork",
            attachments: [],
          },
        },
      ],
    });

    // Multi-hop fork: grandchild forked from fork (fork of a fork!).
    yield* orchestrator.dispatch({
      type: "thread.fork",
      createdBy: "user",
      creationSource: "web",
      commandId: CommandId.make("cmd:compare:grandchild"),
      sourceThreadId: FORK_THREAD,
      targetThreadId: GRANDCHILD_THREAD,
      sourcePoint: { type: "run", runId: FORK_RUN },
      title: "Grandchild fork thread",
      createdAt: FIXED_AT,
    });
    yield* sink.write({
      events: [
        {
          id: EventId.make("event:compare:grandchild:run"),
          type: "run.created",
          threadId: GRANDCHILD_THREAD,
          runId: GRANDCHILD_RUN,
          nodeId: GRANDCHILD_NODE,
          driver: DRIVER,
          providerInstanceId: INSTANCE,
          occurredAt: FIXED_AT,
          payload: {
            id: GRANDCHILD_RUN,
            threadId: GRANDCHILD_THREAD,
            ordinal: 1,
            providerInstanceId: INSTANCE,
            modelSelection: MODEL_SELECTION,
            providerThreadId: null,
            userMessageId: MessageId.make("msg:compare:grandchild:user"),
            rootNodeId: GRANDCHILD_NODE,
            activeAttemptId: null,
            status: "completed",
            requestedAt: FIXED_AT,
            startedAt: FIXED_AT,
            completedAt: FIXED_AT,
            checkpointId: null,
            contextHandoffId: null,
          },
        },
        {
          id: EventId.make("event:compare:grandchild:msg:user"),
          type: "message.updated",
          threadId: GRANDCHILD_THREAD,
          runId: GRANDCHILD_RUN,
          nodeId: GRANDCHILD_NODE,
          occurredAt: FIXED_AT,
          payload: {
            createdBy: "user",
            creationSource: "web",
            id: MessageId.make("msg:compare:grandchild:user"),
            threadId: GRANDCHILD_THREAD,
            runId: GRANDCHILD_RUN,
            nodeId: GRANDCHILD_NODE,
            role: "user",
            text: "Follow-up inside grandchild fork",
            attachments: [],
            streaming: false,
            createdAt: FIXED_AT,
            updatedAt: FIXED_AT,
          },
        },
        {
          id: EventId.make("event:compare:grandchild:ti:user"),
          type: "turn-item.updated",
          threadId: GRANDCHILD_THREAD,
          runId: GRANDCHILD_RUN,
          nodeId: GRANDCHILD_NODE,
          occurredAt: FIXED_AT,
          payload: {
            id: TurnItemId.make("ti:compare:grandchild:user"),
            threadId: GRANDCHILD_THREAD,
            runId: GRANDCHILD_RUN,
            nodeId: GRANDCHILD_NODE,
            providerThreadId: null,
            providerTurnId: null,
            nativeItemRef: null,
            parentItemId: null,
            ordinal: 1,
            status: "completed",
            title: null,
            startedAt: FIXED_AT,
            completedAt: FIXED_AT,
            updatedAt: FIXED_AT,
            type: "user_message",
            createdBy: "user",
            creationSource: "web",
            messageId: MessageId.make("msg:compare:grandchild:user"),
            inputIntent: "turn_start",
            text: "Follow-up inside grandchild fork",
            attachments: [],
          },
        },
      ],
    });

    // Capture Node's own wire outputs on the finished database.
    const isSync = (item: unknown) =>
      Boolean(
        item &&
        typeof item === "object" &&
        (item as { readonly kind?: string }).kind === "synchronized",
      );
    const shellItems = yield* (yield* subscribeOrchestrationV2Shell({
      requestCompletionMarker: true,
      omitIdleSubagents: true,
    })).pipe(Stream.takeUntil(isSync), Stream.runCollect);

    const archivedRaw = yield* Effect.flatten(
      projections.readShellSnapshot({ location: "archive" }),
    );
    const archivedSnapshot = {
      schemaVersion: archivedRaw.schemaVersion,
      snapshotSequence: archivedRaw.snapshotSequence,
      projects:
        (shellItems[0] as { readonly snapshot?: { readonly projects?: unknown } } | undefined)
          ?.snapshot?.projects ?? [],
      threads: archivedRaw.archivedThreads,
    };

    const threadIds = [PARENT_THREAD, FORK_THREAD, GRANDCHILD_THREAD, ARCHIVED_THREAD];
    const threadSnapshots: Record<string, unknown> = {};
    const replayEvents: Record<string, unknown[]> = {};
    const replayAfterSequence: Record<string, number> = {};
    for (const threadId of threadIds) {
      const items = yield* (yield* subscribeOrchestrationV2Thread({
        threadId,
        ...THREAD_STREAM_OPTS,
      })).pipe(Stream.takeUntil(isSync), Stream.runCollect);
      threadSnapshots[threadId] = Array.from(items, (item) => encodeThreadItem(item));

      const stored = Array.from(
        yield* eventStore
          .readAgentEvents({
            threadId,
            afterSequence: 0,
            limit: 1,
          })
          .pipe(Stream.runCollect),
      );
      const afterSeq = stored[0]?.sequence ?? 0;
      replayAfterSequence[threadId] = afterSeq;

      const replayed = yield* (yield* subscribeOrchestrationV2Thread({
        threadId,
        afterSequence: afterSeq,
        requestCompletionMarker: true,
        acceptCompactItemBodies: true,
      })).pipe(Stream.takeUntil(isSync), Stream.runCollect);
      replayEvents[threadId] = Array.from(replayed, (item) => encodeThreadItem(item));
    }

    return {
      shellItems: Array.from(shellItems, (item) => encodeShellItem(item)),
      archivedSnapshot,
      threadSnapshots,
      replayAfterSequence,
      replayEvents,
    };
  });

  const result = await Effect.runPromise(
    provideDeterministicTestRuntime(program).pipe(Effect.provide(fullLayer), Effect.scoped),
  );

  const dbRows = dumpDbRows(dbPath);
  const bundle = {
    fixedTime: FIXED_TIME,
    normalisations: NORMALISATIONS,
    threads: {
      parent: PARENT_THREAD,
      fork: FORK_THREAD,
      grandchild: GRANDCHILD_THREAD,
      archived: ARCHIVED_THREAD,
      settled: SETTLED_THREAD,
    },
    dbPath,
    node: result,
    dbRowCounts: Object.fromEntries(
      Object.entries(dbRows).map(([table, rows]) => [table, rows.length]),
    ),
    dbRows,
  };
  const outPath = NodePath.join(outDir, "node-expected.json");
  NodeFS.writeFileSync(outPath, JSON.stringify(bundle, null, 2));
  console.log(`Generated deterministic fixture: ${dbPath}`);
  console.log(`Captured Node outputs: ${outPath}`);
  console.log("DB row counts:", bundle.dbRowCounts);
}

async function postJson(
  url: string,
  body: unknown,
): Promise<{ status: number; headers: NodeHttp.IncomingHttpHeaders; body: string }> {
  const payload = JSON.stringify(body);
  return new Promise((resolve, reject) => {
    const req = NodeHttp.request(
      url,
      {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": Buffer.byteLength(payload),
        },
      },
      (res) => {
        let text = "";
        res.on("data", (c) => (text += c));
        res.on("end", () =>
          resolve({ status: res.statusCode ?? 0, headers: res.headers, body: text }),
        );
      },
    );
    req.on("error", reject);
    req.write(payload);
    req.end();
  });
}

async function waitForHttp(url: string, timeoutMs = 15000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      await new Promise<void>((resolve, reject) => {
        const req = NodeHttp.get(url, (res) => {
          res.resume();
          if (res.statusCode === 200) resolve();
          else reject(new Error(`status ${res.statusCode}`));
        });
        req.on("error", reject);
      });
      return;
    } catch {
      await new Promise((r) => setTimeout(r, 50));
    }
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function compareAgainstRust(outDir: string, rustBin: string): Promise<void> {
  const expectedPath = NodePath.join(outDir, "node-expected.json");
  if (!NodeFS.existsSync(expectedPath)) {
    throw new Error(`NOT COMPARED: missing ${expectedPath}. Run 'generate' first.`);
  }
  const expected = JSON.parse(NodeFS.readFileSync(expectedPath, "utf8"));
  if (!NodeFS.existsSync(expected.dbPath)) {
    throw new Error(`NOT COMPARED: missing deterministic database ${expected.dbPath}.`);
  }
  if (!NodeFS.existsSync(rustBin)) {
    throw new Error(`NOT COMPARED: missing Rust binary ${rustBin}.`);
  }

  const rustDb = NodePath.join(outDir, "rust-copy.sqlite");
  const authFile = NodePath.join(outDir, "rust-auth.json");
  const webDir = NodePath.join(outDir, "empty-web");
  NodeFS.rmSync(rustDb, { force: true });
  NodeFS.rmSync(`${rustDb}-wal`, { force: true });
  NodeFS.rmSync(`${rustDb}-shm`, { force: true });
  NodeFS.rmSync(authFile, { force: true });
  NodeFS.mkdirSync(webDir, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(webDir, "index.html"), "<!doctype html><div id=root></div>");
  NodeFS.copyFileSync(expected.dbPath, rustDb);
  // The Rust server writes only to a private folder of its own, outside the input.
  const rustState = NodePath.join(NodePath.dirname(outDir), `rust-state-${process.pid}`);
  NodeFS.rmSync(rustState, { recursive: true, force: true });

  const port = 4855;
  const pairingToken = "COMPARETOKEN12";
  const server = NodeChildProcess.spawn(
    rustBin,
    [
      "--web-dir",
      webDir,
      "--db",
      rustDb,
      "--state-dir",
      rustState,
      "--auth-file",
      authFile,
      "--environment-id",
      "env-compare",
      "--label",
      "Compare",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--pairing-token",
      pairingToken,
      "--poll-ms",
      "50",
    ],
    { stdio: ["ignore", "pipe", "pipe"], env: guardEnvironment(outDir, { ...process.env }) },
  );
  const pid = server.pid;
  let stderr = "";
  server.stderr.on("data", (d) => (stderr += d.toString("utf8")));

  try {
    await waitForHttp(`http://127.0.0.1:${port}${DISCOVERY_PATH}`);
    const login = await postJson(`http://127.0.0.1:${port}/api/auth/browser-session`, {
      credential: pairingToken,
    });
    if (login.status !== 200)
      throw new Error(`Auth exchange failed: ${login.status} ${login.body}`);
    const setCookie = login.headers["set-cookie"]?.[0];
    if (!setCookie) throw new Error("Missing Set-Cookie from Rust auth exchange");
    const cookiePair = setCookie.split(";")[0]!;

    const ws = new WebSocket(`ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&ackWindow=4`, {
      headers: { Cookie: cookiePair },
    } as never);
    await new Promise<void>((resolve, reject) => {
      ws.addEventListener("open", () => resolve());
      ws.addEventListener("error", (ev) => reject(new Error(`WS error: ${String(ev)}`)));
    });

    const received = new Map<number, Array<Record<string, unknown>>>();
    ws.addEventListener("message", (ev) => {
      const parsed = JSON.parse(String(ev.data)) as Record<string, unknown>;
      const reqId = parsed.requestId;
      if (typeof reqId === "number") {
        const list = received.get(reqId) ?? [];
        list.push(parsed);
        received.set(reqId, list);
      }
    });

    const sendReq = (id: number, tag: string, payload: unknown) => {
      ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    };
    const sendAck = (id: number) => {
      ws.send(JSON.stringify({ _tag: "Ack", requestId: id }));
    };
    const collectStreamUntilSync = async (id: number): Promise<unknown[]> => {
      const items: unknown[] = [];
      let seenFrames = 0;
      const deadline = Date.now() + 5000;
      while (Date.now() < deadline) {
        const list = received.get(id) ?? [];
        while (seenFrames < list.length) {
          const msg = list[seenFrames]!;
          seenFrames += 1;
          if (msg._tag === "Chunk" && Array.isArray(msg.values)) {
            for (const value of msg.values) items.push(value);
            sendAck(id);
            const hasSync = items.some(
              (v) =>
                v &&
                typeof v === "object" &&
                ((v as Record<string, unknown>).kind === "synchronized" ||
                  (v as Record<string, unknown>).type === "synchronized"),
            );
            if (hasSync) return items;
          } else if (msg._tag === "Exit") {
            return items;
          }
        }
        await new Promise((r) => setTimeout(r, 20));
      }
      throw new Error(`Timed out waiting for synchronized marker on request ${id}`);
    };
    const waitFor = async (id: number) => {
      const deadline = Date.now() + 5000;
      while (Date.now() < deadline) {
        const list = received.get(id);
        if (list && list.length > 0) return list;
        await new Promise((r) => setTimeout(r, 20));
      }
      throw new Error(`Timed out waiting for response to request ${id}`);
    };

    sendReq(0, "orchestration.subscribeShell", {
      requestCompletionMarker: true,
      omitIdleSubagents: true,
    });
    sendReq(1, "orchestration.subscribeThread", {
      threadId: expected.threads.parent,
      ...THREAD_STREAM_OPTS,
    });
    sendReq(2, "orchestration.subscribeThread", {
      threadId: expected.threads.fork,
      ...THREAD_STREAM_OPTS,
    });
    sendReq(3, "orchestration.subscribeThread", {
      threadId: expected.threads.archived,
      ...THREAD_STREAM_OPTS,
    });
    sendReq(4, "orchestration.getArchivedShellSnapshot", {});
    sendReq(5, "orchestration.subscribeThread", {
      threadId: expected.threads.parent,
      afterSequence: expected.node.replayAfterSequence[expected.threads.parent],
      requestCompletionMarker: true,
      acceptCompactItemBodies: true,
    });
    sendReq(6, "orchestration.subscribeThread", {
      threadId: expected.threads.fork,
      afterSequence: expected.node.replayAfterSequence[expected.threads.fork],
      requestCompletionMarker: true,
      acceptCompactItemBodies: true,
    });
    sendReq(7, "orchestration.subscribeThread", {
      threadId: expected.threads.archived,
      afterSequence: expected.node.replayAfterSequence[expected.threads.archived],
      requestCompletionMarker: true,
      acceptCompactItemBodies: true,
    });
    sendReq(8, "orchestration.subscribeThread", {
      threadId: expected.threads.grandchild,
      ...THREAD_STREAM_OPTS,
    });
    sendReq(9, "orchestration.subscribeThread", {
      threadId: expected.threads.grandchild,
      afterSequence: expected.node.replayAfterSequence[expected.threads.grandchild],
      requestCompletionMarker: true,
      acceptCompactItemBodies: true,
    });
    sendReq(10, "orchestration.getOlderSettledThreads", {
      before: { settledAt: "2026-06-01T00:00:00.000Z" },
      limit: 10,
    });
    sendReq(11, "orchestration.getTurnItem", {
      threadId: expected.threads.parent,
      itemId: "ti:compare:parent:cmd",
    });
    sendReq(12, "orchestration.searchThreads", {
      query: "grandchild fork",
      limit: 10,
    });

    const rustShell = await collectStreamUntilSync(0);
    const rustParent = await collectStreamUntilSync(1);
    const rustFork = await collectStreamUntilSync(2);
    const rustArchived = await collectStreamUntilSync(3);
    const rustArchivedShell = (await waitFor(4))[0]!;
    const rustReplayParent = await collectStreamUntilSync(5);
    const rustReplayFork = await collectStreamUntilSync(6);
    const rustReplayArchived = await collectStreamUntilSync(7);
    const rustGrandchild = await collectStreamUntilSync(8);
    const rustReplayGrandchild = await collectStreamUntilSync(9);
    const rustOlderSettled = (await waitFor(10))[0]!;
    const rustTurnItem = (await waitFor(11))[0]!;
    const rustSearchThreads = (await waitFor(12))[0]!;

    ws.close();

    console.log("Normalisations applied:");
    for (const item of NORMALISATIONS) console.log(`  - ${item}`);

    const checks: Array<{ name: string; diffs: DiffEntry[] }> = [];
    const check = (name: string, n: unknown, r: unknown) => {
      const diffs: DiffEntry[] = [];
      diffExact(n, r, name, diffs);
      checks.push({ name, diffs });
    };

    // Compare DB was never modified by Rust.
    const rustDbRowsAfter = dumpDbRows(rustDb);
    check("dbRows.unchangedByRust", expected.dbRows, rustDbRowsAfter);

    // Compare shell active + archived thread IDs, projects, and full thread records.
    const nodeShellSnap = normaliseSnapshotItem(expected.node.shellItems[0]) as Record<string, any>;
    const rustShellSnap = normaliseSnapshotItem(rustShell[0]) as Record<string, any>;
    check(
      "shell.activeThreadIds",
      (nodeShellSnap.snapshot.threads as Array<{ id: string }>).map((t) => t.id).sort(),
      (rustShellSnap.snapshot.threads as Array<{ id: string }>).map((t) => t.id).sort(),
    );
    check("shell.projects", nodeShellSnap.snapshot.projects, rustShellSnap.snapshot.projects);
    check("shell.activeThreads", nodeShellSnap.snapshot.threads, rustShellSnap.snapshot.threads);
    check(
      "shell.archivedThreads",
      nodeShellSnap.snapshot.archivedThreads,
      rustShellSnap.snapshot.archivedThreads,
    );
    check(
      "archivedShell.exit",
      {
        threads: (expected.node.archivedSnapshot.threads as Array<{ id: string }>)
          .map((t) => t.id)
          .sort(),
      },
      rustArchivedShell._tag === "Exit" && (rustArchivedShell.exit as any)?._tag === "Success"
        ? {
            threads: ((rustArchivedShell.exit as any).value.threads as Array<{ id: string }>)
              .map((t) => t.id)
              .sort(),
          }
        : rustArchivedShell,
    );

    // Compare thread snapshots (including fork inheritance visibility!) and replay events.
    for (const [label, nodeArr, rustArr, nodeReplay, rustReplay] of [
      [
        "thread.parent",
        expected.node.threadSnapshots[expected.threads.parent],
        rustParent,
        expected.node.replayEvents[expected.threads.parent],
        rustReplayParent,
      ],
      [
        "thread.fork",
        expected.node.threadSnapshots[expected.threads.fork],
        rustFork,
        expected.node.replayEvents[expected.threads.fork],
        rustReplayFork,
      ],
      [
        "thread.grandchild",
        expected.node.threadSnapshots[expected.threads.grandchild],
        rustGrandchild,
        expected.node.replayEvents[expected.threads.grandchild],
        rustReplayGrandchild,
      ],
      [
        "thread.archived",
        expected.node.threadSnapshots[expected.threads.archived],
        rustArchived,
        expected.node.replayEvents[expected.threads.archived],
        rustReplayArchived,
      ],
    ] as const) {
      const nSnap = normaliseSnapshotItem(nodeArr[0]) as Record<string, any>;
      const rSnap = normaliseSnapshotItem(rustArr[0]) as Record<string, any>;
      check(`${label}.thread`, nSnap.projection.thread, rSnap.projection.thread);
      check(
        `${label}.visibleTurnItems`,
        nSnap.projection.visibleTurnItems,
        rSnap.projection.visibleTurnItems,
      );
      check(`${label}.messages`, nSnap.projection.messages, rSnap.projection.messages);
      check(`${label}.subagents`, nSnap.projection.subagents, rSnap.projection.subagents);
      check(`${label}.runs`, nSnap.projection.runs, rSnap.projection.runs);
      check(`${label}.replayEvents`, nodeReplay, rustReplay);
    }

    check(
      "read.olderSettled",
      { ids: [expected.threads.settled] },
      {
        ids: (((rustOlderSettled.exit as any)?.value?.threads ?? []) as Array<{ id: string }>).map(
          (t) => t.id,
        ),
      },
    );
    check(
      "read.getTurnItem",
      "ti:compare:parent:cmd",
      (rustTurnItem.exit as any)?.value?.id ?? null,
    );
    check(
      "read.searchThreads",
      expected.threads.grandchild,
      ((rustSearchThreads.exit as any)?.value?.matches?.[0]?.threadId ?? null) as string | null,
    );

    let failed = 0;
    for (const c of checks) {
      if (c.diffs.length === 0) {
        console.log(`PASS ${c.name}`);
      } else {
        failed += 1;
        console.log(`FAIL ${c.name} (${c.diffs.length} diff(s)):`);
        for (const d of c.diffs.slice(0, 12)) {
          console.log(
            `  ${d.path}\n    node: ${JSON.stringify(d.node)}\n    rust: ${JSON.stringify(d.rust)}`,
          );
        }
      }
    }
    if (failed > 0) {
      console.error(`Comparison failed: ${failed}/${checks.length} checks had differences.`);
      process.exitCode = 1;
    } else {
      console.log(`Comparison passed: ${checks.length}/${checks.length} checks equal.`);
    }
  } finally {
    try {
      process.kill(pid!, "SIGTERM");
    } catch {}
    await new Promise((r) => setTimeout(r, 300));
    if (stderr.includes("panicked")) {
      console.error("Rust stderr contained panic:\n", stderr);
      process.exitCode = 1;
    }
  }
}

async function generateLarge(outDir: string, threadCount = 320, longItems = 20_000): Promise<void> {
  NodeFS.rmSync(outDir, { recursive: true, force: true });
  NodeFS.mkdirSync(outDir, { recursive: true });
  const dbPath = NodePath.join(outDir, "large.sqlite");

  // Initialize exact Node schema via SqlitePersistence migrations first.
  const databaseLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  await Effect.runPromise(Effect.void.pipe(Effect.provide(databaseLayer), Effect.scoped));

  const db = new NodeSqlite.DatabaseSync(dbPath);
  try {
    db.exec("PRAGMA journal_mode = WAL; PRAGMA synchronous = OFF; BEGIN IMMEDIATE;");
    const projInsert = db.prepare(
      `INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
       VALUES (?, ?, ?, '[]', ?, ?)`,
    );
    projInsert.run(
      PROJECT_ID,
      "Large Benchmark Project",
      "/bench-workspace",
      FIXED_TIME,
      FIXED_TIME,
    );

    const insertThread = db.prepare(
      `INSERT INTO orchestration_v2_projection_threads
       (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json, provider_instance_id)
       VALUES (?, ?, ?, 'acpRegistry', 'full-access', 'default', ?, ?, ?, ?)`,
    );
    const insertRun = db.prepare(
      `INSERT INTO orchestration_v2_projection_runs
       (run_id, thread_id, ordinal, provider, status, requested_at, completed_at, payload_json, provider_instance_id)
       VALUES (?, ?, ?, 'acpRegistry', 'completed', ?, ?, ?, ?)`,
    );
    const insertMsg = db.prepare(
      `INSERT INTO orchestration_v2_projection_messages
       (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
       VALUES (?, ?, ?, 0, ?, ?, ?)`,
    );
    const insertItem = db.prepare(
      `INSERT INTO orchestration_v2_projection_turn_items
       (turn_item_id, thread_id, run_id, ordinal, type, status, updated_at, payload_json)
       VALUES (?, ?, ?, ?, ?, 'completed', ?, ?)`,
    );
    const insertEvent = db.prepare(
      `INSERT INTO orchestration_events
       (sequence, event_id, application_event_version, aggregate_kind, stream_id, stream_version, event_type, occurred_at, actor_kind, payload_json, metadata_json)
       VALUES (?, ?, 2, 'thread', ?, 1, 'turn-item.updated', ?, 'server', ?, '{}')`,
    );

    let seq = 1;
    for (let t = 0; t < threadCount; t++) {
      const tid = t === 0 ? "thread:large:long" : `thread:large:${String(t).padStart(3, "0")}`;
      const title = t === 0 ? "Long 20k-item thread" : `Benchmark thread ${t}`;
      const ts = new Date(Date.parse(FIXED_TIME) - (threadCount - t) * 1000).toISOString();
      const payload = {
        createdBy: "user",
        creationSource: "web",
        id: tid,
        projectId: PROJECT_ID,
        title,
        providerInstanceId: INSTANCE,
        modelSelection: MODEL_SELECTION,
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: "main",
        worktreePath: null,
        pullRequests: [],
        lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: tid },
        forkedFrom: null,
        activeProviderThreadId: null,
        createdAt: ts,
        updatedAt: ts,
        archivedAt: null,
        settledOverride: null,
        settledAt: null,
        lastVisitedAt: null,
        deletedAt: null,
      };
      insertThread.run(tid, PROJECT_ID, title, ts, ts, JSON.stringify(payload), INSTANCE);

      const rid = `run:${tid}:1`;
      const runPayload = {
        id: rid,
        threadId: tid,
        ordinal: 1,
        providerInstanceId: INSTANCE,
        modelSelection: MODEL_SELECTION,
        providerThreadId: null,
        userMessageId: `msg:${tid}:1`,
        rootNodeId: `node:${tid}:1`,
        activeAttemptId: null,
        status: "completed",
        requestedAt: ts,
        startedAt: ts,
        completedAt: ts,
        checkpointId: null,
        contextHandoffId: null,
      };
      insertRun.run(rid, tid, 1, ts, ts, JSON.stringify(runPayload), INSTANCE);

      const itemCount = t === 0 ? longItems : 4;
      for (let i = 1; i <= itemCount; i++) {
        const isUser = i % 2 === 1;
        const itemId = `ti:${tid}:${i}`;
        const msgId = `msg:${tid}:${i}`;
        const ord = 1_000_000 + i;
        const text = `Item ${i} in ${title} — searchable payload sample`;
        if (i <= 200 || t > 0 || i > itemCount - 50) {
          insertMsg.run(
            msgId,
            tid,
            isUser ? "user" : "assistant",
            ts,
            ts,
            JSON.stringify({
              createdBy: isUser ? "user" : "agent",
              creationSource: isUser ? "web" : "provider",
              id: msgId,
              threadId: tid,
              runId: rid,
              nodeId: `node:${tid}:1`,
              role: isUser ? "user" : "assistant",
              text,
              attachments: [],
              streaming: false,
              createdAt: ts,
              updatedAt: ts,
            }),
          );
        }
        const itemPayload = isUser
          ? {
              id: itemId,
              threadId: tid,
              runId: rid,
              nodeId: `node:${tid}:1`,
              providerThreadId: null,
              providerTurnId: null,
              nativeItemRef: null,
              parentItemId: null,
              ordinal: ord,
              status: "completed",
              title: null,
              startedAt: ts,
              completedAt: ts,
              updatedAt: ts,
              type: "user_message",
              createdBy: "user",
              creationSource: "web",
              messageId: msgId,
              inputIntent: "turn_start",
              text,
              attachments: [],
            }
          : {
              id: itemId,
              threadId: tid,
              runId: rid,
              nodeId: `node:${tid}:1`,
              providerThreadId: null,
              providerTurnId: null,
              nativeItemRef: null,
              parentItemId: null,
              ordinal: ord,
              status: "completed",
              title: null,
              startedAt: ts,
              completedAt: ts,
              updatedAt: ts,
              type: "assistant_message",
              messageId: msgId,
              text,
              streaming: false,
            };
        insertItem.run(
          itemId,
          tid,
          rid,
          ord,
          isUser ? "user_message" : "assistant_message",
          ts,
          JSON.stringify(itemPayload),
        );
        if (i === itemCount) {
          insertEvent.run(seq, `ev:${tid}:last`, tid, ts, JSON.stringify(itemPayload));
          seq += 1;
        }
      }
    }
    db.prepare(
      "UPDATE orchestration_v2_projection_metadata SET last_sequence = ?, updated_at = ? WHERE projection_name = 'thread-projections'",
    ).run(seq - 1, FIXED_TIME);
    db.exec("COMMIT;");
    db.exec("PRAGMA wal_checkpoint(TRUNCATE);");
    const size = NodeFS.statSync(dbPath).size;
    console.log(
      `Generated large DB: ${dbPath} (${threadCount} threads, long thread ${longItems} items, ${size} bytes)`,
    );
  } finally {
    db.close();
  }
}

async function compareLargeAgainstRust(outDir: string, rustBin: string): Promise<void> {
  const largeDb = NodePath.join(outDir, "large.sqlite");
  if (!NodeFS.existsSync(largeDb)) {
    throw new Error(`NOT COMPARED: missing ${largeDb}. Run generate-large first.`);
  }
  const nodeBundle = NodePath.join(process.cwd(), "apps", "server", "dist", "bin.mjs");
  if (!NodeFS.existsSync(nodeBundle)) {
    throw new Error(`NOT COMPARED: missing bundled Node server at ${nodeBundle}.`);
  }

  const runRoot = NodePath.join(outDir, "compare-large-runs");
  NodeFS.rmSync(runRoot, { recursive: true, force: true });

  const seedRun = (kind: "node" | "rust", port: number) => {
    const runDir = NodePath.join(runRoot, kind);
    const stateDir = NodePath.join(runDir, kind === "node" ? "userdata" : "input");
    NodeFS.mkdirSync(NodePath.join(stateDir, "secrets"), { recursive: true });
    const dbPath = NodePath.join(stateDir, "statev2.sqlite");
    NodeFS.copyFileSync(largeDb, dbPath);
    const key = NodeCrypto.randomBytes(32);
    NodeFS.writeFileSync(NodePath.join(stateDir, "secrets", "server-signing-key.bin"), key);
    NodeFS.writeFileSync(
      NodePath.join(stateDir, "settings.json"),
      JSON.stringify({ sidebarAutoSettleAfterDays: null }),
    );
    const sid = NodeCrypto.randomUUID();
    const now = Date.now();
    const exp = now + 3600_000;
    const scopes = [
      "orchestration:read",
      "orchestration:operate",
      "settings:write",
      "access:read",
      "access:write",
      "filesystem:read",
    ];
    const claims = {
      v: 1,
      kind: "session",
      sid,
      sub: "browser",
      scopes,
      method: "browser-session-cookie",
      iat: now,
      exp,
    };
    const enc = Buffer.from(JSON.stringify(claims), "utf8").toString("base64url");
    const sig = NodeCrypto.createHmac("sha256", key).update(enc).digest("base64url");
    const token = `${enc}.${sig}`;
    const db = new NodeSqlite.DatabaseSync(dbPath);
    db.prepare(
      `INSERT INTO auth_sessions (session_id, subject, scopes, method, client_device_type, issued_at, expires_at)
       VALUES (?, 'browser', ?, 'browser-session-cookie', 'desktop', ?, ?)`,
    ).run(sid, JSON.stringify(scopes), new Date(now).toISOString(), new Date(exp).toISOString());
    db.close();
    const hash = NodeCrypto.createHash("sha256").update(stateDir).digest("hex").slice(0, 12);
    return {
      runDir,
      stateDir,
      dbPath,
      cookie: `${SESSION_COOKIE_PREFIX}_${port}_${hash}=${token}; ${SESSION_COOKIE_PREFIX}_${port}=${token}`,
    };
  };

  const waitReady = async (port: number) => {
    const deadline = Date.now() + 20_000;
    while (Date.now() < deadline) {
      const ok = await new Promise<boolean>((resolve) => {
        const req = NodeHttp.get(`http://127.0.0.1:${port}${DISCOVERY_PATH}`, (res) => {
          res.resume();
          resolve(res.statusCode === 200);
        });
        req.on("error", () => resolve(false));
      });
      if (ok) return;
      await new Promise<void>((r) => setTimeout(r, 25));
    }
    throw new Error(`Server on port ${port} did not become ready.`);
  };

  const signInWithPrintedLink = async (port: number, output: () => string) => {
    const token = /pair#token=([A-Za-z0-9_-]+)/.exec(output())?.[1];
    if (!token) throw new Error("The Rust server printed no pairing link.");
    const login = await postJson(`http://127.0.0.1:${port}/api/auth/browser-session`, {
      credential: token,
    });
    const cookie = login.headers["set-cookie"]?.[0]?.split(";")[0];
    if (!cookie) throw new Error(`Rust sign-in failed: ${login.status} ${login.body}`);
    return cookie;
  };

  const captureFromServer = async (kind: "node" | "rust", port: number) => {
    const seeded = seedRun(kind, port);
    const webDir = NodePath.join(runRoot, "empty-web");
    NodeFS.mkdirSync(webDir, { recursive: true });
    if (!NodeFS.existsSync(NodePath.join(webDir, "index.html"))) {
      NodeFS.writeFileSync(NodePath.join(webDir, "index.html"), "<!doctype html>");
    }
    const child =
      kind === "rust"
        ? NodeChildProcess.spawn(
            rustBin,
            [
              "--web-dir",
              webDir,
              "--db",
              seeded.dbPath,
              "--state-dir",
              NodePath.join(seeded.runDir, "state"),
              "--host",
              "127.0.0.1",
              "--port",
              String(port),
            ],
            {
              stdio: ["ignore", "pipe", "pipe"],
              env: guardEnvironment(runRoot, { ...process.env }),
            },
          )
        : NodeChildProcess.spawn(
            process.execPath,
            [
              nodeBundle,
              "--mode",
              "web",
              "--base-dir",
              seeded.runDir,
              "--host",
              "127.0.0.1",
              "--port",
              String(port),
              "--no-browser",
            ],
            {
              stdio: ["ignore", "pipe", "pipe"],
              env: guardEnvironment(runRoot, {
                ...process.env,
                OCEAN_AUTO_BOOTSTRAP_PROJECT_FROM_CWD: "false",
              }),
            },
          );
    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (chunk) => {
      stdout += String(chunk);
    });
    child.stderr?.on("data", (chunk) => {
      stderr += String(chunk);
    });
    try {
      await waitReady(port).catch((err) => {
        throw new Error(
          `${String(err)}\nexitCode=${child.exitCode}\n${kind} stdout:\n${stdout.slice(-2000)}\n${kind} stderr:\n${stderr.slice(-2000)}`,
        );
      });
      const cookie =
        kind === "node" ? seeded.cookie : await signInWithPrintedLink(port, () => stdout);
      const ws = new WebSocket(`ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&ackWindow=4`, {
        headers: { Cookie: cookie },
      } as never);
      await new Promise<void>((resolve, reject) => {
        ws.addEventListener("open", () => resolve());
        ws.addEventListener("error", (e) => reject(new Error(String(e))));
      });
      const callStream = (id: number, tag: string, payload: Record<string, unknown>) =>
        new Promise<{ values: unknown[]; bytes: number }>((resolve, reject) => {
          const values: unknown[] = [];
          let bytes = 0;
          const to = setTimeout(() => reject(new Error(`Timeout on ${kind} ${tag}`)), 20_000);
          const onMsg = (ev: MessageEvent) => {
            const text = String(ev.data);
            const msg = JSON.parse(text) as Record<string, unknown>;
            if (msg.requestId !== id) return;
            bytes += Buffer.byteLength(text, "utf8");
            if (msg._tag === "Chunk" && Array.isArray(msg.values)) {
              values.push(...msg.values);
              ws.send(JSON.stringify({ _tag: "Ack", requestId: id }));
              if (
                msg.values.some(
                  (v) =>
                    v &&
                    typeof v === "object" &&
                    ((v as Record<string, unknown>).kind === "synchronized" ||
                      (v as Record<string, unknown>).type === "synchronized"),
                ) ||
                id === 1
              ) {
                clearTimeout(to);
                ws.removeEventListener("message", onMsg);
                resolve({ values, bytes });
              }
            } else if (msg._tag === "Exit") {
              clearTimeout(to);
              ws.removeEventListener("message", onMsg);
              reject(new Error(`Unexpected Exit on ${kind} ${tag}: ${text.slice(0, 500)}`));
            }
          };
          ws.addEventListener("message", onMsg);
          ws.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
        });
      await callStream(1, "subscribeServerConfig", {});
      const shell = await callStream(2, "orchestration.subscribeShell", {
        requestCompletionMarker: true,
        omitIdleSubagents: true,
      });
      const longThread = await callStream(3, "orchestration.subscribeThread", {
        threadId: "thread:large:long",
        requestCompletionMarker: true,
        acceptBoundedSnapshot: true,
        acceptCompactTurnItems: true,
        acceptDedupedBodies: true,
        acceptCompactIds: true,
        acceptCompactItemBodies: true,
      });
      ws.close();
      return { shell, longThread };
    } finally {
      try {
        process.kill(child.pid!, "SIGTERM");
      } catch {}
      await new Promise((r) => setTimeout(r, 250));
    }
  };

  try {
    const nodeRes = await captureFromServer("node", 4861);
    const rustRes = await captureFromServer("rust", 4862);
    console.log("Normalisations applied:");
    for (const item of NORMALISATIONS) console.log(`  - ${item}`);
    console.log(`shell bytes: node=${nodeRes.shell.bytes} rust=${rustRes.shell.bytes}`);
    console.log(
      `longThread bytes: node=${nodeRes.longThread.bytes} rust=${rustRes.longThread.bytes}`,
    );

    const nShell = normaliseSnapshotItem(nodeRes.shell.values[0]) as Record<string, any>;
    const rShell = normaliseSnapshotItem(rustRes.shell.values[0]) as Record<string, any>;
    const nThread = normaliseSnapshotItem(nodeRes.longThread.values[0]) as Record<string, any>;
    const rThread = normaliseSnapshotItem(rustRes.longThread.values[0]) as Record<string, any>;

    const decodeCursor = (raw: unknown) =>
      typeof raw === "string" ? JSON.parse(Buffer.from(raw, "base64url").toString("utf8")) : raw;

    const checks: Array<{ name: string; diffs: DiffEntry[] }> = [];
    const check = (name: string, nVal: unknown, rVal: unknown) => {
      const diffs: DiffEntry[] = [];
      diffExact(nVal, rVal, name, diffs);
      checks.push({ name, diffs });
      if (diffs.length === 0) {
        console.log(`PASS ${name}`);
      } else {
        console.log(`FAIL ${name} (${diffs.length} diffs)`);
        for (const d of diffs.slice(0, 15)) {
          console.log(
            `  - ${d.path}: node=${JSON.stringify(d.node)} rust=${JSON.stringify(d.rust)}`,
          );
        }
      }
    };

    check(
      "large.shell.activeThreadIds",
      nShell.snapshot.activeThreadIds,
      rShell.snapshot.activeThreadIds,
    );
    check(
      "large.shell.longThreadRow",
      nShell.snapshot.threads.find((t: any) => t.id === "thread:large:long"),
      rShell.snapshot.threads.find((t: any) => t.id === "thread:large:long"),
    );
    check("large.shell.activeThreads", nShell.snapshot.threads, rShell.snapshot.threads);
    if (nShell.snapshot.threads.length !== rShell.snapshot.threads.length) {
      const rustIds = new Set(rShell.snapshot.threads.map((t: any) => t.id));
      const extraInNode = nShell.snapshot.threads
        .filter((t: any) => !rustIds.has(t.id))
        .map((t: any) => ({ id: t.id, title: t.title }));
      console.log("  extra threads in Node:", JSON.stringify(extraInNode));
    }
    check("large.longThread.hasMoreHistory", nThread.hasMoreHistory, rThread.hasMoreHistory);
    check(
      "large.longThread.latestLocalTurnOrdinal",
      nThread.latestLocalTurnOrdinal,
      rThread.latestLocalTurnOrdinal,
    );
    check(
      "large.longThread.turnItemsOmitLocalVisible",
      nThread.turnItemsOmitLocalVisible,
      rThread.turnItemsOmitLocalVisible,
    );
    check(
      "large.longThread.cursor",
      decodeCursor(nThread.historyCursor),
      decodeCursor(rThread.historyCursor),
    );
    check("large.longThread.thread", nThread.projection.thread, rThread.projection.thread);
    check("large.longThread.runs", nThread.projection.runs, rThread.projection.runs);
    check("large.longThread.turnItems", nThread.projection.turnItems, rThread.projection.turnItems);
    check(
      "large.longThread.visibleTurnItems",
      nThread.projection.visibleTurnItems,
      rThread.projection.visibleTurnItems,
    );
    check("large.longThread.messages", nThread.projection.messages, rThread.projection.messages);

    const failed = checks.filter((c) => c.diffs.length > 0);
    if (failed.length > 0) {
      throw new Error(
        `Large DB comparison failed: ${failed.length}/${checks.length} checks differ.`,
      );
    }
    console.log(`Large DB comparison passed: ${checks.length}/${checks.length} checks equal.`);
  } finally {
    NodeFS.rmSync(runRoot, { recursive: true, force: true });
  }
}

const args = process.argv.slice(2);
const mode = args[0] ?? "generate";
const getFlag = (name: string) => {
  const idx = args.indexOf(name);
  return idx === -1 ? undefined : args[idx + 1];
};
const outDir = getFlag("--out-dir") ?? DEFAULT_OUT_DIR;
const rustBin = getFlag("--rust-bin");

if (mode === "generate") {
  await generateDeterministic(outDir);
} else if (mode === "generate-large") {
  await generateLarge(outDir);
} else if (mode === "compare-large") {
  if (!rustBin) {
    throw new Error("NOT COMPARED: missing --rust-bin <path-to-ocean-server-binary>.");
  }
  await compareLargeAgainstRust(outDir, rustBin);
} else if (mode === "compare") {
  if (!rustBin) {
    throw new Error("NOT COMPARED: missing --rust-bin <path-to-ocean-server-binary>.");
  }
  await compareAgainstRust(outDir, rustBin);
} else if (mode === "run") {
  if (!rustBin) {
    throw new Error("NOT COMPARED: missing --rust-bin <path-to-ocean-server-binary>.");
  }
  await generateDeterministic(outDir);
  await compareAgainstRust(outDir, rustBin);
} else {
  throw new Error(`Unknown mode: ${mode}. Use generate, compare, or run.`);
}
