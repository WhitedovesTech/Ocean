#!/usr/bin/env node
// Taps raw ProviderAdapterEvent streams emitted by Node's real CodexAdapter and
// ClaudeAdapter (before OrchestratorV2 / EventSink touch them) without modifying
// any existing TypeScript. Compares event-by-event against Rust ocean-providers.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import type { ProviderReplayTranscript } from "@ocean/contracts";
import { materializeReplayTranscriptWorkspace } from "@ocean/provider-testing/replayTranscript";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Stream from "effect/Stream";

import { ClaudeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.testkit.ts";
import { CodexOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.testkit.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../apps/server/testkit/fixtures/index.ts";
import { runReplayFixture } from "../../apps/server/testkit/ProviderReplayFixtures.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const driverArg = (getFlag("--driver") ?? "codex") as "codex" | "claudeAgent";
const scenarioArg = getFlag("--scenario") ?? "simple";
const dumpPath = getFlag("--dump");
const probeBin = getFlag("--probe");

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

function wrapRegistryWithTap<E, R>(
  baseLayer: Layer.Layer<ProviderAdapterRegistry.ProviderAdapterRegistryV2, E, R>,
  captured: unknown[],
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
            adapter.openSession(openInput).pipe(
              Effect.map((rt) => ({
                ...rt,
                events: rt.events.pipe(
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

async function captureRawNodeEvents(
  driverName: "codex" | "claudeAgent",
  fixtureName: string,
): Promise<Array<Record<string, unknown>>> {
  const fixture = ORCHESTRATOR_REPLAY_FIXTURES.find((f) => f.name === fixtureName);
  const driver = fixture?.providers.find((p) => p.driver === driverName);
  if (!fixture || !driver) {
    throw new Error(`No fixture entry for ${driverName}/${fixtureName}`);
  }
  const captured: unknown[] = [];

  if (driverName === "codex") {
    const wrapped = {
      ...CodexOrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        transcript: Parameters<
          typeof CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<typeof CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer>[1],
      ) =>
        wrapRegistryWithTap(
          CodexOrchestratorReplayHarness.makeProviderAdapterRegistryLayer(transcript, opts),
          captured,
        ),
    };
    await Effect.runPromise(
      runReplayFixture({
        fixtureName: fixture.name,
        buildInput: fixture.buildInput,
        driver,
        harness: wrapped,
        materializeWorkspace: (t: ProviderReplayTranscript, ws: string) =>
          Effect.succeed(materializeReplayTranscriptWorkspace(t, ws)),
        ...(driver.recordedScenario === undefined
          ? {}
          : { transformTranscript: renameRecordedThread(driver.recordedScenario, fixture.name) }),
      }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
    );
  } else {
    const wrapped = {
      ...ClaudeOrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        transcript: Parameters<
          typeof ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<
          typeof ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[1],
      ) =>
        wrapRegistryWithTap(
          ClaudeOrchestratorReplayHarness.makeProviderAdapterRegistryLayer(transcript, opts),
          captured,
        ),
    };
    await Effect.runPromise(
      runReplayFixture({
        fixtureName: fixture.name,
        buildInput: fixture.buildInput,
        driver,
        harness: wrapped,
      }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
    );
  }
  return JSON.parse(JSON.stringify(captured)) as Array<Record<string, unknown>>;
}

const rawEvents = await captureRawNodeEvents(driverArg, scenarioArg);
if (dumpPath) {
  NodeFS.mkdirSync(NodePath.dirname(dumpPath), { recursive: true });
  NodeFS.writeFileSync(dumpPath, JSON.stringify(rawEvents, null, 2));
}
console.log(`Captured ${rawEvents.length} raw adapter events for ${driverArg}/${scenarioArg}:`);
for (let i = 0; i < Math.min(rawEvents.length, 25); i++) {
  const e = rawEvents[i]!;
  console.log(`  [${i}] ${String(e.type)}: ${JSON.stringify(e).slice(0, 240)}`);
}
if (probeBin && NodeFS.existsSync(probeBin)) {
  const fileName = driverArg === "codex" ? "codex_transcript.ndjson" : "claude_transcript.ndjson";
  const txPath = NodePath.resolve(
    import.meta.dirname,
    "../../apps/server/testkit/fixtures",
    scenarioArg,
    fileName,
  );
  const rustOut = JSON.parse(
    NodeChildProcess.execFileSync(probeBin, ["replay-exact", txPath], { encoding: "utf8" }),
  ) as { events: Array<Record<string, unknown>> };
  console.log(`\nRust emitted ${rustOut.events.length} events:`);
  for (let i = 0; i < Math.min(rustOut.events.length, 25); i++) {
    const e = rustOut.events[i]!;
    console.log(`  [${i}] ${String(e.type)}: ${JSON.stringify(e).slice(0, 240)}`);
  }
}
