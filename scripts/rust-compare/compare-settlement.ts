#!/usr/bin/env node
// Compares auto-settlement decisions (especially `sidebarAutoSettleKeepPullRequests`)
// between Node's `ThreadSettlementService.ts` and Rust's `settlement.rs`.
//
//   node scripts/rust-compare/compare-settlement.ts --probe <settlement_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as DateTime from "effect/DateTime";

import {
  isAutoSettlementCandidate,
  resolveAutoSettlementAt,
} from "../../apps/server/src/orchestration-v2/ThreadSettlementService.ts";
import { compareSteps } from "./steps.ts";

const args = process.argv.slice(2);
const probeIndex = args.indexOf("--probe");
const probeBin = probeIndex === -1 ? undefined : args[probeIndex + 1];
if (!probeBin) throw new Error("Pass --probe <settlement_probe.exe>");

const utc = (iso: string | null) => (iso === null ? null : DateTime.makeUnsafe(iso));

function baseThread(overrides: Record<string, unknown> = {}) {
  return {
    createdAt: "2026-01-01T00:00:00.000Z",
    latestUserMessageAt: null,
    latestRunRequestedAt: null,
    latestRunStartedAt: null,
    latestRunCompletedAt: null,
    latestRunId: null,
    latestResumingMessageAt: null,
    status: "idle",
    archivedAt: null,
    settledOverride: null,
    snoozedAt: null,
    snoozedUntil: null,
    lastSnoozeWakeAt: null,
    pinnedAt: null,
    autoSettleDisabledAt: null,
    pendingRuntimeRequest: null,
    pendingGuestMessageCount: 0,
    activityRunStatus: null,
    pendingBackgroundTasks: [],
    pullRequests: [],
    linkedPullRequest: null,
    branchPullRequest: null,
    branch: "feat/x",
    ...overrides,
  };
}

function toNodeThread(raw: ReturnType<typeof baseThread>) {
  return {
    ...raw,
    createdAt: DateTime.makeUnsafe(raw.createdAt as string),
    latestUserMessageAt: utc(raw.latestUserMessageAt as string | null),
    latestRunRequestedAt: utc(raw.latestRunRequestedAt as string | null),
    latestRunStartedAt: utc(raw.latestRunStartedAt as string | null),
    latestRunCompletedAt: utc(raw.latestRunCompletedAt as string | null),
    latestResumingMessageAt: utc(raw.latestResumingMessageAt as string | null),
    archivedAt: utc(raw.archivedAt as string | null),
    snoozedAt: utc(raw.snoozedAt as string | null),
    snoozedUntil: utc(raw.snoozedUntil as string | null),
    lastSnoozeWakeAt: utc(raw.lastSnoozeWakeAt as string | null),
    pinnedAt: utc(raw.pinnedAt as string | null),
    autoSettleDisabledAt: utc(raw.autoSettleDisabledAt as string | null),
  } as unknown as Parameters<typeof resolveAutoSettlementAt>[0]["thread"];
}

const nowMs = Date.parse("2026-02-01T00:00:00.000Z");

/** Snoozed, pinned active by a person, with a finished pull request. */
const snoozed = (overrides: Record<string, unknown>) =>
  baseThread({
    settledOverride: "active",
    snoozedAt: "2026-01-20T00:00:00.000Z",
    snoozedUntil: "2026-03-01T00:00:00.000Z",
    pullRequests: [
      {
        host: "github.com",
        repository: "acme/app",
        number: 42,
        source: "created",
        linkedAt: "2026-01-02T00:00:00.000Z",
        snapshot: {
          state: "merged",
          closedAt: "2026-01-25T00:00:00.000Z",
          mergedAt: "2026-01-25T00:00:00.000Z",
          updatedAt: "2026-01-25T00:00:00.000Z",
        },
      },
    ],
    ...overrides,
  });

/** An error or a new question after the snooze wakes the thread. */
const woken = [
  { name: "snoozed with a finished PR settles", thread: snoozed({}) },
  {
    name: "a failure after the snooze wakes it",
    thread: snoozed({ status: "failed", latestRunCompletedAt: "2026-01-21T00:00:00.000Z" }),
  },
  {
    name: "a failure before the snooze does not",
    thread: snoozed({ status: "failed", latestRunCompletedAt: "2026-01-19T00:00:00.000Z" }),
  },
].map((entry) => ({
  ...entry,
  pullRequest: null,
  nowMs: Date.parse("2026-02-01T00:00:00.000Z"),
  autoSettleAfterDays: 7,
  autoSettleOnMerge: true,
  autoSettleKeepPullRequests: false,
}));

/** As GitHub writes it, without milliseconds. */
const fromHost = {
  ...woken[0]!,
  name: "a merge date without milliseconds settles",
  thread: baseThread({
    pullRequests: [
      {
        host: "github.com",
        repository: "acme/app",
        number: 42,
        source: "created",
        linkedAt: "2026-01-02T00:00:00Z",
        snapshot: {
          state: "merged",
          closedAt: "2026-01-25T00:00:00Z",
          mergedAt: "2026-01-25T00:00:00Z",
          updatedAt: "2026-01-25T00:00:00Z",
        },
      },
    ],
  }),
  autoSettleAfterDays: 60,
};

const cases = [
  fromHost,
  ...woken,
  {
    name: "inactive without PR, keep=true",
    thread: baseThread(),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "inactive with open PR link, keep=true",
    thread: baseThread({
      pullRequests: [
        {
          host: "github.com",
          repository: "acme/app",
          number: 42,
          source: "created",
          linkedAt: "2026-01-02T00:00:00.000Z",
          snapshot: {
            state: "open",
            closedAt: null,
            mergedAt: null,
            updatedAt: "2026-01-02T00:00:00.000Z",
          },
        },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "inactive with open PR link, keep=false",
    thread: baseThread({
      pullRequests: [
        {
          host: "github.com",
          repository: "acme/app",
          number: 42,
          source: "created",
          linkedAt: "2026-01-02T00:00:00.000Z",
          snapshot: {
            state: "open",
            closedAt: null,
            mergedAt: null,
            updatedAt: "2026-01-02T00:00:00.000Z",
          },
        },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: false,
  },
  {
    name: "merged owned PR with onMerge=true, keep=true still settles",
    thread: baseThread({
      pullRequests: [
        {
          host: "github.com",
          repository: "acme/app",
          number: 42,
          source: "created",
          linkedAt: "2026-01-02T00:00:00.000Z",
          snapshot: {
            state: "merged",
            closedAt: "2026-01-10T00:00:00.000Z",
            mergedAt: "2026-01-10T00:00:00.000Z",
            updatedAt: "2026-01-10T00:00:00.000Z",
          },
        },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "merged owned PR with onMerge=false, keep=true stays open",
    thread: baseThread({
      pullRequests: [
        {
          host: "github.com",
          repository: "acme/app",
          number: 42,
          source: "created",
          linkedAt: "2026-01-02T00:00:00.000Z",
          snapshot: {
            state: "merged",
            closedAt: "2026-01-10T00:00:00.000Z",
            mergedAt: "2026-01-10T00:00:00.000Z",
            updatedAt: "2026-01-10T00:00:00.000Z",
          },
        },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: false,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "branch PR lookup open, keep=true stays open",
    thread: baseThread({
      branchPullRequest: {
        projectId: "p1",
        repository: "acme/app",
        number: 7,
      },
    }),
    pullRequest: { state: "open", closedAt: null, mergedAt: null },
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "dismissed PR link does not keep thread open",
    thread: baseThread({
      pullRequests: [
        {
          host: "github.com",
          repository: "acme/app",
          number: 9,
          source: "stack-dismissed",
          linkedAt: "2026-01-02T00:00:00.000Z",
          snapshot: {
            state: "open",
            closedAt: null,
            mergedAt: null,
            updatedAt: "2026-01-02T00:00:00.000Z",
          },
        },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: true,
  },
  {
    name: "pull request watch task blocks candidate",
    thread: baseThread({
      pendingBackgroundTasks: [
        { taskId: "pull-request-watch:42", kind: "monitor", awaited: false },
      ],
    }),
    pullRequest: null,
    nowMs,
    autoSettleAfterDays: 7,
    autoSettleOnMerge: true,
    autoSettleKeepPullRequests: false,
  },
];

const nodeSteps: Array<[string, unknown]> = cases.map((c) => {
  const thread = toNodeThread(c.thread);
  const candidate = isAutoSettlementCandidate(thread, c.nowMs);
  const settled = resolveAutoSettlementAt({
    thread,
    pullRequest: c.pullRequest as Parameters<typeof resolveAutoSettlementAt>[0]["pullRequest"],
    nowMs: c.nowMs,
    autoSettleAfterDays: c.autoSettleAfterDays,
    autoSettleOnMerge: c.autoSettleOnMerge,
    autoSettleKeepPullRequests: c.autoSettleKeepPullRequests,
  });
  return [c.name, [candidate, settled === null ? null : DateTime.toEpochMillis(settled)]];
});

const done = NodeChildProcess.spawnSync(probeBin, [], {
  input: JSON.stringify(cases),
  encoding: "utf8",
});
if (done.error || done.status !== 0) {
  throw new Error(`settlement_probe failed: ${done.error?.message ?? done.stderr}`);
}
const rustAnswers = JSON.parse(done.stdout) as Array<unknown>;
const rustSteps: Array<[string, unknown]> = cases.map((c, i) => [c.name, rustAnswers[i]]);

const failed = compareSteps(
  "Settlement (Keep threads with a PR)",
  nodeSteps,
  rustSteps,
  args.includes("--show"),
);
if (failed > 0) process.exit(1);
