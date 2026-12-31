#!/usr/bin/env node
// Compares Rust ocean-providers normalized replay outputs against Node's
// CodexOrchestratorReplayHarness and ClaudeOrchestratorReplayHarness across
// recorded scenarios (recordings only: never spawns a real Codex or Claude CLI).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import { type ProviderReplayTranscript } from "@ocean/contracts";
import * as Effect from "effect/Effect";

import { ClaudeOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.testkit.ts";
import { CodexOrchestratorReplayHarness } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapter.testkit.ts";
import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../apps/server/testkit/fixtures/index.ts";
import { runReplayFixture } from "../../apps/server/testkit/ProviderReplayFixtures.ts";
import { materializeReplayTranscriptWorkspace } from "@ocean/provider-testing/replayTranscript";
import { runInTestHome } from "./fake-agents.ts";
import { cannotStream } from "./live-providers.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const probeBin = getFlag("--probe");
const driverFilter = getFlag("--driver") ?? "all";
const scenarioFilter = getFlag("--scenario");
if (!probeBin || !NodeFS.existsSync(probeBin)) {
  throw new Error(`Missing --probe binary: ${probeBin ?? "<unset>"}`);
}
const probePath: string = probeBin;
const fixturesDir = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");

interface RustReplayEvent {
  type: string;
  driver?: string;
  role?: string;
  text?: string;
  streaming?: boolean;
  itemType?: string;
  status?: string;
  kind?: string;
  toModel?: string;
  subagentId?: string;
}

interface RustReplayOutput {
  provider: string;
  protocol: string;
  scenario: string;
  eventCount: number;
  events: RustReplayEvent[];
  warnings: unknown[];
}

function runRustReplay(transcriptPath: string): RustReplayOutput {
  const raw = NodeChildProcess.execFileSync(probePath, ["replay", transcriptPath], {
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  return JSON.parse(raw) as RustReplayOutput;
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

function summarizeRust(events: RustReplayEvent[]) {
  const assistantTexts = new Set<string>();
  const userTexts = new Set<string>();
  let terminalStatus: string | null = null;
  let pendingRequests = 0;
  let subagents = 0;
  let modelReroutes = 0;
  let reverted = false;
  let backgroundWork = 0;
  let unknowns = 0;
  const itemTypes = new Set<string>();

  for (const ev of events) {
    if (ev.type === "message.updated" && ev.streaming === false && ev.text) {
      if (ev.role === "assistant") assistantTexts.add(ev.text);
      if (ev.role === "user") userTexts.add(ev.text);
    }
    if (ev.type === "turn_item.updated" && ev.itemType) {
      itemTypes.add(ev.itemType);
    }
    if (ev.type === "turn.terminal" && ev.status) {
      terminalStatus = ev.status;
    }
    if (ev.type === "runtime_request.updated" && ev.status === "pending") {
      pendingRequests += 1;
    }
    if (ev.type === "subagent.updated") {
      subagents += 1;
    }
    if (ev.type === "thread_model_selection.updated") {
      modelReroutes += 1;
    }
    if (ev.type === "thread.reverted") {
      reverted = true;
    }
    if (ev.type === "background_work.updated") {
      backgroundWork += 1;
    }
    if (ev.type === "unknown.message") {
      unknowns += 1;
    }
  }
  return {
    assistantTexts: [...assistantTexts],
    userTexts: [...userTexts],
    terminalStatus,
    pendingRequests,
    subagents,
    modelReroutes,
    reverted,
    backgroundWork,
    unknowns,
    itemTypes: [...itemTypes].sort(),
  };
}

function summarizeNodeProjection(
  projection: {
    runs: ReadonlyArray<{ status: string }>;
    messages: ReadonlyArray<{ role: string; text: string }>;
    turnItems: ReadonlyArray<{ type: string }>;
    subagents: ReadonlyArray<unknown>;
    runtimeRequests: ReadonlyArray<unknown>;
  },
  runCount: number,
) {
  const lastRun = projection.runs.at(-1);
  const assistantMessages = projection.messages
    .filter((m) => m.role === "assistant" && m.text.length > 0)
    .map((m) => m.text);
  const userMessages = projection.messages
    .filter((m) => m.role === "user" && m.text.length > 0)
    .map((m) => m.text);
  const itemTypes = [...new Set(projection.turnItems.map((i) => i.type))].sort();
  return {
    runCount,
    lastRunStatus: lastRun?.status ?? null,
    assistantMessages,
    userMessages,
    itemTypes,
    subagentCount: projection.subagents.length,
    runtimeRequestCount: projection.runtimeRequests.length,
  };
}

async function runSingle(
  driverName: "codex" | "claudeAgent",
  fixtureName: string,
  transcriptFileName: string,
) {
  const fixture = ORCHESTRATOR_REPLAY_FIXTURES.find((f) => f.name === fixtureName);
  const provider = fixture?.providers.find((p) => p.driver === driverName);
  const driver =
    provider !== undefined && cannotStream(driverName, fixtureName)
      ? { ...provider, assertOutput: () => {} }
      : provider;
  const transcriptPath = NodePath.join(fixturesDir, fixtureName, transcriptFileName);
  if (!NodeFS.existsSync(transcriptPath)) {
    return { status: "missing", detail: "transcript file missing" };
  }
  const rustOut = runRustReplay(transcriptPath);
  const rustSum = summarizeRust(rustOut.events);

  if (!fixture || !driver) {
    return {
      status: rustOut.warnings.length === 0 ? "rust_only_ok" : "unknown_warn",
      detail: `rustEvents=${rustOut.eventCount} warnings=${rustOut.warnings.length} term=${rustSum.terminalStatus ?? "none"}`,
    };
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
                  transformTranscript: renameRecordedThread(driver.recordedScenario, fixture.name),
                }),
          }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
        )
      : await Effect.runPromise(
          runReplayFixture({
            fixtureName: fixture.name,
            buildInput: fixture.buildInput,
            driver,
            harness: ClaudeOrchestratorReplayHarness,
          }).pipe(Effect.provide(NodeCrypto.layerSecureRandom)),
        );
  const rootProj = [...result.projections.values()][0];
  if (!rootProj) {
    return { status: "different", detail: "Node produced no root projection" };
  }
  const nodeSum = summarizeNodeProjection(rootProj, rootProj.runs.length);

  const diffs: string[] = [];
  if (
    nodeSum.lastRunStatus !== null &&
    rustSum.terminalStatus !== null &&
    nodeSum.lastRunStatus !== rustSum.terminalStatus
  ) {
    diffs.push(`terminal: node=${nodeSum.lastRunStatus} rust=${rustSum.terminalStatus}`);
  }
  if (nodeSum.assistantMessages.length > 0) {
    const joinedRust = rustSum.assistantTexts.join("\n");
    for (const msg of nodeSum.assistantMessages) {
      const trimmed = msg.trim();
      if (trimmed.length > 0 && !joinedRust.includes(trimmed.slice(0, 40))) {
        diffs.push(`assistant text mismatch: missing "${trimmed.slice(0, 40)}"`);
      }
    }
  }
  if (nodeSum.subagentCount > 0 && rustSum.subagents === 0) {
    diffs.push(`subagents: node=${nodeSum.subagentCount} rust=0`);
  }
  if (nodeSum.runtimeRequestCount > 0 && rustSum.pendingRequests === 0) {
    diffs.push(`runtimeRequests: node=${nodeSum.runtimeRequestCount} rust=0`);
  }
  if (rustSum.unknowns > 0) {
    diffs.push(`unknowns=${rustSum.unknowns}`);
  }
  const nodeEventCount = result.domainEvents.length;
  const dbHint = `nodeEvents=${nodeEventCount} nodeRuns=${nodeSum.runCount} nodeStatus=${nodeSum.lastRunStatus ?? "none"} nodeItems=${rootProj.turnItems.length} rustEvents=${rustOut.eventCount} rustTerm=${rustSum.terminalStatus ?? "none"}`;
  return {
    status: diffs.length === 0 ? "equal" : "different",
    detail: diffs.length === 0 ? dbHint : `${diffs.join("; ")} (${dbHint})`,
  };
}

const drivers: Array<["codex" | "claudeAgent", string]> = [];
if (driverFilter === "all" || driverFilter === "codex") {
  drivers.push(["codex", "codex_transcript.ndjson"]);
}
if (driverFilter === "all" || driverFilter === "claudeAgent") {
  drivers.push(["claudeAgent", "claude_transcript.ndjson"]);
}

let equal = 0;
let different = 0;
let rustOnly = 0;
let failed = 0;

for (const [driverName, fileName] of drivers) {
  const dirs = NodeFS.readdirSync(fixturesDir)
    .filter((d) => NodeFS.existsSync(NodePath.join(fixturesDir, d, fileName)))
    .filter((d) => !scenarioFilter || d === scenarioFilter)
    .sort();
  console.log(`\n=== ${driverName} (${dirs.length} recordings) ===`);
  for (const dir of dirs) {
    try {
      const res = await runSingle(driverName, dir, fileName);
      console.log(`${res.status.toUpperCase().padEnd(12)} ${driverName}/${dir}: ${res.detail}`);
      if (res.status === "equal") equal++;
      else if (res.status === "rust_only_ok") rustOnly++;
      else different++;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      console.log(`ERROR        ${driverName}/${dir}: ${msg.slice(0, 180)}`);
      failed++;
    }
  }
}

console.log(
  `\nProvider replay comparison: equal=${equal}, rust_only_ok=${rustOnly}, different=${different}, error=${failed} (driver=${driverFilter}).`,
);
