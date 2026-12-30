#!/usr/bin/env node
// Row-by-row comparison of Node ProjectionStoreV2 vs Rust writer.rs across all
// 13 orchestration_v2 projection tables for recorded Codex and Claude fixtures.
// Normalisations applied:
//   - JSON key order inside *_json columns (serde_json sorts keys alphabetically; JS preserves insertion order)
//   - `node_id` provider_thread_id/provider_turn_id columns are cleared to NULL on update per ProjectionStore.ts
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import { OrchestrationV2DomainEvent, type ProviderReplayTranscript } from "@ocean/contracts";
import { materializeReplayTranscriptWorkspace } from "@ocean/provider-testing/replayTranscript";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";

import { ClaudeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.testkit.ts";
import { CodexOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.testkit.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../apps/server/testkit/fixtures/index.ts";
import { runReplayFixture } from "../../apps/server/testkit/ProviderReplayFixtures.ts";
import { runInTestHome } from "./fake-agents.ts";
import { cannotStream } from "./live-providers.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const writeProbe = getFlag("--probe");
const scenarioFilter = getFlag("--scenario");
if (!writeProbe || !NodeFS.existsSync(writeProbe)) {
  throw new Error(`Missing --probe binary: ${writeProbe ?? "<unset>"}`);
}

// Every recorded Codex and Claude conversation.
const DEFAULT_CASES: ReadonlyArray<readonly ["codex" | "claudeAgent", string]> = (
  ["codex", "claudeAgent"] as const
).flatMap((driver) =>
  ORCHESTRATOR_REPLAY_FIXTURES.filter((fixture) =>
    fixture.providers.some((provider) => provider.driver === driver),
  ).map((fixture) => [driver, fixture.name] as const),
);

const PROJECTION_TABLES: ReadonlyArray<readonly [string, string]> = [
  ["orchestration_v2_projection_threads", "thread_id"],
  ["orchestration_v2_projection_runs", "run_id"],
  ["orchestration_v2_projection_run_attempts", "attempt_id"],
  ["orchestration_v2_projection_nodes", "node_id"],
  ["orchestration_v2_projection_subagents", "subagent_id"],
  ["orchestration_v2_projection_provider_sessions", "provider_session_id"],
  ["orchestration_v2_projection_provider_session_bindings", "provider_session_id, thread_id"],
  ["orchestration_v2_projection_provider_threads", "provider_thread_id"],
  ["orchestration_v2_projection_provider_turns", "provider_turn_id"],
  ["orchestration_v2_projection_runtime_requests", "runtime_request_id"],
  ["orchestration_v2_projection_messages", "message_id"],
  ["orchestration_v2_projection_plans", "plan_id"],
  ["orchestration_v2_projection_turn_items", "turn_item_id"],
];

function canonicalizeJson(val: unknown): unknown {
  if (Array.isArray(val)) return val.map(canonicalizeJson);
  if (val !== null && typeof val === "object") {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(val as Record<string, unknown>).sort()) {
      const v = (val as Record<string, unknown>)[k];
      if (v !== undefined) out[k] = canonicalizeJson(v);
    }
    return out;
  }
  return val;
}

function normalizeRow(row: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k of Object.keys(row).sort()) {
    const v = row[k];
    if (k.endsWith("_json") && typeof v === "string") {
      try {
        out[k] = JSON.stringify(canonicalizeJson(JSON.parse(v)));
        continue;
      } catch {
        // leave raw string
      }
    }
    out[k] = v;
  }
  return out;
}

function firstDiff(path: string, expected: unknown, actual: unknown): string | null {
  if (Object.is(expected, actual)) return null;
  if (typeof expected !== typeof actual || expected === null || actual === null) {
    return `${path}: node=${JSON.stringify(expected)} rust=${JSON.stringify(actual)}`;
  }
  if (Array.isArray(expected) && Array.isArray(actual)) {
    if (expected.length !== actual.length) {
      return `${path}.length: node=${expected.length} rust=${actual.length}`;
    }
    for (let i = 0; i < expected.length; i++) {
      const d = firstDiff(`${path}[${i}]`, expected[i], actual[i]);
      if (d) return d;
    }
    return null;
  }
  if (typeof expected === "object" && typeof actual === "object") {
    const eObj = expected as Record<string, unknown>;
    const aObj = actual as Record<string, unknown>;
    const keys = [...new Set([...Object.keys(eObj), ...Object.keys(aObj)])].sort();
    for (const k of keys) {
      if (!(k in eObj)) return `${path}.${k}: missing in node, rust=${JSON.stringify(aObj[k])}`;
      if (!(k in aObj)) return `${path}.${k}: node=${JSON.stringify(eObj[k])}, missing in rust`;
      const d = firstDiff(`${path}.${k}`, eObj[k], aObj[k]);
      if (d) return d;
    }
    return null;
  }
  return `${path}: node=${JSON.stringify(expected)} rust=${JSON.stringify(actual)}`;
}

function renameRecordedThread(
  recordedScenario: string,
  scenario: string,
): (t: ProviderReplayTranscript) => ProviderReplayTranscript {
  return (transcript) => ({
    ...transcript,
    entries: transcript.entries.map((entry) =>
      entry.type === "expect_outbound" &&
      typeof entry.frame === "object" &&
      entry.frame !== null &&
      "method" in entry.frame &&
      entry.frame.method === "thread/name/set" &&
      "params" in entry.frame &&
      typeof entry.frame.params === "object" &&
      entry.frame.params !== null &&
      "name" in entry.frame.params &&
      entry.frame.params.name === `Replay fixture: ${recordedScenario}`
        ? {
            ...entry,
            frame: {
              ...entry.frame,
              params: { ...entry.frame.params, name: `Replay fixture: ${scenario}` },
            },
          }
        : entry,
    ),
  });
}

function dumpTables(dbPath: string): Record<string, unknown[]> {
  const db = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    const out: Record<string, unknown[]> = {};
    for (const [table, orderBy] of PROJECTION_TABLES) {
      const rows = db.prepare(`SELECT * FROM ${table} ORDER BY ${orderBy}`).all() as Array<
        Record<string, unknown>
      >;
      out[table] = rows.map(normalizeRow);
    }
    return out;
  } finally {
    db.close();
  }
}

async function createMigratedTemplate(dbPath: string) {
  const dbLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  await Effect.runPromise(Effect.void.pipe(Effect.provide(dbLayer)));
}

async function applyEventsNode(dbPath: string, events: ReadonlyArray<OrchestrationV2DomainEvent>) {
  const dbLayer = SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const storeLayer = ProjectionStore.layer.pipe(
    Layer.provideMerge(dbLayer),
    Layer.provide(PlatformNodeCrypto.layer),
  );
  await Effect.runPromise(
    Effect.gen(function* () {
      const store = yield* ProjectionStore.ProjectionStoreV2;
      for (const ev of events) {
        yield* store.apply(ev);
      }
    }).pipe(Effect.provide(storeLayer)),
  );
}

// The same encoding the store applies before writing.
const encodeDomainEvent = Schema.encodeUnknownSync(
  Schema.fromJsonString(OrchestrationV2DomainEvent),
);

const workDir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocean-proj-cmp-"));
const templateDb = NodePath.join(workDir, "template.sqlite");
await createMigratedTemplate(templateDb);

const selected = scenarioFilter
  ? DEFAULT_CASES.filter(([, s]) => new Set(scenarioFilter.split(",")).has(s))
  : DEFAULT_CASES;

let exact = 0;
let diffCount = 0;
let errCount = 0;

console.log(`=== PROJECTION ROW-BY-ROW PARITY (${selected.length} conversations) ===`);
try {
  for (const [driverName, fixtureName] of selected) {
    try {
      const fixture = ORCHESTRATOR_REPLAY_FIXTURES.find((f) => f.name === fixtureName);
      const provider = fixture?.providers.find((p) => p.driver === driverName);
      const driver =
        provider !== undefined && cannotStream(driverName, fixtureName)
          ? { ...provider, assertOutput: () => {} }
          : provider;
      if (!fixture || !driver) {
        console.log(`ERROR      ${driverName}/${fixtureName}: fixture not found`);
        errCount++;
        continue;
      }
      const result =
        driverName === "codex"
          ? await Effect.runPromise(
              runReplayFixture({
                fixtureName: fixture.name,
                buildInput: fixture.buildInput,
                driver,
                harness: CodexOrchestratorReplayHarness,
                materializeWorkspace: (t: ProviderReplayTranscript, ws: string) =>
                  Effect.succeed(materializeReplayTranscriptWorkspace(t, ws)),
                ...(driver.recordedScenario === undefined
                  ? {}
                  : {
                      transformTranscript: renameRecordedThread(
                        driver.recordedScenario,
                        fixture.name,
                      ),
                    }),
              }).pipe(Effect.provide(PlatformNodeCrypto.layerSecureRandom)),
            )
          : await Effect.runPromise(
              runReplayFixture({
                fixtureName: fixture.name,
                buildInput: fixture.buildInput,
                driver,
                harness: ClaudeOrchestratorReplayHarness,
              }).pipe(Effect.provide(PlatformNodeCrypto.layerSecureRandom)),
            );

      const caseDir = NodePath.join(workDir, `${driverName}_${fixtureName}`);
      NodeFS.mkdirSync(caseDir, { recursive: true });
      const nodeDb = NodePath.join(caseDir, "node.sqlite");
      const rustDb = NodePath.join(caseDir, "rust.sqlite");
      const rustState = NodePath.join(caseDir, "rust-state");
      NodeFS.mkdirSync(rustState, { recursive: true });
      NodeFS.copyFileSync(templateDb, nodeDb);
      NodeFS.copyFileSync(templateDb, rustDb);

      await applyEventsNode(nodeDb, result.domainEvents);

      const wireEvents = result.domainEvents.map((ev, i) => ({
        commandId: `proj-cmp:${driverName}:${fixtureName}:cmd:${i}`,
        eventId: `proj-cmp:${driverName}:${fixtureName}:ev:${i}`,
        threadId: ev.threadId,
        eventType: ev.type,
        occurredAt: JSON.parse(JSON.stringify(ev.occurredAt)) as string,
        // The encoded form, which is what both servers store.
        payload: (JSON.parse(encodeDomainEvent(ev)) as { payload: unknown }).payload,
        cleanup: "cleanup" in ev ? Boolean(ev.cleanup) : null,
      }));
      NodeChildProcess.execFileSync(
        writeProbe,
        ["apply-events", "--db", rustDb, "--state-dir", rustState],
        {
          input: JSON.stringify(wireEvents),
          encoding: "utf8",
          maxBuffer: 32 * 1024 * 1024,
        },
      );

      const nodeTables = dumpTables(nodeDb);
      const rustTables = dumpTables(rustDb);
      const diff = firstDiff("tables", nodeTables, rustTables);
      if (diff === null) {
        const totalRows = Object.values(nodeTables).reduce((acc, r) => acc + r.length, 0);
        console.log(
          `EXACT      ${driverName}/${fixtureName} (${wireEvents.length} events, ${totalRows} rows across 13 tables)`,
        );
        exact++;
      } else {
        console.log(`DIFF       ${driverName}/${fixtureName}: ${diff}`);
        diffCount++;
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      console.log(`ERROR      ${driverName}/${fixtureName}: ${msg.slice(0, 220)}`);
      errCount++;
    }
  }
} finally {
  NodeFS.rmSync(workDir, { recursive: true, force: true });
}

console.log(`\nProjection parity summary: exact=${exact}, diff=${diffCount}, error=${errCount}`);
if (diffCount > 0 || errCount > 0) process.exit(1);
