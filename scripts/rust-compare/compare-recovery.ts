#!/usr/bin/env node
// Stops a recorded run after every commit, starts again on that database with
// Node's recovery and with the Rust one, and compares every table.
//
// Usage: node scripts/rust-compare/compare-recovery.ts --probe <recovery_probe>
//        --traces <compare-runs --keep dir> [--fixture a,b] [--every n] [--keep <dir>]
//        [--pair a-codex,b-codex]  two recordings in one database, their commits
//        taking turns: two threads at once on one shared provider session
//
// The crash points are the commit boundaries of the recording: the database
// holds the first k commits Node made. An effect whose work those commits show
// is marked succeeded; the newest other effect was running on every second
// point and waiting on the rest.
//
// Both sides get the same clock and the same counter for random ids.
// Normalisations: object key order inside JSON columns; the effect lease
// columns, which only the effect worker writes; and the temporary working folder
// Node's replay layer gives a thread without a worktree, which is renamed to the
// recording's workspace.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/any-unknown-in-error-context, effecttsgo/global-json-in-effect, effecttsgo/unsafe-effect-type-assertion -- Standalone CLI comparison harness.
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
  OrchestrationV2DomainEvent,
  ProviderDriverKind,
  ProviderInstanceId,
  RunId,
  ThreadId,
} from "@ocean/contracts";
import * as SecureRandom from "effect/crypto/SecureRandom";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Random from "effect/Random";
import * as Schema from "effect/Schema";
import { TestClock } from "effect/testing";

import { ClaudeProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts";
import { CodexProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapterSupport.ts";
import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import { ProviderRuntimeRecoveryService } from "../../apps/server/src/orchestration-v2/ProviderRuntimeRecoveryService.ts";
import { continueRestartedRun } from "../../apps/server/src/orchestration-v2/RestartContinuation.ts";
import * as RuntimeLayer from "../../apps/server/src/orchestration-v2/runtimeLayer.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import * as ServerSettings from "../../apps/server/src/serverSettings.ts";
import * as ProviderReplayHarness from "../../apps/server/testkit/ProviderReplayHarness.ts";
import { compareDatabases } from "./db-compare.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const probe = getFlag("--probe");
const traces = getFlag("--traces");
const only = getFlag("--fixture");
const every = Number(getFlag("--every") ?? 1);
const keep = getFlag("--keep");
const pair = getFlag("--pair")?.split(",");
if (probe === undefined || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}
if (traces === undefined || !NodeFS.existsSync(traces)) {
  throw new Error(`Missing --traces directory: ${traces ?? "<unset>"}`);
}

const HARNESS_CWD = /[^"]*ocean-orchestrator-v2-rust-recovery-compare-[A-Za-z0-9_-]+/g;

const PROVIDERS = {
  codex: { driver: "codex", capabilities: CodexProviderCapabilities },
  claudeAgent: { driver: "claudeAgent", capabilities: ClaudeProviderCapabilities },
} as const;

const adapters = Object.entries(PROVIDERS).map(([instanceId, provider]) => ({
  instanceId: ProviderInstanceId.make(instanceId),
  driver: ProviderDriverKind.make(provider.driver),
  getCapabilities: () => Effect.succeed(provider.capabilities),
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

const databaseLayer = (dbPath: string) =>
  SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)),
  );

/** The whole runtime without its effect worker, as a server starting again. */
function serverLayer(dbPath: string, ids: ReturnType<typeof makeIds>, continueThreads: boolean) {
  const secureRandom = Layer.succeed(SecureRandom.SecureRandom, {
    ...SecureRandom.make((size) => new Uint8Array(size)),
    uuidV7: (() => Effect.sync(ids.uuidV7)) as never,
  });
  return ProviderReplayHarness.layerWithRegistry(
    { name: "rust-recovery-compare" },
    ProviderAdapterRegistry.layerFromAdapters(adapters as never),
    {
      databaseLayer: Layer.merge(databaseLayer(dbPath), secureRandom),
      runEffectWorker: false,
      continueThreadsAfterServerUpdate: continueThreads,
    },
  );
}

interface Commit {
  readonly kind: "commit";
  readonly origin: string;
  readonly events: ReadonlyArray<Record<string, unknown>>;
  readonly effects: ReadonlyArray<Record<string, unknown>>;
  readonly commandId?: string;
  readonly commandType?: string;
  readonly threadId?: string;
  readonly acceptedAt?: string;
}

interface Trace {
  readonly entries: ReadonlyArray<Commit | { readonly kind: string }>;
  readonly cwd?: string;
}

const eventCodec = Schema.toCodecJson(OrchestrationV2DomainEvent);
const decodeEvent = Schema.decodeUnknownEffect(eventCodec);

/** Folds the write-ahead log into the file, so a copy of it is complete. */
function settle(dbPath: string) {
  const database = new NodeSqlite.DatabaseSync(dbPath);
  database.exec("PRAGMA wal_checkpoint(TRUNCATE)");
  database.close();
}

function copyDatabase(from: string, to: string) {
  for (const suffix of ["", "-wal", "-shm"]) NodeFS.rmSync(`${to}${suffix}`, { force: true });
  NodeFS.copyFileSync(from, to);
}

/** Marks what the commits so far show the effect worker had already done. */
function markEffects(dbPath: string, commits: ReadonlyArray<Commit>, running: boolean) {
  const database = new NodeSqlite.DatabaseSync(dbPath);
  const done = database.prepare(
    `UPDATE orchestration_v2_effect_outbox SET status = 'succeeded'
     WHERE status = 'pending' AND effect_type = ? AND thread_id = ?`,
  );
  for (const commit of commits) {
    const threadId = commit.events[0]?.["threadId"] as string | undefined;
    if (threadId === undefined) continue;
    if (commit.origin === "turnStart") done.run("provider-turn.start", threadId);
    if (commit.origin === "checkpointCapture") done.run("checkpoint.capture", threadId);
    if (commit.origin === "rollback") done.run("provider-thread.rollback", threadId);
    if (commit.origin === "finalize") done.run("provider-turn.interrupt", threadId);
  }
  if (running) {
    database.exec(
      `UPDATE orchestration_v2_effect_outbox SET status = 'running', attempt_count = 1
       WHERE rowid = (SELECT MAX(rowid) FROM orchestration_v2_effect_outbox
                      WHERE status = 'pending')`,
    );
  }
  database.close();
}

/** Writes the commits one by one, keeping a copy of the database after each. */
async function crashPoints(root: string, name: string, trace: Trace) {
  const commits = trace.entries.filter((entry): entry is Commit => entry.kind === "commit");
  const growing = NodePath.join(root, `${name}-growing.sqlite`);
  for (const suffix of ["", "-wal", "-shm"]) NodeFS.rmSync(`${growing}${suffix}`, { force: true });
  const points: Array<{ path: string; count: number; at: number }> = [];
  const threadProjects = new Map<string, string>();
  const program = Effect.gen(function* () {
    const sink = yield* EventSink.EventSinkV2;
    let at = 0;
    for (const [index, commit] of commits.entries()) {
      for (const event of commit.events) {
        at = Math.max(at, Date.parse(event["occurredAt"] as string));
        if (event["type"] === "thread.created") {
          const payload = event["payload"] as { id: string; projectId: string };
          threadProjects.set(payload.id, payload.projectId);
        }
      }
      const events = yield* Effect.forEach(commit.events, (event) => decodeEvent(event));
      const effects = commit.effects as never;
      if (commit.commandType === undefined) {
        yield* sink.writeWithEffects({ events, effects });
      } else {
        yield* sink.commitCommand({
          commandId: CommandId.make(commit.commandId!),
          threadId: ThreadId.make(commit.threadId!),
          commandType: commit.commandType,
          acceptedAt: DateTime.makeUnsafe(commit.acceptedAt!),
          events,
          effects,
        });
      }
      if (index % every !== 0 && index !== commits.length - 1) continue;
      const path = NodePath.join(root, `${name}-at-${index}.sqlite`);
      settle(growing);
      copyDatabase(growing, path);
      points.push({ path, count: index + 1, at });
    }
  });
  await Effect.runPromise(
    program.pipe(
      Effect.provide(
        RuntimeLayer.layerEventSink.pipe(
          Layer.provideMerge(databaseLayer(growing)),
          Layer.provide(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)),
        ),
      ),
      Effect.scoped,
    ),
  );
  for (const point of points) {
    const database = new NodeSqlite.DatabaseSync(point.path);
    const project = database.prepare(
      `INSERT OR IGNORE INTO projection_projects
       (project_id, title, workspace_root, scripts_json, created_at, updated_at)
       VALUES (?, 'Replay', ?, '[]', ?, ?)`,
    );
    const epoch = "1970-01-01T00:00:00.000Z";
    for (const projectId of new Set(threadProjects.values())) {
      project.run(projectId, trace.cwd ?? "/tmp/replay", epoch, epoch);
    }
    database.close();
    markEffects(point.path, commits.slice(0, point.count), point.count % 2 === 0);
    settle(point.path);
  }
  return points;
}

async function recoverNode(dbPath: string, now: number, continueThreads: boolean) {
  const ids = makeIds();
  const program = Effect.gen(function* () {
    const recovery = yield* ProviderRuntimeRecoveryService;
    yield* recovery.recover;
    // Its reactions run in the background.
    yield* TestClock.withLive(Effect.sleep("150 millis"));
    const database = new NodeSqlite.DatabaseSync(dbPath);
    const pending = database
      .prepare(
        `SELECT effect_id, thread_id, payload_json FROM orchestration_v2_effect_outbox
         WHERE effect_type = 'provider-runtime.continue' AND status = 'pending'
         ORDER BY created_at, effect_id`,
      )
      .all() as Array<{ effect_id: string; thread_id: string; payload_json: string }>;
    database.close();
    for (const effect of pending) {
      const request = JSON.parse(effect.payload_json) as {
        sourceRunId: string;
        processLossCount?: number;
      };
      // The continuation reads the settings itself; the runtime keeps its own.
      yield* continueRestartedRun({
        threadId: ThreadId.make(effect.thread_id),
        sourceRunId: RunId.make(request.sourceRunId),
        ...(request.processLossCount === undefined
          ? {}
          : { processLossCount: request.processLossCount }),
      }).pipe(
        Effect.provide(
          ServerSettings.layerTest({ continueThreadsAfterServerUpdate: continueThreads }),
        ),
      );
      const after = new NodeSqlite.DatabaseSync(dbPath);
      after
        .prepare(
          `UPDATE orchestration_v2_effect_outbox SET status = 'succeeded' WHERE effect_id = ?`,
        )
        .run(effect.effect_id);
      after.close();
    }
  });
  await Effect.runPromise(
    TestClock.setTime(now).pipe(
      Effect.andThen(program as unknown as Effect.Effect<void>),
      Effect.provideService(Random.Random, ids.random),
      Effect.provide(
        Layer.merge(serverLayer(dbPath, ids, continueThreads) as never, TestClock.layer()),
      ),
      Effect.scoped,
    ) as Effect.Effect<void>,
  );
}

/** Both recordings' commits, one of each in turn. */
function interleave(both: ReadonlyArray<Trace>): Trace {
  const commits = both.map((trace) => trace.entries.filter((entry) => entry.kind === "commit"));
  const entries = Array.from({ length: Math.max(...commits.map((list) => list.length)) }, (_, at) =>
    commits.flatMap((list) => (list[at] === undefined ? [] : [list[at]!])),
  ).flat();
  return { entries, ...(both[0]!.cwd === undefined ? {} : { cwd: both[0]!.cwd }) };
}

async function main(): Promise<void> {
  const root = keep ?? NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "rec-"));
  NodeFS.mkdirSync(root, { recursive: true });
  const read = (name: string) =>
    JSON.parse(NodeFS.readFileSync(NodePath.join(traces!, `${name}.json`), "utf8")) as Trace;
  const names =
    pair !== undefined
      ? [pair.join("+")]
      : NodeFS.readdirSync(traces!)
          .filter((file) => file.endsWith(".json"))
          .map((file) => file.slice(0, -".json".length))
          .filter(
            (name) =>
              only === undefined || only.split(",").includes(name.slice(0, name.lastIndexOf("-"))),
          );
  let exact = 0;
  let total = 0;
  let continued = 0;
  for (const name of names) {
    const trace = pair === undefined ? read(name) : interleave(pair.map(read));
    const points = await crashPoints(root, name, trace);
    const cases = points.map((point, index) => ({
      point,
      // Both settings, over the points of one run.
      continueThreads: index % 3 !== 0,
      now: point.at + 1000,
      node: point.path.replace(".sqlite", "-node.sqlite"),
      rust: point.path.replace(".sqlite", "-rust.sqlite"),
    }));
    const failures: string[] = [];
    for (const testCase of cases) {
      copyDatabase(testCase.point.path, testCase.node);
      copyDatabase(testCase.point.path, testCase.rust);
      try {
        await recoverNode(testCase.node, testCase.now, testCase.continueThreads);
      } catch (error) {
        failures.push(`after ${testCase.point.count}: Node failed: ${String(error).slice(0, 300)}`);
      }
    }
    const casesPath = NodePath.join(root, `${name}-cases.json`);
    NodeFS.writeFileSync(
      casesPath,
      JSON.stringify({
        providers: PROVIDERS,
        cases: cases.map((testCase) => ({
          database: testCase.rust,
          now: testCase.now,
          continue: testCase.continueThreads,
        })),
      }),
    );
    const outcomes = JSON.parse(
      NodeChildProcess.execFileSync(probe!, [casesPath], {
        encoding: "utf8",
        maxBuffer: 64 * 1024 * 1024,
      }),
    ) as Array<string | null>;
    for (const [index, testCase] of cases.entries()) {
      total += 1;
      const problems = outcomes[index] === null ? [] : [`rust: ${outcomes[index]}`];
      problems.push(
        ...compareDatabases(testCase.node, testCase.rust, {
          skip: new Set(["effect_sql_migrations"]),
          // Paths are compared inside JSON text, where a backslash is doubled.
          rename: (text) =>
            text.replace(HARNESS_CWD, JSON.stringify(trace.cwd ?? "/tmp/replay").slice(1, -1)),
          columns: {
            orchestration_v2_effect_outbox: [
              "effect_id",
              "command_id",
              "thread_id",
              "effect_type",
              "payload_json",
              "status",
              "attempt_count",
              "available_at",
              "last_error",
              "created_at",
              "completed_at",
              "updated_at",
            ],
          },
        }).problems,
      );
      const database = new NodeSqlite.DatabaseSync(testCase.node, { readOnly: true });
      const rows = database
        .prepare(
          `SELECT COUNT(*) AS n FROM orchestration_command_receipts
           WHERE command_id LIKE 'command:restart-continuation:%'`,
        )
        .get() as { n: number };
      database.close();
      continued += rows.n;
      if (problems.length === 0) exact += 1;
      else {
        failures.push(`after ${testCase.point.count} commits: ${problems.slice(0, 4).join(" | ")}`);
      }
      if (keep === undefined) {
        for (const path of [testCase.point.path, testCase.node, testCase.rust]) {
          for (const suffix of ["", "-wal", "-shm"]) {
            NodeFS.rmSync(`${path}${suffix}`, { force: true });
          }
        }
      }
    }
    console.log(
      `${failures.length === 0 ? "exact " : "DIFFER"} ${name}: ${cases.length} crash points`,
    );
    for (const failure of failures.slice(0, 4)) console.log(`    ${failure.slice(0, 700)}`);
  }
  console.log(
    `\n${exact}/${total} crash points exact across ${names.length} recordings, ${continued} restart continuations`,
  );
  if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
}

await main();
