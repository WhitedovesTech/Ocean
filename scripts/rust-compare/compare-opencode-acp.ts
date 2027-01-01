// Compares Node's OpenCode 2 and ACP replay fixtures against Rust's
// `opencode_acp_probe` binary, reporting exact matches and real differences.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison script.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const probeIdx = args.indexOf("--probe");
const probeBin = probeIdx >= 0 ? args[probeIdx + 1] : undefined;
if (!probeBin || !NodeFS.existsSync(probeBin)) {
  throw new Error(`Missing --probe binary: ${probeBin ?? "<unset>"}`);
}

const fixturesDir = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");

const openCodeFixtures = NodeFS.readdirSync(fixturesDir)
  .filter((name) => name.startsWith("opencode2_"))
  .filter((name) =>
    NodeFS.existsSync(NodePath.join(fixturesDir, name, "opencode_transcript.ndjson")),
  )
  .sort();

const acpFixtures = NodeFS.readdirSync(fixturesDir)
  .filter((name) => name.startsWith("acp_"))
  .filter((name) =>
    NodeFS.existsSync(NodePath.join(fixturesDir, name, "registry_transcript.ndjson")),
  )
  .sort();

interface OpenCodeProbeOutput {
  terminal: string | null;
  eventCount: number;
  modelCount: number;
  events: Array<Record<string, any>>;
  models: Array<Record<string, any>>;
}

interface AcpProbeOutput {
  assistantText: string;
  reasoningText: string;
  toolCount: number;
  questions: Array<Record<string, any>>;
  models: Array<Record<string, any>>;
  stopReason: string;
}

function runProbe<T>(cmd: string, transcriptPath: string): T {
  const out = NodeChildProcess.execFileSync(probeBin!, [cmd, transcriptPath], {
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  return JSON.parse(out) as T;
}

let passed = 0;
let differed = 0;
const diffs: string[] = [];

console.log("=== OpenCode 2 recordings ===");
for (const name of openCodeFixtures) {
  const transcriptPath = NodePath.join(fixturesDir, name, "opencode_transcript.ndjson");
  const lines = NodeFS.readFileSync(transcriptPath, "utf8")
    .split("\n")
    .filter((l) => l.trim().length > 0)
    .map((l) => JSON.parse(l));
  const rust = runProbe<OpenCodeProbeOutput>("replay-opencode2", transcriptPath);

  const expectedTerminal = lines.some(
    (l) => l.type === "emit_inbound" && l.frame?.event?.type === "session.execution.succeeded",
  )
    ? "completed"
    : lines.some(
          (l) =>
            l.type === "emit_inbound" && l.frame?.event?.type === "session.execution.interrupted",
        )
      ? "interrupted"
      : lines.some(
            (l) => l.type === "emit_inbound" && l.frame?.event?.type === "session.execution.failed",
          )
        ? "failed"
        : null;

  const expectedTexts = new Set(
    lines
      .filter((l) => l.type === "emit_inbound" && l.frame?.event?.type === "session.text.ended")
      .map((l) => String(l.frame.event.data?.text ?? "")),
  );
  const rustTexts = new Set(
    rust.events
      .filter(
        (e) =>
          e.type === "turn_item.updated" &&
          e.turnItem?.type === "assistant_message" &&
          e.turnItem?.streaming === false,
      )
      .map((e) => String(e.turnItem?.text ?? "")),
  );
  const expectedPerms = lines.filter(
    (l) => l.type === "emit_inbound" && l.frame?.event?.type === "permission.asked",
  ).length;
  const rustPerms = rust.events.filter(
    (e) =>
      e.type === "runtime_request.updated" &&
      e.runtimeRequest?.status === "pending" &&
      e.runtimeRequest?.kind !== "user_input",
  ).length;
  const expectedForms = lines.filter(
    (l) => l.type === "emit_inbound" && l.frame?.event?.type === "form.created",
  ).length;
  const rustForms = rust.events.filter(
    (e) =>
      e.type === "runtime_request.updated" &&
      e.runtimeRequest?.status === "pending" &&
      e.runtimeRequest?.kind === "user_input",
  ).length;

  const problems: string[] = [];
  if (expectedTerminal !== null && rust.terminal !== expectedTerminal) {
    problems.push(`terminal expected=${expectedTerminal} rust=${rust.terminal}`);
  }
  for (const t of expectedTexts) {
    if (t.length > 0 && !rustTexts.has(t)) {
      problems.push(`missing completed assistant text (${t.length} chars)`);
    }
  }
  if (rustPerms !== expectedPerms) {
    problems.push(`permissions expected=${expectedPerms} rust=${rustPerms}`);
  }
  if (rustForms !== expectedForms) {
    problems.push(`forms expected=${expectedForms} rust=${rustForms}`);
  }

  if (problems.length === 0) {
    passed++;
    console.log(
      `PASS ${name}: events=${rust.eventCount} models=${rust.modelCount} terminal=${rust.terminal} perms=${rustPerms} forms=${rustForms}`,
    );
  } else {
    differed++;
    const msg = `DIFF ${name}: ${problems.join("; ")}`;
    diffs.push(msg);
    console.log(msg);
  }
}

console.log("\n=== ACP recordings ===");
for (const name of acpFixtures) {
  const transcriptPath = NodePath.join(fixturesDir, name, "registry_transcript.ndjson");
  const lines = NodeFS.readFileSync(transcriptPath, "utf8")
    .split("\n")
    .filter((l) => l.trim().length > 0)
    .map((l) => JSON.parse(l));
  const rust = runProbe<AcpProbeOutput>("replay-acp", transcriptPath);

  const expectedText = lines
    .filter(
      (l) =>
        l.type === "emit_inbound" &&
        l.frame?.method === "session/update" &&
        l.frame?.params?.update?.sessionUpdate === "agent_message_chunk",
    )
    .map((l) => String(l.frame.params.update.content?.text ?? ""))
    .join("");
  const expectedElicits = lines.filter(
    (l) => l.type === "emit_inbound" && l.frame?.method === "elicitation/create",
  ).length;

  const problems: string[] = [];
  if (rust.assistantText !== expectedText) {
    problems.push(
      `assistantText mismatch expected=${JSON.stringify(expectedText)} rust=${JSON.stringify(rust.assistantText)}`,
    );
  }
  if (rust.questions.length < expectedElicits) {
    problems.push(
      `elicitation questions expected>=${expectedElicits} rust=${rust.questions.length}`,
    );
  }
  if (problems.length === 0) {
    passed++;
    console.log(
      `PASS ${name}: assistantText=${JSON.stringify(rust.assistantText)} questions=${rust.questions.length} stopReason=${rust.stopReason}`,
    );
  } else {
    differed++;
    const msg = `DIFF ${name}: ${problems.join("; ")}`;
    diffs.push(msg);
    console.log(msg);
  }
}

console.log(`\nSummary: ${passed} passed, ${differed} differed`);
if (differed > 0) {
  process.exitCode = 1;
}
