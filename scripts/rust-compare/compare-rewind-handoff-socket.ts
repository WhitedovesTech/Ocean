#!/usr/bin/env node
// A chat whose first turn never started moves to another agent, and the
// conversation is then rewound to where that agent took over. Runs on the Node
// server and on the Rust server, with stand-in Codex and Claude Code.
//
//   node scripts/rust-compare/compare-rewind-handoff-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { canonical, compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep, args } = openWorkspace("rewind-handoff");

NodeChildProcess.execFileSync("git", ["init", "-q", "-b", "main"], { cwd: project });

const module = (name: string) =>
  JSON.stringify(NodePath.join(import.meta.dirname, name).replaceAll("\\", "/"));
// Codex that answers everything but refuses to open a conversation.
const codex = NodePath.join(run, "codex.mjs");
NodeFS.writeFileSync(
  codex,
  `import * as child from "node:child_process";
import * as readline from "node:readline";
const inner = child.spawn(process.execPath, [${module("fake-codex.mjs")}, ...process.argv.slice(2)], {
  stdio: ["pipe", "pipe", "inherit"],
});
inner.stdout.pipe(process.stdout);
inner.on("exit", (code) => process.exit(code ?? 1));
for await (const line of readline.createInterface({ input: process.stdin })) {
  let request;
  try {
    request = JSON.parse(line);
  } catch {}
  if (request?.method === "thread/start") {
    // Late enough that the snapshot taken meanwhile is done on either server.
    setTimeout(() => {
      process.stdout.write(
        JSON.stringify({ id: request.id, error: { code: -32000, message: "no turn today" } }) + "\\n",
      );
    }, 3_000);
  } else {
    inner.stdin.write(line + "\\n");
  }
}
inner.stdin.end();
`,
);
const codexCommand = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(codexCommand, `@echo off\r\n"${process.execPath}" "${codex}" %*\r\n`);
const claude = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const claudeCommand = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(claudeCommand, `@echo off\r\n"${process.execPath}" "${claude}" %*\r\n`);

interface Seen {
  readonly thread: Json;
  readonly runs: ReadonlyArray<Json & { readonly status: string; readonly ordinal: number }>;
  readonly messages: ReadonlyArray<Json>;
  readonly checkpoints: ReadonlyArray<
    Json & {
      readonly id: string;
      readonly scopeId: string;
      readonly status: string;
      readonly ordinalWithinScope: number;
      readonly appRunOrdinal: number | null;
      readonly runId: string | null;
    }
  >;
  readonly contextHandoffs: ReadonlyArray<Json & { readonly delivery?: Json }>;
  readonly providerThreads: ReadonlyArray<Json>;
}

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providers: {
        codex: { binaryPath: codexCommand },
        claudeAgent: { binaryPath: kind === "node" ? claude : claudeCommand },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) =>
      (
        (await socket.call(tag, payload)) as {
          exit: { _tag: string; value?: unknown; cause?: unknown };
        }
      ).exit;
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    const command = async (payload: Json) => {
      const exit = await call("orchestration.dispatchCommand", payload);
      return exit._tag === "Success" ? "accepted" : exit.cause;
    };
    await command({
      type: "thread.create",
      commandId: "create",
      threadId: "t",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    const seen = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "t" })).value as Seen;
    /** Until nothing is under way and nothing more is stored. */
    const settled = async () => {
      let before = "";
      let same = 0;
      for (let tries = 0; tries < 300 && same < 8; tries += 1) {
        const now = await seen();
        // A finished run's snapshot follows it, by seconds on a busy computer.
        const busy = now.runs.some(
          (one) =>
            ["preparing", "queued", "starting", "running", "waiting"].includes(one.status) ||
            (one.status === "completed" && one.checkpointId === null),
        );
        const text = JSON.stringify(now);
        same = !busy && text === before ? same + 1 : 0;
        before = text;
        await sleep(250);
      }
    };
    const send = async (messageId: string, text: string, model?: Json) => {
      const answered = await command({
        type: "message.dispatch",
        commandId: messageId,
        threadId: "t",
        messageId,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        ...(model === undefined ? {} : { modelSelection: model }),
        createdBy: "user",
        creationSource: "web",
      });
      steps.push([`send ${messageId}`, answered]);
      await settled();
    };
    const record = async (name: string) => {
      const now = await seen();
      steps.push([
        name,
        {
          failure: (now.thread.rollbackFailure as Json | null)?.message ?? null,
          runs: now.runs.map((one) => [one.ordinal, one.status, one.checkpointId !== null]),
          messages: now.messages.map((one) => [one.role, one.text]),
          checkpoints: now.checkpoints.map((one) => [
            one.ordinalWithinScope,
            one.appRunOrdinal,
            one.runId === null,
            one.status,
          ]),
          handoffs: now.contextHandoffs.map((one) => [
            one.strategy,
            one.status,
            one.delivery?.status ?? null,
          ]),
          providerThreads: now.providerThreads.map((one) => [
            one.driver,
            one.firstRunOrdinal,
            one.lastRunOrdinal,
          ]),
        },
      ]);
    };

    await send("m1", "Start on this");
    await record("the first agent refused the turn");
    await send("m2", "Carry on", { instanceId: "claudeAgent", model: "claude-sonnet-4-6" });
    await record("another agent took it over");

    const baseline = (await seen()).checkpoints.find(
      (one) => one.appRunOrdinal === null && one.runId === null && one.ordinalWithinScope > 0,
    );
    steps.push(["a baseline stands between the two", baseline !== undefined]);
    if (baseline === undefined) return steps;
    const rewind = async (name: string, restoreFiles: boolean) => {
      steps.push([
        name,
        await command({
          type: "checkpoint.rollback",
          commandId: name,
          threadId: "t",
          checkpointId: baseline.id,
          scopeId: baseline.scopeId,
          restoreFiles,
          createdBy: "user",
          creationSource: "web",
        }),
      ]);
      await settled();
      await record(`${name}: after`);
    };
    await rewind("rewind there, files too", true);
    await rewind("rewind there, the conversation only", false);
    await send("m3", "Carry on again");
    await record("the next turn is told the history again");
    return steps;
  } finally {
    await server.stop();
  }
}

const node = await see("node");
const rust = await see("rust");

// Two older differences, each pinned to exactly that: Rust's dispatch errors
// carry no nested cause, and its thread view also lists the stored snapshot of
// the turn that was rewound away, which Node's view leaves out.
type Failure = { readonly error: Json & { readonly cause?: Json; readonly detail?: string } };
const KNOWN: ReadonlyArray<[string, (node: never) => unknown]> = [
  [
    "rewind there, files too",
    (failures: ReadonlyArray<Failure>) =>
      failures.map((failure) => {
        const { cause, ...error } = failure.error;
        const plain = cause?.name === "OrchestratorDispatchError" && cause.cause === error.detail;
        return plain ? { ...failure, error } : failure;
      }),
  ],
  [
    "the next turn is told the history again",
    (seen: { readonly checkpoints: ReadonlyArray<unknown> }) => ({
      ...seen,
      checkpoints: seen.checkpoints.toSpliced(1, 0, [1, null, true, "ready"]),
    }),
  ],
];
for (const [name, asRust] of KNOWN) {
  const at = node.findIndex(([step]) => step === name);
  if (at === -1 || rust[at]?.[0] !== name) continue;
  if (canonical(asRust(node[at]![1] as never)) !== canonical(rust[at]![1])) continue;
  console.log(`KNOWN ${name}`);
  node.splice(at, 1);
  rust.splice(at, 1);
}
process.exitCode = compareSteps("rewind-handoff", node, rust, args.includes("--show")) ? 1 : 0;
