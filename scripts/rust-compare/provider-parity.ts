#!/usr/bin/env node
// Captures Node's side and compares the Rust live adapters against it, for every
// Codex and Claude recording, several at a time. Nothing is read from an earlier
// run. Each part runs in a test home of its own (see fake-agents.ts).
//
//   node scripts/rust-compare/provider-parity.ts --bin-dir <cargo debug folder>
//     --work-dir <folder for test homes and logs> [--jobs 2] [--runs 1]
//
// Exits 1 if any recording differs or fails.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, ocean/no-global-process-runtime -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const args = process.argv.slice(2);
const flag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const binDir = flag("--bin-dir");
const workDir = flag("--work-dir");
if (binDir === undefined || workDir === undefined) {
  throw new Error("Usage: provider-parity.ts --bin-dir <debug folder> --work-dir <folder>");
}
const jobs = Number(flag("--jobs") ?? 2);
const runs = Number(flag("--runs") ?? 1);
const program = (name: string) =>
  NodePath.resolve(binDir, process.platform === "win32" ? `${name}.exe` : name);
const fixtures = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");

const parts = (
  [
    ["codex", "codex_transcript.ndjson"],
    ["claudeAgent", "claude_transcript.ndjson"],
  ] as const
).flatMap(([driver, transcript]) => {
  const names = NodeFS.readdirSync(fixtures)
    .filter((name) => NodeFS.existsSync(NodePath.join(fixtures, name, transcript)))
    .sort();
  // Dealt out one at a time, so the slow recordings do not gather in one part.
  return Array.from({ length: jobs }, (_, part) => ({
    driver,
    part,
    scenarios: names.filter((_, index) => index % jobs === part),
  })).filter(({ scenarios }) => scenarios.length > 0);
});

const run = (part: (typeof parts)[number], folder: string) =>
  new Promise<Array<string>>((resolve) => {
    const child = NodeChildProcess.spawn(
      process.execPath,
      [
        NodePath.join(import.meta.dirname, "exact-parity.ts"),
        "--live",
        "--driver",
        part.driver,
        "--scenario",
        part.scenarios.join(","),
        "--probe",
        program("provider_probe"),
        "--fake",
        program("fake_provider"),
        "--work-dir",
        folder,
        "--live-dir",
        NodePath.join(folder, `${part.driver}-${part.part}`),
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
    let output = "";
    child.stdout.on("data", (chunk) => (output += chunk));
    child.stderr.on("data", (chunk) => (output += chunk));
    child.on("close", (code) => {
      NodeFS.writeFileSync(NodePath.join(folder, `${part.driver}-${part.part}.log`), output);
      const lines = output.split("\n");
      const results: Array<string> = [];
      for (const line of lines) {
        if (/^(EXACT|DIFF|ERROR|NO_FIXTURE) /.test(line)) results.push(line.trimEnd());
        else if (line.startsWith("             ")) results[results.length - 1] += `\n${line}`;
      }
      // A part that stopped early must not pass for the recordings it never reached.
      if (results.length !== part.scenarios.length) {
        results.push(
          `ERROR      ${part.driver} part ${part.part}: ${results.length} of ${part.scenarios.length} results, exit ${code}`,
        );
      }
      resolve(results);
    });
  });

let failed = false;
for (let number = 1; number <= runs; number += 1) {
  const started = Date.now();
  const folder = NodePath.resolve(workDir, `parity-${number}`);
  NodeFS.rmSync(folder, { recursive: true, force: true });
  NodeFS.mkdirSync(folder, { recursive: true });
  const waiting = [...parts];
  const results: Array<string> = [];
  await Promise.all(
    Array.from({ length: jobs }, async () => {
      for (let part = waiting.shift(); part !== undefined; part = waiting.shift()) {
        results.push(...(await run(part, folder)));
      }
    }),
  );
  const of = (kind: string) => results.filter((line) => line.startsWith(kind));
  for (const line of [...of("DIFF"), ...of("ERROR"), ...of("NO_FIXTURE")].sort()) {
    console.log(line);
  }
  console.log(
    `Run ${number}: exact=${of("EXACT").length}, diff=${of("DIFF").length}, ` +
      `no_fixture=${of("NO_FIXTURE").length}, error=${of("ERROR").length} ` +
      `in ${Math.round((Date.now() - started) / 1000)} s`,
  );
  if (of("DIFF").length + of("ERROR").length > 0) failed = true;
}
process.exitCode = failed ? 1 : 0;
