#!/usr/bin/env node
// Strict event-by-event, field-by-field comparison between Node's raw
// CodexAdapter / ClaudeAdapter ProviderAdapterEvent streams and Rust ocean-providers.
//
// Rust gets the same inputs as Node's adapter: the transcript exactly as Node
// replayed it, and every adapter call the host made (thread, run, attempt, node
// and provider-thread ids, cwd, messages). So ids and paths are compared
// verbatim: no id mapping, no path rewriting.
//
// The only normalisations:
//   - a timestamp from the server's clock -> "<CLOCK+Nh>". Node uses both the
//     test clock (year 1970) and the wall clock; N is the whole hours after the
//     epoch or after the capture, so an expiry an hour ahead still differs
//   - every other timestamp (taken from the recording) is compared verbatim
//   - object key order is ignored; an `undefined` property is the same as absent
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import type { ModelSelection, ProviderReplayTranscript } from "@ocean/contracts";
import { compileClaudeModelSelection } from "../../apps/server/src/claudeModelOptions.ts";
import { materializeReplayTranscriptWorkspace } from "@ocean/provider-testing/replayTranscript";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Stream from "effect/Stream";

import { ClaudeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.testkit.ts";
import { CodexOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.testkit.ts";
import { OpenCode2OrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/OpenCode2Adapter.testkit.ts";
import { OpenCodeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/OpenCodeAdapter.testkit.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import { BUNDLED_CLAUDE_MODEL_CATALOG } from "../../apps/server/src/provider/ClaudeModelCatalog.ts";
import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../apps/server/testkit/fixtures/index.ts";
import { runReplayFixture } from "../../apps/server/testkit/ProviderReplayFixtures.ts";
import {
  cannotStream,
  claudeRegistryLayer,
  codexRegistryLayer,
  gatedLabels,
  transcriptToNdjson,
} from "./live-providers.ts";
import { LIVE_CASES } from "./live-cases.ts";
import { compareLive } from "./live-compare.ts";
import { runInTestHome } from "./fake-agents.ts";

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
// Both sides read agent settings from the home they run in, and are given this
// environment: neither may be this person's.
runInTestHome();
const probeBin = getFlag("--probe");
const driverFilter = getFlag("--driver") ?? "all";
const scenarioFilter = getFlag("--scenario");
// Run the made-up situations of live-cases.ts instead of the recordings.
const cases = args.includes("--cases");
const dumpNodeDir = getFlag("--dump-node");
const nodeCacheDir = getFlag("--node-dir");
const dumpOnly = args.includes("--dump-only");
const selfTest = args.includes("--self-test");
// With --fake, Node runs its real adapters against the fake provider program.
const fakeBin = getFlag("--fake");
// With --live, Rust runs its live adapters against that program too.
const live = args.includes("--live");
// Both sides are given an Ocean MCP session, as every real thread has.
const mcp = args.includes("--mcp");
// Pauses after streamed chunks, so both sides show each one on its own.
const paceMs = Number(getFlag("--pace") ?? 0);

function pace(transcript: ProviderReplayTranscript): ProviderReplayTranscript {
  if (paceMs === 0) return transcript;
  let deltas = 0;
  let afterPlan = false;
  return {
    ...transcript,
    entries: transcript.entries.map((entry) => {
      if (entry.type !== "emit_inbound") return entry;
      const frame = entry.frame as {
        method?: string;
        type?: string;
        event?: { type?: string };
      };
      const streamed =
        /delta$/i.test(frame.method ?? "") ||
        (frame.type === "stream_event" && frame.event?.type === "content_block_delta");
      if (!streamed) return entry;
      deltas += 1;
      // A plan is shown every 400 ms and other text every 50 ms, so the pause after a
      // chunk has to outlast its own interval.
      const wait = afterPlan ? paceMs + 400 : paceMs;
      afterPlan = frame.method === "item/plan/delta";
      // Every chunk at first, then one in forty, so long answers stay short runs.
      return deltas <= 6 || deltas % 40 === 0 ? { ...entry, afterMs: wait } : entry;
    }),
  };
}
/**
 * A pause after each frame that names a new Codex subagent. Both adapters look
 * such a child up beside the turn, so without it the lookups of two children
 * interleave by how fast this machine happens to be.
 */
function settleChildren(transcript: ProviderReplayTranscript): ProviderReplayTranscript {
  const seen = new Set<string>();
  let announced = false;
  return {
    ...transcript,
    entries: transcript.entries.map((entry) => {
      if (entry.type !== "emit_inbound") return entry;
      const pause = announced;
      const frame = entry.frame as {
        params?: { item?: { agentThreadId?: string; receiverThreadIds?: ReadonlyArray<string> } };
      };
      const item = frame.params?.item;
      const children = [item?.agentThreadId, ...(item?.receiverThreadIds ?? [])].filter(
        (id): id is string => typeof id === "string" && !seen.has(id),
      );
      for (const id of children) seen.add(id);
      announced = children.length > 0;
      return pause ? { ...entry, afterMs: Math.max(entry.afterMs ?? 0, 300) } : entry;
    }),
  };
}

const liveDir = getFlag("--live-dir") ?? NodePath.join(NodeOS.tmpdir(), "ocean-live-parity");

if (!selfTest && !dumpOnly && (!probeBin || !NodeFS.existsSync(probeBin))) {
  throw new Error(`Missing --probe binary: ${probeBin ?? "<unset>"}`);
}
const fixturesDir = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");

const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
const WALL_CLOCK_WINDOW_MS = 48 * 60 * 60 * 1000;

function normalizeValue(val: unknown, capturedAtMs: number): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === "string") {
    if (!ISO_RE.test(val)) return val;
    const at = Date.parse(val);
    if (val.startsWith("1970-")) return `<CLOCK+${Math.floor(at / 3_600_000)}h>`;
    if (Math.abs(at - capturedAtMs) >= WALL_CLOCK_WINDOW_MS) return val;
    return `<CLOCK+${Math.round((at - capturedAtMs) / 3_600_000)}h>`;
  }
  if (Array.isArray(val)) return val.map((item) => normalizeValue(item, capturedAtMs));
  if (typeof val === "object") {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(val as Record<string, unknown>).sort()) {
      const v = (val as Record<string, unknown>)[k];
      if (v !== undefined) out[k] = normalizeValue(v, capturedAtMs);
    }
    return out;
  }
  return val;
}

function runSelfTest(): void {
  const now = Date.parse("2026-10-10T00:00:00.000Z");
  const diffOf = (a: unknown, b: unknown) =>
    firstDiff("events", normalizeValue(a, now), normalizeValue(b, now));
  const assertDiff = (label: string, a: unknown, b: unknown) => {
    if (diffOf(a, b) === null) throw new Error(`Self-test FAILED (expected diff): ${label}`);
  };
  const assertSame = (label: string, a: unknown, b: unknown) => {
    const d = diffOf(a, b);
    if (d !== null) throw new Error(`Self-test FAILED (expected equal): ${label}: ${d}`);
  };

  assertDiff("another run id fails", { run: "run:a:1" }, { run: "run:a:2" });
  assertDiff(
    "another node id fails",
    { id: "node:run:x1:tool:a" },
    { id: "node:run:x1:reasoning:a" },
  );
  assertSame("test clock ticks match", "1970-01-01T00:00:00.001Z", "1970-01-01T00:00:00.002Z");
  assertSame(
    "test clock and wall clock are both the server clock",
    "1970-01-01T00:00:00.001Z",
    "2026-10-09T23:59:59.500Z",
  );
  assertDiff(
    "an expiry an hour ahead differs",
    "1970-01-01T01:00:00.002Z",
    "1970-01-01T00:00:00.002Z",
  );
  assertDiff("a recorded time must match", "2026-09-25T00:16:49.066Z", "2026-09-25T00:16:49.000Z");
  assertDiff(
    "clock is not a recorded time",
    "2026-09-25T00:16:49.066Z",
    "1970-01-01T00:00:00.002Z",
  );
  console.log("exact-parity self-test passed (7/7 assertions)");
}

if (selfTest) {
  runSelfTest();
  process.exit(0);
}

// The random part of the runtime-request and plan ids the adapter allocated, in
// order. Rust takes it from the host, as it would from a random source.
function allocatedUuids(node: NodeCapture): string[] {
  const found = JSON.stringify(node.events).matchAll(
    /"(?:runtime-request|plan):[^"]*?(?::|%3A)([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})"/g,
  );
  return [...new Set([...found].map((match) => match[1]!))];
}

// What the server's catalog makes of each model selection the host passed.
function compiledModels(host: ReadonlyArray<HostCall>): Record<string, unknown> {
  const compiled: Record<string, unknown> = {};
  for (const call of host) {
    const selection = (call.input as { modelSelection?: ModelSelection } | null)?.modelSelection;
    if (selection === undefined) continue;
    // Keyed as Rust prints the value: object keys in order.
    compiled[stableJson(selection)] = compileClaudeModelSelection(selection);
  }
  return compiled;
}

const stableJson = (value: unknown): string =>
  Array.isArray(value)
    ? `[${value.map(stableJson).join(",")}]`
    : value !== null && typeof value === "object"
      ? `{${Object.keys(value)
          .sort()
          .map(
            (key) =>
              `${JSON.stringify(key)}:${stableJson((value as Record<string, unknown>)[key])}`,
          )
          .join(",")}}`
      : JSON.stringify(value);

// The server's model catalog decides what a short name such as "haiku" means.
const modelAliases = Object.fromEntries(
  BUNDLED_CLAUDE_MODEL_CATALOG.models.flatMap(({ model }) =>
    [model.slug, ...(model.aliases ?? [])].map((name) => [name, model.slug]),
  ),
);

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

const HOST_METHODS = [
  "ensureThread",
  "resumeThread",
  "applyThreadTitle",
  "startTurn",
  "resumeTurn",
  "compactThread",
  "steerTurn",
  "interruptTurn",
  "respondToRuntimeRequest",
  "readThreadSnapshot",
  "rollbackThread",
  "forkThread",
  "stopTask",
  "stopSubagent",
  "unloadThread",
] as const;

/** One entry per adapter call the host made, in order, with what an allocator returned. */
interface HostCall {
  readonly method: string;
  readonly input: unknown;
  result?: unknown;
  /** Node's call failed; Rust's has to fail too. */
  failed?: boolean;
  /** Set on `openSession` when the session's event stream failed. */
  streamFailed?: boolean;
}

interface NodeCapture {
  readonly events: unknown[];
  readonly host: HostCall[];
  readonly transcript: ProviderReplayTranscript;
}

function tapRuntime<T extends object>(runtime: T, host: HostCall[]): T {
  const out: Record<string, unknown> = { ...(runtime as Record<string, unknown>) };
  for (const method of HOST_METHODS) {
    const original = out[method] as ((input: unknown) => Effect.Effect<unknown>) | undefined;
    if (typeof original !== "function") continue;
    out[method] = (input: unknown) =>
      Effect.suspend(() => {
        const call: HostCall = { method, input };
        host.push(call);
        return original(input).pipe(
          Effect.tap((result) =>
            Effect.sync(() => {
              call.result = result;
            }),
          ),
          Effect.tapCause(() =>
            Effect.sync(() => {
              call.failed = true;
            }),
          ),
        );
      });
  }
  return out as T;
}

function wrapRegistryWithTap<E, R>(
  baseLayer: Layer.Layer<ProviderAdapterRegistry.ProviderAdapterRegistryV2, E, R>,
  captured: unknown[],
  host: HostCall[],
): Layer.Layer<ProviderAdapterRegistry.ProviderAdapterRegistryV2, E, R> {
  return Layer.effect(
    ProviderAdapterRegistry.ProviderAdapterRegistryV2,
    Effect.gen(function* () {
      const base = yield* ProviderAdapterRegistry.ProviderAdapterRegistryV2;
      const getTapped = Effect.fn("ProviderAdapterRegistry.getTapped")(function* (
        instanceId: Parameters<typeof base.get>[0],
      ) {
        const adapter = yield* base.get(instanceId);
        return {
          ...adapter,
          openSession: (openInput: Parameters<typeof adapter.openSession>[0]) =>
            Effect.suspend(() => {
              const open: HostCall = { method: "openSession", input: openInput };
              host.push(open);
              return adapter.openSession(openInput).pipe(Effect.map((rt) => ({ rt, open })));
            }).pipe(
              Effect.map(({ rt, open }) => ({
                ...tapRuntime(rt, host),
                events: rt.events.pipe(
                  Stream.tapError(() =>
                    Effect.sync(() => {
                      open.streamFailed = true;
                    }),
                  ),
                  Stream.tap((ev) =>
                    Effect.sync(() => {
                      captured.push(ev);
                    }),
                  ),
                ),
                ...(rt.subscribeEvents
                  ? {
                      subscribeEvents: (
                        accept: Parameters<NonNullable<typeof rt.subscribeEvents>>[0],
                      ) =>
                        rt.subscribeEvents!(accept).pipe(
                          Effect.map((sub) => ({
                            ...sub,
                            events: sub.events.pipe(
                              Stream.tap((ev) =>
                                Effect.sync(() => {
                                  captured.push(ev);
                                }),
                              ),
                            ),
                          })),
                        ),
                    }
                  : {}),
              })),
            ),
        };
      });
      return {
        ...base,
        get: getTapped,
      };
    }),
  ).pipe(Layer.provide(baseLayer));
}

type Driver = "codex" | "claudeAgent" | "opencode";

/** `fake` is the program Node's real adapter runs; without it Node replays in process. */
async function captureNode(
  driverName: Driver,
  fixtureName: string,
  fake: string | undefined,
): Promise<(NodeCapture & { capturedAtMs: number }) | null> {
  const stored = fake === fakeBin;
  if (stored && nodeCacheDir) {
    const cached = NodePath.join(nodeCacheDir, driverName, `${fixtureName}.json`);
    if (NodeFS.existsSync(cached)) {
      return JSON.parse(NodeFS.readFileSync(cached, "utf8")) as NodeCapture & {
        capturedAtMs: number;
      };
    }
    if (NodeFS.existsSync(NodePath.join(nodeCacheDir, driverName, `${fixtureName}.missing`))) {
      return null;
    }
  }
  const liveCase = LIVE_CASES.find((c) => c.name === fixtureName && c.driver === driverName);
  const fixture = ORCHESTRATOR_REPLAY_FIXTURES.find(
    (f) => f.name === (liveCase?.base ?? fixtureName),
  );
  const provider = fixture?.providers.find((p) => p.driver === driverName);
  // The base recording's own checks do not hold for a case made from it.
  const driver =
    (liveCase === undefined && !cannotStream(driverName, fixtureName)) || provider === undefined
      ? provider
      : { ...provider, assertOutput: () => {} };
  if (!fixture || !driver) {
    if (stored && dumpNodeDir) {
      const p = NodePath.join(dumpNodeDir, driverName, `${fixtureName}.missing`);
      NodeFS.mkdirSync(NodePath.dirname(p), { recursive: true });
      NodeFS.writeFileSync(p, "no fixture");
    }
    return null;
  }
  const scenario = liveCase?.name ?? fixture.name;
  const buildInput = liveCase?.input ?? fixture.buildInput;
  const recordedScenario =
    driver.recordedScenario ?? (liveCase === undefined ? undefined : fixture.name);
  const prepare = (recorded: ProviderReplayTranscript) => {
    const renamed =
      recordedScenario === undefined
        ? recorded
        : renameRecordedThread(recordedScenario, scenario)(recorded);
    const made = liveCase?.script(renamed) ?? renamed;
    return pace(driverName === "codex" && fake !== undefined ? settleChildren(made) : made);
  };
  const events: unknown[] = [];
  const host: HostCall[] = [];
  let transcript: ProviderReplayTranscript | undefined;
  const context = {
    fake: fake ?? "",
    mcp,
    ticking: paceMs > 0,
    dir: NodePath.join(liveDir, driverName, fixtureName),
    record: (setup: Record<string, unknown>) => {
      host.push({ method: "liveSetup", input: setup });
    },
    released: (label: string) => {
      host.push({ method: "gateReleased", input: { label } });
    },
  };
  if (driverName === "codex") {
    const wrapped = {
      ...CodexOrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        replayed: Parameters<
          typeof CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<typeof CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer>[1],
      ) => {
        transcript = replayed;
        return wrapRegistryWithTap(
          fake === undefined
            ? CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer(replayed, opts)
            : (codexRegistryLayer(replayed, { ...context, gate: opts?.replayGate }) as never),
          events,
          host,
        );
      },
    };
    await Effect.runPromise(
      runReplayFixture({
        fixtureName: scenario,
        buildInput,
        driver,
        harness: wrapped,
        materializeWorkspace: (t: ProviderReplayTranscript, ws: string) =>
          Effect.succeed(materializeReplayTranscriptWorkspace(t, ws)),
        transformTranscript: prepare,
      }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
    );
  } else if (driverName === "opencode") {
    const recorded = NodeFS.readFileSync(
      NodePath.join(fixturesDir, fixtureName, "opencode_transcript.ndjson"),
      "utf8",
    );
    // Both harnesses have the same shape; their layer types differ.
    const harness = (recorded.split("\n", 1)[0]!.includes("opencode2-http.sse")
      ? OpenCode2OrchestratorReplayHarness
      : OpenCodeOrchestratorReplayHarness) as unknown as typeof OpenCodeOrchestratorReplayHarness;
    const wrapped = {
      ...harness,
      makeProviderAdapterRegistryLayer: (
        replayed: Parameters<typeof harness.makeProviderAdapterRegistryLayer>[0],
      ) => {
        transcript = replayed;
        return wrapRegistryWithTap(
          harness.makeProviderAdapterRegistryLayer(replayed),
          events,
          host,
        );
      },
    };
    await Effect.runPromise(
      runReplayFixture({
        fixtureName: fixture.name,
        buildInput: fixture.buildInput,
        driver,
        harness: wrapped,
      }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
    );
  } else {
    const wrapped = {
      ...ClaudeOrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        replayed: Parameters<
          typeof ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<
          typeof ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[1],
      ) => {
        transcript = replayed;
        const registry = wrapRegistryWithTap(
          fake === undefined
            ? ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer(replayed, opts)
            : (claudeRegistryLayer(replayed, { ...context, gate: opts?.replayGate }) as never),
          events,
          host,
        );
        if (fake !== undefined) return registry;
        // Which recorded frames the scenario holds back, for the Rust translator.
        return Layer.unwrap(
          Effect.promise(() => gatedLabels(replayed, opts?.replayGate)).pipe(
            Effect.tap((labels) =>
              Effect.sync(() => {
                host.push({ method: "gatedLabels", input: labels });
              }),
            ),
            Effect.as(registry),
          ),
        );
      },
    };
    await Effect.runPromise(
      runReplayFixture({
        fixtureName: scenario,
        buildInput,
        driver,
        harness: wrapped,
        transformTranscript: prepare,
      }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
    );
  }
  if (transcript === undefined) return null;
  const capture = JSON.parse(
    JSON.stringify({ events, host, transcript, capturedAtMs: Date.now() }),
  ) as NodeCapture & { capturedAtMs: number };
  if (stored && dumpNodeDir) {
    const p = NodePath.join(dumpNodeDir, driverName, `${fixtureName}.json`);
    NodeFS.mkdirSync(NodePath.dirname(p), { recursive: true });
    NodeFS.writeFileSync(p, JSON.stringify(capture));
  }
  return capture;
}

const drivers: Array<[Driver, string]> = [];
if (driverFilter === "all" || driverFilter === "codex") {
  drivers.push(["codex", "codex_transcript.ndjson"]);
}
if (driverFilter === "all" || driverFilter === "claudeAgent") {
  drivers.push(["claudeAgent", "claude_transcript.ndjson"]);
}
// Not translated in Rust yet, so only asked for: capture it with --dump-only.
if (driverFilter === "opencode") {
  drivers.push(["opencode", "opencode_transcript.ndjson"]);
}

let exact = 0;
let diffCount = 0;
let noFixture = 0;
let errCount = 0;

const workDir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocean-exact-parity-"));
const scenarioSet = scenarioFilter ? new Set(scenarioFilter.split(",")) : null;
for (const [driverName, fileName] of drivers) {
  const dirs = (
    cases
      ? LIVE_CASES.filter((c) => c.driver === driverName).map((c) => c.name)
      : NodeFS.readdirSync(fixturesDir).filter((d) =>
          NodeFS.existsSync(NodePath.join(fixturesDir, d, fileName)),
        )
  )
    .filter((d) => !scenarioSet || scenarioSet.has(d))
    .sort();
  console.log(`\n=== EXACT RAW PARITY: ${driverName} (${dirs.length} recordings) ===`);
  for (const dir of dirs) {
    try {
      // A scenario that stops making progress must not end the whole run.
      const capture = async (fake: string | undefined) => {
        let deadline: NodeJS.Timeout | undefined;
        return await Promise.race([
          captureNode(driverName, dir, fake),
          new Promise<never>((_, reject) => {
            deadline = setTimeout(() => reject(new Error("Node's side did not finish")), 180_000);
          }),
        ]).finally(() => clearTimeout(deadline));
      };
      const node = await capture(fakeBin);
      if (node === null) {
        console.log(`NO_FIXTURE ${driverName}/${dir}`);
        noFixture++;
        continue;
      }
      if (dumpOnly) {
        console.log(`DUMPED     ${driverName}/${dir} (${node.events.length} events)`);
        exact++;
        continue;
      }
      const txPath = NodePath.join(workDir, "transcript.ndjson");
      const extra: Array<{ method: string; input: unknown }> = [
        { method: "allocatedUuids", input: allocatedUuids(node) },
        { method: "modelAliases", input: modelAliases },
        // Without --pace Node's test clock never moves, so Rust's flush timers must not either.
        ...(paceMs === 0 ? [{ method: "stoppedClock", input: null }] : []),
      ];
      if (live) {
        // Claude is compared with Node's own replay too, captured now: one made
        // with --fake records the setup and releases a second time, out of step.
        const replayed =
          driverName === "claudeAgent" ? ((await capture(undefined)) ?? undefined) : undefined;
        if (replayed !== undefined) {
          extra[0] = { method: "allocatedUuids", input: allocatedUuids(replayed) };
          extra.push({ method: "compiledModels", input: compiledModels(replayed.host) });
        }
        let timedChunks = 0;
        const problems = compareLive({
          replay:
            replayed === undefined
              ? undefined
              : {
                  host: replayed.host,
                  events: replayed.events,
                  script: transcriptToNdjson(replayed.transcript),
                },
          probe: probeBin!,
          driver: driverName,
          withoutStartupSteps: mcp && replayed !== undefined,
          timed: paceMs > 0 ? (count: number) => (timedChunks = count) : undefined,
          dir: NodePath.join(liveDir, driverName, dir),
          host: node.host,
          extra,
          events: node.events,
          normalize: (value) => normalizeValue(value, (replayed ?? node).capturedAtMs),
          normalizeNow: (value) => normalizeValue(value, Date.now()),
          firstDiff,
        });
        if (problems.length === 0) {
          const timing = paceMs > 0 ? `, ${timedChunks} chunks on time` : "";
          const unchecked = cannotStream(driverName, dir)
            ? "; Node's own live-output check cannot pass on Windows and was not run"
            : "";
          console.log(
            `EXACT      ${driverName}/${dir} (${node.events.length} events${timing}${unchecked})`,
          );
          exact++;
        } else {
          console.log(`DIFF       ${driverName}/${dir}: ${problems.join("\n             ")}`);
          diffCount++;
        }
        continue;
      }
      const hostPath = NodePath.join(workDir, "host.json");
      NodeFS.writeFileSync(txPath, transcriptToNdjson(node.transcript));
      NodeFS.writeFileSync(
        hostPath,
        JSON.stringify([...node.host.filter((call) => call.method !== "liveSetup"), ...extra]),
      );
      const rustOut = JSON.parse(
        NodeChildProcess.execFileSync(probeBin!, ["replay-exact", txPath, hostPath], {
          encoding: "utf8",
          maxBuffer: 32 * 1024 * 1024,
        }),
      ) as { events: unknown[] };
      const diff = firstDiff(
        "events",
        normalizeValue(node.events, node.capturedAtMs),
        normalizeValue(rustOut.events, node.capturedAtMs),
      );
      if (diff === null) {
        console.log(`EXACT      ${driverName}/${dir} (${node.events.length} events)`);
        exact++;
      } else {
        console.log(`DIFF       ${driverName}/${dir}: ${diff.slice(0, 600)}`);
        diffCount++;
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      console.log(`ERROR      ${driverName}/${dir}: ${msg.slice(0, 300)}`);
      errCount++;
    }
  }
}
NodeFS.rmSync(workDir, { recursive: true, force: true });

console.log(
  `\nExact parity summary: exact=${exact}, diff=${diffCount}, no_fixture=${noFixture}, error=${errCount}`,
);
process.exitCode = diffCount + errCount > 0 ? 1 : 0;
