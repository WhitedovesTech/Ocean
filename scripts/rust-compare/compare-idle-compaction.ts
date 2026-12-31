#!/usr/bin/env node
// Compares IdleCompaction decision rules: Node's `idleCompactionWindow`,
// `resolveIdleCompaction`, and `resolveProjectProviderInstanceEnabled` against
// the Rust server's `idle_compaction` module over a matrix of edge cases.
//   node scripts/rust-compare/compare-idle-compaction.ts --probe <idle_compaction_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";

import {
  resolveIdleCompaction,
  resolveProjectProviderInstanceEnabled,
  scheduledTaskThreadMode,
  type ServerSettings,
} from "@ocean/contracts";

import * as DateTime from "effect/DateTime";

import {
  idleCompactionWindow,
  type IdleCompactionRecords,
} from "../../apps/server/src/orchestration-v2/IdleCompaction.ts";

const probeArg = process.argv.indexOf("--probe");
const probePath = probeArg >= 0 ? process.argv[probeArg + 1] : undefined;
if (!probePath) {
  console.error("Usage: compare-idle-compaction.ts --probe <path>");
  process.exit(2);
}

const NOW_MS = Date.parse("2026-10-19T12:00:00.000Z");
const MINUTE_MS = 60_000;
const iso = (offsetMs: number) => new Date(NOW_MS + offsetMs).toISOString();

interface CaseInput {
  readonly name: string;
  readonly settings: Record<string, unknown>;
  readonly records: Record<string, unknown>;
  readonly scheduledTask: Record<string, unknown> | null;
  readonly hasUnsettledCapture: boolean;
  readonly nowMs: number;
}

function baseRecords(overrides?: {
  thread?: Record<string, unknown>;
  run?: Record<string, unknown>;
  extraRuns?: Array<Record<string, unknown>>;
  message?: Record<string, unknown>;
  providerThread?: Record<string, unknown>;
  usedTokens?: number;
  cacheExpiresInMs?: number | null;
  runtimeRequests?: Array<Record<string, unknown>>;
  turnItems?: Array<Record<string, unknown>>;
  contextTransfers?: Array<Record<string, unknown>>;
}): Record<string, unknown> {
  const modelSelection = { instanceId: "claudeAgent", model: "claude-opus-5-5" };
  const thread = {
    id: "thread-1",
    projectId: "project-1",
    title: "Idle thread",
    createdBy: "user",
    creationSource: "web",
    providerInstanceId: "claudeAgent",
    modelSelection,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: "pt-1",
    lineage: { rootThreadId: "thread-1", parentThreadId: null, relationshipToParent: null },
    forkedFrom: null,
    createdAt: iso(-MINUTE_MS),
    updatedAt: iso(0),
    archivedAt: null,
    settledOverride: null,
    settledAt: null,
    snoozedUntil: null,
    lastVisitedAt: iso(0),
    deletedAt: null,
    ...overrides?.thread,
  };
  const run = {
    id: "run-1",
    threadId: "thread-1",
    ordinal: 1,
    providerInstanceId: "claudeAgent",
    modelSelection,
    providerThreadId: "pt-1",
    userMessageId: "msg-1",
    rootNodeId: "node-1",
    activeAttemptId: null,
    status: "completed",
    requestedAt: iso(-MINUTE_MS),
    startedAt: iso(-MINUTE_MS),
    completedAt: iso(0),
    checkpointId: null,
    contextHandoffId: null,
    ...overrides?.run,
  };
  const tokenUsage: Record<string, unknown> = {
    usedTokens: overrides?.usedTokens ?? 250_000,
    updatedAt: iso(0),
  };
  if (overrides?.cacheExpiresInMs !== null) {
    tokenUsage.promptCacheExpiresAt = iso(overrides?.cacheExpiresInMs ?? 60 * MINUTE_MS);
  }
  return {
    thread,
    runs: [run, ...(overrides?.extraRuns ?? [])],
    messages: [
      {
        id: "msg-1",
        threadId: "thread-1",
        runId: "run-1",
        nodeId: "node-1",
        role: "user",
        text: "Explain this code",
        attachments: [],
        streaming: false,
        createdBy: "user",
        creationSource: "web",
        createdAt: iso(-MINUTE_MS),
        updatedAt: iso(-MINUTE_MS),
        ...overrides?.message,
      },
    ],
    providerThreads: [
      {
        id: "pt-1",
        driver: "claudeAgent",
        providerInstanceId: "claudeAgent",
        providerSessionId: null,
        appThreadId: "thread-1",
        ownerNodeId: "node-1",
        nativeThreadRef: null,
        nativeConversationHeadRef: null,
        status: "idle",
        firstRunOrdinal: 1,
        lastRunOrdinal: 1,
        handoffIds: [],
        forkedFrom: null,
        pendingBackgroundTasks: [],
        createdAt: iso(-MINUTE_MS),
        updatedAt: iso(0),
        ...overrides?.providerThread,
      },
    ],
    providerTurns: [
      {
        id: "turn-1",
        providerThreadId: "pt-1",
        nodeId: "node-1",
        runAttemptId: null,
        nativeTurnRef: null,
        ordinal: 1,
        status: "completed",
        startedAt: iso(-MINUTE_MS),
        completedAt: iso(0),
        tokenUsage,
      },
    ],
    runtimeRequests: overrides?.runtimeRequests ?? [],
    turnItems: overrides?.turnItems ?? [],
    contextTransfers: overrides?.contextTransfers ?? [],
  };
}

function baseSettings(overrides?: Record<string, unknown>): Record<string, unknown> {
  return {
    providerInstances: {
      claudeAgent: { driver: "claudeAgent", enabled: true, config: {} },
    },
    projectSettingsOverrides: {},
    ...overrides,
  };
}

function scheduledTask(overrides?: Record<string, unknown>): Record<string, unknown> {
  return {
    id: "task-1",
    enabled: true,
    threadId: "thread-1",
    threadMode: "continue",
    nextRunAt: iso(120 * MINUTE_MS),
    ...overrides,
  };
}

const CASES: ReadonlyArray<CaseInput> = [
  {
    name: "default mode is onReturn (no idleCompaction field)",
    settings: baseSettings(),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "beforeCacheExpires inside lead window compacts now",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "beforeCacheExpires before lead window sleeps until startMs",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ cacheExpiresInMs: 10 * MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "beforeCacheExpires with expired cache skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ cacheExpiresInMs: -1 }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "beforeCacheExpires with missing cache expiry skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ cacheExpiresInMs: null }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "off mode skips even with continuing scheduled task",
    settings: baseSettings({ idleCompaction: "off" }),
    records: baseRecords({ message: { scheduledTaskId: "task-1" } }),
    scheduledTask: scheduledTask(),
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "legacy compactIdleThreads true enables beforeCacheExpires",
    settings: baseSettings({ compactIdleThreads: true }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "per-provider override off beats global beforeCacheExpires",
    settings: baseSettings({
      idleCompaction: "beforeCacheExpires",
      providerInstances: {
        claudeAgent: { driver: "claudeAgent", enabled: true, config: { idleCompaction: "off" } },
      },
    }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "per-provider override beforeCacheExpires beats default onReturn",
    settings: baseSettings({
      providerInstances: {
        claudeAgent: {
          driver: "claudeAgent",
          enabled: true,
          config: { idleCompaction: "beforeCacheExpires" },
        },
      },
    }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "per-provider override default inherits global beforeCacheExpires",
    settings: baseSettings({
      idleCompaction: "beforeCacheExpires",
      providerInstances: {
        claudeAgent: {
          driver: "claudeAgent",
          enabled: true,
          config: { idleCompaction: "default" },
        },
      },
    }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "project disabled provider skips",
    settings: baseSettings({
      idleCompaction: "beforeCacheExpires",
      projectSettingsOverrides: {
        "project-1": { providerInstances: { claudeAgent: { enabled: false } } },
      },
    }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "token limit 199999 skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ usedTokens: 199_999, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "token limit 200000 compacts",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ usedTokens: 200_000, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "codex driver skips",
    settings: baseSettings({
      idleCompaction: "beforeCacheExpires",
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: {} },
      },
    }),
    records: baseRecords({
      thread: {
        providerInstanceId: "codex",
        modelSelection: { instanceId: "codex", model: "gpt-6" },
      },
      run: {
        providerInstanceId: "codex",
        modelSelection: { instanceId: "codex", model: "gpt-6" },
      },
      providerThread: { driver: "codex", providerInstanceId: "codex" },
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "switched model skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      thread: { modelSelection: { instanceId: "claudeAgent", model: "claude-haiku-4-5" } },
      cacheExpiresInMs: MINUTE_MS,
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "compact command message never re-compacts",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ message: { text: "  /COMPACT " }, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "archived thread skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ thread: { archivedAt: iso(0) }, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "settled thread skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ thread: { settledOverride: "settled" }, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "future snoozed thread skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ thread: { snoozedUntil: iso(MINUTE_MS) }, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "past snoozed thread compacts",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      thread: { snoozedUntil: iso(-MINUTE_MS) },
      cacheExpiresInMs: MINUTE_MS,
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "side chat lineage skips",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      thread: {
        lineage: {
          rootThreadId: "root",
          parentThreadId: "root",
          relationshipToParent: "fork",
          sideChat: true,
        },
      },
      cacheExpiresInMs: MINUTE_MS,
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "steered unstarted cancelled run is ignored",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      extraRuns: [
        {
          id: "run-2",
          threadId: "thread-1",
          ordinal: 2,
          providerInstanceId: "claudeAgent",
          modelSelection: { instanceId: "claudeAgent", model: "claude-opus-5-5" },
          providerThreadId: "pt-1",
          userMessageId: "msg-2",
          rootNodeId: "node-2",
          activeAttemptId: null,
          status: "cancelled",
          requestedAt: iso(0),
          startedAt: null,
          completedAt: iso(0),
          checkpointId: null,
          contextHandoffId: null,
        },
      ],
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "started cancelled run blocks compaction",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      extraRuns: [
        {
          id: "run-2",
          threadId: "thread-1",
          ordinal: 2,
          providerInstanceId: "claudeAgent",
          modelSelection: { instanceId: "claudeAgent", model: "claude-opus-5-5" },
          providerThreadId: "pt-1",
          userMessageId: "msg-2",
          rootNodeId: "node-2",
          activeAttemptId: null,
          status: "cancelled",
          requestedAt: iso(0),
          startedAt: iso(0),
          completedAt: iso(0),
          checkpointId: null,
          contextHandoffId: null,
        },
      ],
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "pending merge_back transfer blocks compaction",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      contextTransfers: [{ type: "merge_back", targetThreadId: "thread-1", status: "pending" }],
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "pending runtime request blocks compaction",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      runtimeRequests: [{ status: "pending" }],
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "blocking background_task blocks compaction",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      providerThread: {
        pendingBackgroundTasks: [{ taskId: "bg-1", kind: "background_task" }],
      },
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "claude-session-cron command blocks compaction",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      providerThread: {
        pendingBackgroundTasks: [{ taskId: "claude-session-cron:abc", kind: "command" }],
      },
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "continuing scheduled task after cache expiry compacts now under default onReturn",
    settings: baseSettings(),
    records: baseRecords({
      message: { scheduledTaskId: "task-1" },
      cacheExpiresInMs: 60 * MINUTE_MS,
    }),
    scheduledTask: scheduledTask({ nextRunAt: iso(120 * MINUTE_MS) }),
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "continuing scheduled task while cache still warm skips under onReturn",
    settings: baseSettings(),
    records: baseRecords({
      message: { scheduledTaskId: "task-1" },
      cacheExpiresInMs: 60 * MINUTE_MS,
    }),
    scheduledTask: scheduledTask({ nextRunAt: iso(30 * MINUTE_MS) }),
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "fresh_session scheduled task skips under onReturn",
    settings: baseSettings(),
    records: baseRecords({
      message: { scheduledTaskId: "task-1" },
      cacheExpiresInMs: 60 * MINUTE_MS,
    }),
    scheduledTask: scheduledTask({ threadMode: "fresh_session" }),
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "unsettled checkpoint capture blocks compaction when run has no checkpointId",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: true,
    nowMs: NOW_MS,
  },
  {
    name: "committed checkpointId allows compaction even while capture effect unsettled",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({ run: { checkpointId: "cp-1" }, cacheExpiresInMs: MINUTE_MS }),
    scheduledTask: null,
    hasUnsettledCapture: true,
    nowMs: NOW_MS,
  },
  {
    name: "non-blocking command suppresses immediate scheduled compaction",
    settings: baseSettings(),
    records: baseRecords({
      message: { scheduledTaskId: "task-1" },
      cacheExpiresInMs: 60 * MINUTE_MS,
      providerThread: {
        pendingBackgroundTasks: [{ taskId: "dev-server", kind: "command" }],
      },
    }),
    scheduledTask: scheduledTask({ nextRunAt: iso(120 * MINUTE_MS) }),
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
  {
    name: "non-blocking command with beforeCacheExpires still checks owesBackgroundWake",
    settings: baseSettings({ idleCompaction: "beforeCacheExpires" }),
    records: baseRecords({
      cacheExpiresInMs: MINUTE_MS,
      providerThread: {
        pendingBackgroundTasks: [{ taskId: "dev-server", kind: "command" }],
      },
    }),
    scheduledTask: null,
    hasUnsettledCapture: false,
    nowMs: NOW_MS,
  },
];

function nodeAnswer(input: CaseInput) {
  const settings = input.settings as unknown as ServerSettings;
  const rawJson = input.records as unknown as { thread: Record<string, unknown> } & Record<
    string,
    unknown
  >;
  const rawRecords = {
    ...rawJson,
    thread: {
      ...rawJson.thread,
      snoozedUntil:
        typeof rawJson.thread.snoozedUntil === "string"
          ? DateTime.makeUnsafe(rawJson.thread.snoozedUntil)
          : rawJson.thread.snoozedUntil,
    },
  } as unknown as IdleCompactionRecords;
  const thread = rawRecords.thread;
  const instanceId = thread.providerInstanceId;
  const instances = settings.providerInstances ?? {};
  const claudeInstance = Object.hasOwn(instances, instanceId)
    ? instances[instanceId]?.driver === "claudeAgent"
    : instanceId === "claudeAgent";
  const mode = resolveIdleCompaction(settings, instanceId);
  const enabled = resolveProjectProviderInstanceEnabled(settings, thread.projectId, instanceId);
  if (!claudeInstance || mode === "off" || !enabled) {
    return { action: "skip", mode };
  }
  const latestRun = rawRecords.runs
    .filter((run) => run.status !== "cancelled" || run.startedAt !== null)
    .reduce<(typeof rawRecords.runs)[number] | undefined>(
      (latest, run) => (latest === undefined || run.ordinal > latest.ordinal ? run : latest),
      undefined,
    );
  const msg = latestRun
    ? rawRecords.messages.find((m) => m.id === latestRun.userMessageId)
    : undefined;
  let nextRunMs: number | null = null;
  if (msg?.scheduledTaskId !== undefined && input.scheduledTask !== null) {
    const task = input.scheduledTask;
    if (
      task.enabled === true &&
      task.threadId === thread.id &&
      scheduledTaskThreadMode(task as never) === "continue" &&
      typeof task.nextRunAt === "string"
    ) {
      const parsed = Date.parse(task.nextRunAt);
      if (Number.isFinite(parsed)) nextRunMs = parsed;
    }
  }
  if (mode !== "beforeCacheExpires" && nextRunMs === null) {
    return { action: "skip", mode };
  }
  const win = idleCompactionWindow(rawRecords, input.nowMs);
  if (win === null || latestRun === undefined || win.runId !== latestRun.id) {
    return { action: "skip", mode };
  }
  const compactNow = nextRunMs !== null && nextRunMs > win.endMs && !win.hasNativeBackgroundWork;
  if (!compactNow && mode !== "beforeCacheExpires") {
    return { action: "skip", mode };
  }
  if (!compactNow && input.nowMs < win.startMs) {
    return { action: "sleep", mode, sleepMs: win.startMs - input.nowMs, runId: win.runId };
  }
  if (!latestRun.checkpointId && input.hasUnsettledCapture) {
    return { action: "skip", mode };
  }
  return {
    action: "compact",
    mode,
    runId: win.runId,
    hasNativeBackgroundWork: win.hasNativeBackgroundWork,
    commandId: `server:idle-compact:${thread.id}:${win.runId}`,
  };
}

const probeOut = NodeChildProcess.execFileSync(probePath, [], {
  input: JSON.stringify(CASES),
  encoding: "utf8",
  maxBuffer: 16 * 1024 * 1024,
});
const rustAnswers = JSON.parse(probeOut) as Array<Record<string, unknown>>;

let passed = 0;
let failed = 0;
for (let i = 0; i < CASES.length; i++) {
  const c = CASES[i]!;
  const want = nodeAnswer(c);
  const got = rustAnswers[i];
  if (JSON.stringify(want) === JSON.stringify(got)) {
    passed++;
  } else {
    failed++;
    console.log(`FAIL ${c.name}\n  node=${JSON.stringify(want)}\n  rust=${JSON.stringify(got)}`);
  }
}
console.log(`Idle compaction comparison: ${passed} passed, ${failed} failed.`);
process.exit(failed === 0 ? 0 : 1);
