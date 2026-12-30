#!/usr/bin/env node
// Runs one operation script through Node's EffectOutbox and EffectWorker and
// through Rust, on two copies of a migrated database, and compares every
// operation's result and every outbox row after it.
//
// The only normalisations:
//   - payload_json is compared as parsed JSON (key order)
//   - after a failed execution Node stores a pretty-printed Cause, Rust stores
//     the message: Node's text must contain Rust's
// Both sides run on a controlled clock.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Fiber from "effect/Fiber";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import { TestClock } from "effect/testing";

import * as EffectOutbox from "../../apps/server/src/orchestration-v2/EffectOutbox.ts";
import * as EffectWorker from "../../apps/server/src/orchestration-v2/EffectWorker.ts";
import * as ProviderTurnStartService from "../../apps/server/src/orchestration-v2/ProviderTurnStartService.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const probe = getFlag("--probe");
if (!probe || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}

const WORKER = "compare-worker";
const T0 = 1_800_000_000_000;

type Op = Record<string, any> & { readonly op: string };

const session = { providerSessionId: "session:1", providerThreadId: "pthread:1" };
const turn = { ...session, providerTurnId: "pturn:1" };
const requests: Record<string, Record<string, unknown>> = {
  "provider-runtime.continue": { sourceRunId: "run:1" },
  "provider-session.detach": { providerSessionId: "session:1", detail: "x" },
  "provider-session.apply-model-selection": {
    ...session,
    modelSelection: { instanceId: "codex", model: "m" },
  },
  "provider-session.apply-thread-title": { title: "Title" },
  "provider-turn.start": { runId: "run:1" },
  "provider-turn.interrupt": { ...turn },
  "provider-turn.steer": { ...turn, messageId: "message:1" },
  "provider-turn.restart": { ...turn, interruptedAttemptId: "attempt:1", runId: "run:1" },
  "runtime-request.respond": { providerSessionId: "session:1", requestId: "request:1" },
  "provider-thread.rollback": {
    providerThreadId: "pthread:1",
    checkpointId: "checkpoint:1",
    scopeId: "scope:1",
    restoreFiles: false,
  },
  "checkpoint.capture": { runId: "run:1", scopeId: "scope:1" },
  "scheduled-tasks.cleanup": {},
  "terminal.cleanup": {},
  "preview.cleanup": {},
  "attachment.cleanup": { attachmentIds: ["a1"], skipReferenced: true },
  "thread-content.purge": {},
  "thread-title.generate": { kind: { type: "regenerate" } },
  "delegated-tasks.stop": { reason: "stopped" },
};

const effect = (id: string, threadId: string, type: string, availableAtMs?: number) => ({
  id,
  commandId: `command:${id}`,
  threadId,
  request: { type, ...requests[type] },
  ...(availableAtMs === undefined ? {} : { availableAtMs }),
});

const LANES = ["control", "turns", "titles", "housekeeping"];

/** Claims until nothing is left, settling nothing: what may run at the same time. */
const claimAll = (): Op[] =>
  [...LANES, ...LANES, undefined, undefined].map((lane) => ({ op: "claim", lane }));

function script(): Op[] {
  const ops: Op[] = [{ op: "now", ms: T0 }];
  const all = Object.keys(requests);
  const push = (...items: Op[]) => ops.push(...items);
  const tick = (ms: number) => push({ op: "now", ms: T0 + ms });

  // Every type on its own thread: claim order, lanes, settlement.
  push({ op: "enqueue", effects: all.map((type, i) => effect(`one:${i}`, `thread:${i}`, type)) });
  push({ op: "enqueue", effects: [effect("one:0", "thread:0", all[0]!)] });
  for (const lane of LANES) push({ op: "nextClaimableAt", lane });
  push(...claimAll(), ...claimAll());
  tick(10);
  all.forEach((_, i) => {
    if (i % 3 === 0) push({ op: "succeed", id: `one:${i}` });
    else if (i % 3 === 1) push({ op: "retry", id: `one:${i}`, error: "boom", delayMs: 500 });
    else push({ op: "fail", id: `one:${i}`, error: "bad" });
  });
  push({ op: "succeed", id: "one:0" }, { op: "fail", id: "missing", error: "no lease" });
  for (const lane of LANES) push({ op: "nextClaimableAt", lane }, { op: "claim", lane });
  tick(600);
  push(...claimAll());
  // Crash while everything that could be claimed is running.
  tick(700);
  push({ op: "reconcile" });
  tick(800);
  push(...claimAll(), ...claimAll());
  all.forEach((_, i) => push({ op: "succeed", id: `one:${i}` }));
  tick(9 * 24 * 60 * 60 * 1000);
  push({ op: "prune" });

  // Order within one thread.
  const base = 10 * 24 * 60 * 60 * 1000;
  tick(base);
  push({
    op: "enqueue",
    effects: [
      effect("order:start", "thread:order", "provider-turn.start"),
      effect("order:steer", "thread:order", "provider-turn.steer"),
      effect("order:interrupt", "thread:order", "provider-turn.interrupt"),
      effect("order:capture", "thread:order", "checkpoint.capture"),
      effect("order:title", "thread:order", "thread-title.generate"),
      effect("order:title2", "thread:order", "thread-title.generate"),
      effect("order:rewind", "thread:order", "provider-thread.rollback"),
    ],
  });
  push(...claimAll());
  push({ op: "succeed", id: "order:start" }, ...claimAll());
  push({ op: "retry", id: "order:steer", error: "later", delayMs: 60_000 }, ...claimAll());
  for (const lane of LANES) push({ op: "nextClaimableAt", lane });
  tick(base + 61_000);
  push(...claimAll());
  push({ op: "succeed", id: "order:steer" }, ...claimAll(), ...claimAll());
  push({
    op: "cancel",
    threadIds: ["thread:order"],
    types: all,
    reason: "stopped by the user",
  });
  push(...claimAll());

  // Cleanup of a deleted thread waits behind other work.
  push({
    op: "enqueue",
    effects: [
      effect("gone:terminal", "thread:gone", "terminal.cleanup"),
      effect("gone:purge", "thread:gone", "thread-content.purge"),
      effect("live:capture", "thread:live", "checkpoint.capture", T0 + base + 61_000),
    ],
  });
  push(...claimAll());
  push({
    op: "cancel",
    threadIds: ["thread:gone", "thread:live"],
    types: all,
    reason: "cleanup",
  });

  // Rows from another build, and a resend waiting for admission.
  push({
    op: "sql",
    sql: `INSERT INTO orchestration_v2_effect_outbox (effect_id, command_id, thread_id, effect_type, payload_json, status, attempt_count, available_at, created_at, updated_at)
      VALUES ('old:1','c','thread:old','future.effect','{"type":"future.effect"}','pending',0,'2000-01-01T00:00:00.000Z','2000-01-01T00:00:00.000Z','2000-01-01T00:00:00.000Z')`,
  });
  push({ op: "claim", lane: "control" }, { op: "claim", lane: "housekeeping" });
  push({
    op: "enqueue",
    effects: [effect("resend", "thread:resend", "provider-turn.start")],
  });
  push({ op: "claim", lane: "turns" });
  push({ op: "resendWaiting", id: "resend", waiting: true });
  push({ op: "resendWaiting", id: "resend", waiting: false });
  push({ op: "succeed", id: "resend" });

  // Delegated work yields to a foreground turn or a busy model.
  const run = (id: string, thread: string, status: string, message: string) => `
    INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json, provider_instance_id, model_anchor)
    VALUES ('${id}','${thread}',1,'codex','${status}','2026-01-01T00:00:00.000Z','{"userMessageId":"${message}","modelSelection":{"model":"m"}}','codex','m');`;
  const thread = (id: string, payload: string) => `
    INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
    VALUES ('${id}','p','t','codex','full-access','default','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z','${payload}');`;
  const message = (id: string, threadId: string, createdBy: string) => `
    INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
    VALUES ('${id}','${threadId}','user',0,'2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z','{"createdBy":"${createdBy}"}');`;
  push({
    op: "sql",
    sql: [
      thread("thread:child", `{"lineage":{"relationshipToParent":"subagent"}}`),
      thread("thread:user", `{"lineage":{"relationshipToParent":null}}`),
      message("m:child", "thread:child", "agent"),
      message("m:user", "thread:user", "user"),
      run("run:child", "thread:child", "starting", "m:child"),
      run("run:user", "thread:user", "starting", "m:user"),
    ].join(""),
  });
  const start = (id: string, threadId: string, runId: string) => ({
    id,
    commandId: `command:${id}`,
    threadId,
    request: { type: "provider-turn.start", runId },
  });
  push({
    op: "enqueue",
    effects: [
      start("start:child", "thread:child", "run:child"),
      start("start:user", "thread:user", "run:user"),
    ],
  });
  for (const delegateFilter of [[["codex", null]], [["codex", "other"]], "foreground"]) {
    push({ op: "claim", lane: "turns", delegateFilter });
    push({ op: "nextClaimableAt", lane: "turns", delegateFilter });
    push({ op: "reconcile" });
    push({
      op: "sql",
      sql: `UPDATE orchestration_v2_effect_outbox SET status='pending', completed_at=NULL WHERE effect_id LIKE 'start:%'`,
    });
  }
  push({ op: "cancel", threadIds: ["thread:child", "thread:user"], types: all, reason: "done" });

  // The worker: retries with backoff, giving up, and the exceptions.
  let at = base + 120_000;
  const drive = (id: string, type: string, outcomes: string[], lane: string) => {
    tick(at);
    push({ op: "enqueue", effects: [effect(id, `thread:${id}`, type)] });
    for (let attempt = 0; attempt < 7; attempt++) {
      tick(at);
      push({ op: "run", lane, outcomes: attempt === 0 ? { [id]: outcomes } : undefined });
      at += 60_000;
    }
  };
  drive("w:ok", "checkpoint.capture", ["ok"], "housekeeping");
  drive("w:flaky", "checkpoint.capture", ["fail:one", "fail:two", "ok"], "housekeeping");
  drive("w:dead", "terminal.cleanup", Array(8).fill("fail:dead"), "housekeeping");
  drive("w:owns", "provider-turn.start", Array(7).fill("fail:no start"), "turns");
  drive(
    "w:gone",
    "provider-turn.start",
    Array(8).fill("gone:ProviderTurnStartRunStateMissingError"),
    "turns",
  );
  drive("w:over", "provider-turn.interrupt", ["fail:turn is not active"], "control");
  drive("w:restart", "provider-turn.restart", Array(3).fill("fail:turn is not active"), "turns");

  // Cancelled while running: no settlement may overwrite it.
  tick(at);
  push({ op: "enqueue", effects: [effect("w:cancel", "thread:cancel", "provider-turn.start")] });
  push({
    op: "runCancel",
    lane: "turns",
    outcomes: { "w:cancel": ["hang"] },
    threadIds: ["thread:cancel"],
    types: ["provider-turn.start"],
    reason: "stopped by the user",
  });
  push({ op: "run", lane: "turns" });
  return ops;
}

const rowsOf = (path: string) => {
  const db = new NodeSqlite.DatabaseSync(path, { readOnly: true });
  try {
    return db.prepare("SELECT * FROM orchestration_v2_effect_outbox ORDER BY rowid").all();
  } finally {
    db.close();
  }
};

async function runNode(dbPath: string, ops: ReadonlyArray<Op>) {
  const outcomes = new Map<string, string[]>();
  const executor = Layer.succeed(EffectWorker.OrchestrationEffectExecutorV2, {
    // oxlint-disable-next-line effecttsgo/effect-fn-opportunity -- A scripted stand-in, not a service.
    execute: (claimed: EffectOutbox.OrchestrationEffectV2) =>
      Effect.suspend(() => {
        const outcome = outcomes.get(claimed.id)?.shift() ?? "ok";
        if (outcome === "ok") return Effect.void;
        if (outcome === "hang") return Effect.never;
        const [kind, message] = outcome.split(":") as [string, string];
        const cause =
          kind === "gone"
            ? new ProviderTurnStartService.ProviderTurnStartRunStateMissingError({
                threadId: claimed.threadId,
                runId: "run:1" as never,
              } as never)
            : message;
        return Effect.fail(
          new EffectWorker.OrchestrationEffectExecutionError({
            effectId: claimed.id,
            effectType: claimed.request.type,
            cause,
          }),
        );
      }),
  });
  const database = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const outbox = EffectOutbox.layer.pipe(Layer.provide(database));
  const worker = EffectWorker.layerWithOptions({ workerId: WORKER }).pipe(
    Layer.provide(Layer.merge(outbox, executor)),
  );
  const layer = Layer.mergeAll(outbox, worker, TestClock.layer());
  const results: Array<{ result: unknown; rows: unknown[] }> = [];
  await Effect.runPromise(
    Effect.gen(function* () {
      const store = yield* EffectOutbox.EffectOutboxV2;
      const runner = yield* EffectWorker.OrchestrationEffectWorkerV2;
      for (const op of ops) {
        const options = {
          ...(op.lane === undefined ? {} : { lane: op.lane }),
          ...(op.delegateFilter === undefined ? {} : { delegateFilter: op.delegateFilter }),
        };
        let result: unknown = null;
        switch (op.op) {
          case "now":
            yield* TestClock.setTime(op.ms);
            break;
          case "sql": {
            const db = new NodeSqlite.DatabaseSync(dbPath);
            db.exec(op.sql);
            db.close();
            break;
          }
          case "enqueue":
            yield* store.enqueue(
              op.effects.map((item: any) => ({
                id: item.id,
                commandId: item.commandId,
                threadId: item.threadId,
                request: item.request,
                ...(item.availableAtMs === undefined
                  ? {}
                  : { availableAt: DateTime.makeUnsafe(item.availableAtMs) }),
              })),
            );
            break;
          case "claim":
            result = Option.getOrNull(
              Option.map(
                yield* store.claimNext({ workerId: WORKER, ...options }),
                (claimed) => claimed.id,
              ),
            );
            break;
          case "nextClaimableAt":
            result = Option.getOrNull(
              Option.map(yield* store.nextClaimableAt(options), DateTime.formatIso),
            );
            break;
          case "succeed":
            result = yield* store.succeed({ effectId: op.id, workerId: WORKER });
            break;
          case "retry":
            result = yield* store.retry({
              effectId: op.id,
              workerId: WORKER,
              error: op.error,
              delayMs: op.delayMs,
            });
            break;
          case "fail":
            result = yield* store.fail({ effectId: op.id, workerId: WORKER, error: op.error });
            break;
          case "cancel":
            result = [
              ...(yield* store.cancelUnsettled({
                threadId: op.threadIds[0],
                threadIds: op.threadIds,
                effectTypes: op.types,
                reason: op.reason,
              })),
            ].sort();
            break;
          case "reconcile":
            result = yield* store.reconcileAfterProcessLoss;
            break;
          case "resendWaiting":
            result = yield* store
              .setResendWaiting({ effectId: op.id, workerId: WORKER, waiting: op.waiting })
              .pipe(Effect.as(true));
            break;
          case "prune":
            result = yield* store.pruneSettled;
            break;
          case "run":
          case "runCancel": {
            for (const [id, list] of Object.entries(op.outcomes ?? {})) {
              outcomes.set(id, [...(list as string[])]);
            }
            const running = yield* Effect.forkChild(runner.runOnce(options));
            if (op.op === "runCancel") {
              for (let i = 0; i < 20; i++) yield* Effect.yieldNow;
              const ids = yield* store.cancelUnsettled({
                threadId: op.threadIds[0],
                threadIds: op.threadIds,
                effectTypes: op.types,
                reason: op.reason,
              });
              yield* store.signalCancellations(ids);
            }
            result = yield* Fiber.join(running);
            break;
          }
        }
        results.push({ result, rows: rowsOf(dbPath) });
      }
    }).pipe(Effect.provide(layer)),
  );
  return results;
}

function normaliseRow(row: Record<string, any>) {
  return { ...row, payload_json: JSON.parse(row.payload_json) as unknown };
}

function firstDiff(path: string, expected: any, actual: any): string | null {
  if (Object.is(expected, actual)) return null;
  if (
    path.endsWith(".last_error") &&
    typeof expected === "string" &&
    typeof actual === "string" &&
    expected.includes("OrchestrationEffectExecutionError") &&
    expected.includes(actual)
  ) {
    return null;
  }
  if (typeof expected !== "object" || typeof actual !== "object" || !expected || !actual) {
    return `${path}: node=${JSON.stringify(expected)} rust=${JSON.stringify(actual)}`;
  }
  for (const key of [...new Set([...Object.keys(expected), ...Object.keys(actual)])].sort()) {
    const diff = firstDiff(`${path}.${key}`, expected[key], actual[key]);
    if (diff) return diff;
  }
  return null;
}

const workDir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocean-effect-cmp-"));
try {
  const nodeDb = NodePath.join(workDir, "node.sqlite");
  const rustDb = NodePath.join(workDir, "rust.sqlite");
  await Effect.runPromise(
    Effect.void.pipe(
      Effect.provide(
        SqlitePersistence.layerFromPath(nodeDb).pipe(
          Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
        ),
      ),
    ),
  );
  NodeFS.copyFileSync(nodeDb, rustDb);

  const ops = script();
  const node = await runNode(nodeDb, ops);
  const rust = JSON.parse(
    NodeChildProcess.execFileSync(probe, ["effects", "--db", rustDb], {
      input: JSON.stringify(ops),
      encoding: "utf8",
      maxBuffer: 256 * 1024 * 1024,
    }),
  ) as Array<{ result: unknown; rows: Array<Record<string, any>> }>;

  let exact = 0;
  const diffs: string[] = [];
  ops.forEach((op, i) => {
    const diff = firstDiff(
      "",
      {
        result: node[i]?.result,
        rows: node[i]?.rows.map((row) => normaliseRow(row as Record<string, any>)),
      },
      { result: rust[i]?.result, rows: rust[i]?.rows.map(normaliseRow) },
    );
    if (diff === null) exact++;
    else diffs.push(`op ${i} ${op.op} ${op.lane ?? op.id ?? ""}: ${diff.slice(0, 400)}`);
  });
  for (const diff of diffs.slice(0, 5)) console.log(`DIFF ${diff}`);
  const last = node.at(-1)?.rows as Array<Record<string, any>>;
  const statuses = new Map<string, number>();
  for (const row of last) statuses.set(row.status, (statuses.get(row.status) ?? 0) + 1);
  console.log(
    `Effect parity: ${exact}/${ops.length} operations exact, ${diffs.length} differ; ` +
      `${last.length} rows at the end (${[...statuses].map(([k, v]) => `${k} ${v}`).join(", ")})`,
  );
  if (diffs.length > 0) process.exitCode = 1;
} finally {
  NodeFS.rmSync(workDir, { recursive: true, force: true });
}
