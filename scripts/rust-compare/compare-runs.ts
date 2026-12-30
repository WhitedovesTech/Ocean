#!/usr/bin/env node
// Runs recorded Codex and Claude sessions through Node's orchestrator, then
// feeds the same inputs, times and ids to the Rust orchestrator and compares
// every table of the two databases.
//
// Usage: node scripts/rust-compare/compare-runs.ts --probe <orchestrator_probe>
//        [--fixture <name>] [--driver codex|claudeAgent] [--trace] [--keep <dir>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/unsafe-effect-type-assertion -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import type { ProviderReplayTranscript } from "@ocean/contracts";
import { materializeReplayTranscriptWorkspace } from "@ocean/provider-testing/replayTranscript";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import { ClaudeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.testkit.ts";
import { ClaudeProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts";
import { CodexOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.testkit.ts";
import { CodexProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapterSupport.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../apps/server/testkit/fixtures/index.ts";
import { runReplayFixture } from "../../apps/server/testkit/ProviderReplayFixtures.ts";
import { compareDatabases } from "./db-compare.ts";
import { inCommitOrder, installTaps, startRecording, type Recording } from "./run-recorder.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const only = getFlag("--fixture");
const onlyDriver = getFlag("--driver");
const printTrace = args.includes("--trace");
const keep = getFlag("--keep");
const probe = getFlag("--probe");
/** Records and compares each selection this many times, to catch a flaky order. */
const repeat = Number(getFlag("--repeat") ?? 1);
/**
 * The race of a turn that completes while its Stop waits: the run's loop is
 * told the turn completed, though a Stop was asked for. The fixture's own
 * assertions expect an interrupted turn, so they are not checked.
 */
const turnCompletes = args.includes("--turn-completes");
if (turnCompletes) process.env["RUST_COMPARE_TURN_COMPLETES"] = "1";
if (!printTrace && (probe === undefined || !NodeFS.existsSync(probe))) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}

// One provider event is one write. Batching only groups writes into transactions.
process.env["OCEAN_PROVIDER_COMMIT_BATCHING"] ??= "false";
installTaps();
// Claude's live command output is tailed only where the process has a user id,
// so on Windows the replay is given one, as on Linux and macOS.
process.getuid ??= () => 1000;

const CAPABILITIES = {
  codex: CodexProviderCapabilities,
  claudeAgent: ClaudeProviderCapabilities,
} as const;

const HARNESSES = {
  codex: CodexOrchestratorReplayHarness,
  claudeAgent: ClaudeOrchestratorReplayHarness,
} as const;

function renameRecordedThread(recorded: string, scenario: string) {
  return (transcript: ProviderReplayTranscript): ProviderReplayTranscript =>
    JSON.parse(
      JSON.stringify(transcript).replaceAll(
        `"Replay fixture: ${recorded}"`,
        `"Replay fixture: ${scenario}"`,
      ),
    ) as ProviderReplayTranscript;
}

async function recordRun(
  fixtureName: string,
  driverName: keyof typeof HARNESSES,
  databasePath: string,
): Promise<{ recording: Recording; failure?: string }> {
  const fixture = ORCHESTRATOR_REPLAY_FIXTURES.find((entry) => entry.name === fixtureName)!;
  const driver = fixture.providers.find((entry) => entry.driver === driverName)!;
  const recording = startRecording(databasePath);
  const run = runReplayFixture({
    fixtureName: fixture.name,
    buildInput: fixture.buildInput,
    driver,
    harness: HARNESSES[driverName] as typeof CodexOrchestratorReplayHarness,
    materializeWorkspace: (transcript: ProviderReplayTranscript, workspace: string) =>
      Effect.succeed(materializeReplayTranscriptWorkspace(transcript, workspace)),
    ...(driver.recordedScenario === undefined
      ? {}
      : { transformTranscript: renameRecordedThread(driver.recordedScenario, fixture.name) }),
  });
  try {
    await Effect.runPromise(
      run.pipe(Effect.provide(NodeCrypto.layerSecureRandom)) as Effect.Effect<unknown>,
    );
    inCommitOrder(recording);
    return { recording };
  } catch (error) {
    return { recording, failure: String(error).slice(0, 600) };
  }
}

/** A database with the current schema and no rows. */
async function migratedDatabase(path: string): Promise<void> {
  const layer = SqlitePersistence.layerFromPath(path).pipe(Layer.provide(NodeServices.layer));
  await Effect.runPromise(Effect.void.pipe(Effect.provide(layer), Effect.scoped));
}

function replayRust(
  fixtureName: string,
  driverName: keyof typeof HARNESSES,
  recording: Recording,
  databasePath: string,
  tracePath: string,
) {
  const driver = ORCHESTRATOR_REPLAY_FIXTURES.find(
    (entry) => entry.name === fixtureName,
  )!.providers.find((entry) => entry.driver === driverName)!;
  NodeFS.writeFileSync(
    tracePath,
    JSON.stringify({
      ...recording,
      // The replay harness's own setting for how replies stream.
      streamingMode: "turn",
      providers: {
        [driver.modelSelection.instanceId]: {
          driver: driverName,
          capabilities: CAPABILITIES[driverName],
        },
      },
    }),
  );
  const output = NodeChildProcess.execFileSync(probe!, [databasePath, tracePath], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"],
  });
  return JSON.parse(output) as { computed: number; verbatim: number; unsupported: string[] };
}

function summarise(recording: Recording): string {
  return recording.entries
    .map((entry) =>
      entry.kind === "commit"
        ? `  commit[${entry.origin}] ${entry.method}: ${entry.events
            .map((event) => (event as { type: string }).type)
            .join(" ")}${
            entry.effects.length === 0
              ? ""
              : ` +effects ${entry.effects
                  .map((effect) => (effect as { request: { type: string } }).request.type)
                  .join(" ")}`
          }`
        : `${entry.kind} ${
            entry.kind === "command"
              ? (entry.data["command"] as { type: string }).type
              : entry.kind === "ingest"
                ? (entry.data["input"] as { event: { type: string } }).event.type
                : ""
          }`,
    )
    .join("\n");
}

async function main(): Promise<void> {
  const root = keep ?? NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "oruns-"));
  NodeFS.mkdirSync(root, { recursive: true });
  const selected = ORCHESTRATOR_REPLAY_FIXTURES.flatMap((fixture) =>
    fixture.providers
      .filter((provider) => provider.driver === "codex" || provider.driver === "claudeAgent")
      .map((provider) => ({
        fixture: fixture.name,
        driver: provider.driver as keyof typeof HARNESSES,
      })),
  ).filter(
    (entry) =>
      (only === undefined || only.split(",").includes(entry.fixture)) &&
      (onlyDriver === undefined || entry.driver === onlyDriver),
  );
  const runs = Array.from({ length: repeat }, () => selected).flat();
  const base = NodePath.join(root, "base.sqlite");
  NodeFS.rmSync(base, { force: true });
  await migratedDatabase(base);
  let exact = 0;
  for (const { fixture, driver } of runs) {
    const name = `${fixture}-${driver}`;
    const nodeDb = NodePath.join(root, `${name}-node.sqlite`);
    const rustDb = NodePath.join(root, `${name}-rust.sqlite`);
    for (const file of [nodeDb, rustDb]) {
      for (const suffix of ["", "-wal", "-shm"]) NodeFS.rmSync(`${file}${suffix}`, { force: true });
    }
    NodeFS.copyFileSync(base, rustDb);
    const { recording, failure } = await recordRun(fixture, driver, nodeDb);
    if (failure !== undefined && !turnCompletes) {
      console.log(`FAILED ${driver}/${fixture}: Node's replay failed: ${failure}`);
      continue;
    }
    if (printTrace) {
      console.log(summarise(recording));
      continue;
    }
    let result: ReturnType<typeof replayRust>;
    try {
      result = replayRust(fixture, driver, recording, rustDb, NodePath.join(root, `${name}.json`));
    } catch (error) {
      const err = error as { status?: number | null; stderr?: string; stdout?: string };
      const stderr = err.stderr?.trim();
      const stdout = err.stdout?.trim();
      const detail = [
        String(error),
        stderr ? `stderr:\n${stderr}` : "",
        stdout ? `stdout:\n${stdout}` : "",
      ]
        .filter(Boolean)
        .join("\n");
      console.log(`DIFFER ${driver}/${fixture}: ${detail}`);
      continue;
    }
    const compared = compareDatabases(nodeDb, rustDb, {
      // The replay's workspace is not a stored project.
      skip: new Set(["projection_projects", "effect_sql_migrations"]),
      // The effect worker's progress is not the orchestrator's decision.
      columns: {
        orchestration_v2_effect_outbox: [
          "effect_id",
          "command_id",
          "thread_id",
          "effect_type",
          "payload_json",
        ],
      },
    });
    const problems = [...result.unsupported, ...compared.problems];
    if (problems.length === 0) exact += 1;
    console.log(
      `${problems.length === 0 ? "exact " : "DIFFER"} ${driver}/${fixture}: ${compared.events} events, ${result.computed} commits computed by Rust, ${result.verbatim} stored as Node made them`,
    );
    for (const problem of problems.slice(0, 8)) console.log(`    ${problem.slice(0, 500)}`);
  }
  console.log(`\n${exact}/${runs.length} recordings exact`);
  if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
}

await main();
