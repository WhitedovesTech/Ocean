#!/usr/bin/env node
// Forks and rewinds an OpenCode conversation on both servers over the same fake,
// and compares where each cut it, turn by turn, a slash command among them.
//
//   node scripts/rust-compare/compare-opencode-rewind-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-rewind");

const stateFile = NodePath.join(run, "opencode-state.json");
const writesFile = NodePath.join(run, "opencode-writes.log");
NodeFS.writeFileSync(
  stateFile,
  JSON.stringify({
    history: true,
    models: [
      {
        id: "gpt-9",
        modelID: "gpt-9",
        providerID: "openai",
        name: "GPT 9",
        capabilities: { tools: true, input: ["text"], output: ["text"] },
        variants: [],
        time: { released: 1_700_000_000_000 },
        cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
        status: "active",
        enabled: true,
        limit: { context: 200_000, output: 8_000 },
      },
    ],
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
  }),
);
const program = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  program,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-opencode.ts")}" "${stateFile}" %*\r\n`,
);

// A rewind goes to a checkpoint, which only a repository has.
const git = (...args: string[]) =>
  NodeChildProcess.execFileSync("git", ["-C", project, ...args], { encoding: "utf8" });
git("init", "-q", "-b", "main");
git("config", "user.name", "Made Up");
git("config", "user.email", "made.up@example.com");
git("commit", "-q", "--allow-empty", "-m", "first");

interface Thread {
  readonly thread: { readonly rollbackFailure?: { readonly message?: string } | null };
  readonly runs: ReadonlyArray<{
    readonly id: string;
    readonly ordinal: number;
    readonly status: string;
  }>;
  readonly checkpoints: ReadonlyArray<{
    readonly id: string;
    readonly scopeId: string;
    readonly appRunOrdinal: number | null;
  }>;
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
      providerInstances: {
        codex: { driver: "codex", enabled: false },
        claudeAgent: { driver: "claudeAgent", enabled: false },
        chat: {
          driver: "opencode",
          enabled: true,
          config: { serverUrl: "", binaryPath: program },
        },
      },
    }),
  );
  NodeFS.writeFileSync(writesFile, "");
  const server = await start(kind, 0);
  const steps: Array<readonly [string, unknown]> = [];
  let seen = 0;
  /** What was cut or forked since the last look, each cut named by its prompt. */
  const cut = () => {
    const lines = NodeFS.readFileSync(writesFile, "utf8")
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line) as Record<string, string>);
    const names = new Map(
      lines.filter((line) => line.write === "sent").map((line) => [line.id, line.text]),
    );
    const added = lines.filter((line) => line.write !== "sent").slice(seen);
    seen += added.length;
    return added
      .filter((line) => ["revert", "commit", "fork"].includes(line.write!))
      .map(({ write, messageID, before }) => {
        const at = messageID ?? before;
        return { write, at: at === undefined ? null : (names.get(at) ?? "not a prompt") };
      });
  };
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${kind} ${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    const dispatch = (command: Json) => call("orchestration.dispatchCommand", command);
    const thread = async (threadId: string) =>
      (await call("orchestration.getThreadProjection", { threadId })) as Thread;
    const waitFor = async (what: string, done: (now: Thread) => boolean) => {
      for (const deadline = Date.now() + 60_000; ; await sleep(200)) {
        const now = await thread("t");
        if (done(now)) return now;
        if (Date.now() > deadline) throw new Error(`no ${what}: ${JSON.stringify(now.runs)}`);
      }
    };
    let message = 0;
    const send = async (text: string, checkpointed = true) => {
      message += 1;
      const ordinal = message;
      await dispatch({
        type: "message.dispatch",
        commandId: `send${message}`,
        threadId: "t",
        messageId: `m${message}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      await waitFor(
        `turn ${ordinal}`,
        (now) =>
          now.runs.some((r) => r.ordinal === ordinal && r.status === "completed") &&
          (!checkpointed || now.checkpoints.some((c) => c.appRunOrdinal === ordinal)),
      );
    };

    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("server.refreshProviders", { instanceId: "chat" });
    await dispatch({
      type: "thread.create",
      commandId: "create",
      threadId: "t",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "chat", model: "openai/gpt-9" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    for (const text of ["one", "two", "/echo three", "four"]) await send(text);

    /** A fork at the end of a turn holds everything up to the next one. */
    const fork = async (name: string, ordinal: number) => {
      const source = (await thread("t")).runs.find((r) => r.ordinal === ordinal);
      await dispatch({
        type: "thread.fork",
        commandId: `fork${ordinal}`,
        sourceThreadId: "t",
        targetThreadId: `forked${ordinal}`,
        sourcePoint: { type: "run", runId: source!.id },
        createdBy: "user",
        creationSource: "web",
      });
      // OpenCode is asked for the fork at its first message; the stand-in
      // answers no turn there, which both servers meet alike.
      await dispatch({
        type: "message.dispatch",
        commandId: `forked${ordinal}`,
        threadId: `forked${ordinal}`,
        messageId: `forked${ordinal}`,
        text: "in the fork",
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      await sleep(5_000);
      steps.push([name, cut()]);
    };
    await fork("a fork after the first turn", 1);
    await fork("a fork just before a command", 2);
    message = 4;
    await send("an early report");
    await fork("a fork just before a turn that took a report first", 4);

    /** Goes back to the end of the turn `ordinal`. */
    const rewind = async (name: string, ordinal: number) => {
      const checkpoint = (await thread("t")).checkpoints.find((c) => c.appRunOrdinal === ordinal)!;
      await dispatch({
        type: "checkpoint.rollback",
        commandId: `rewind${ordinal}`,
        threadId: "t",
        scopeId: checkpoint.scopeId,
        checkpointId: checkpoint.id,
        restoreFiles: false,
      });
      await sleep(5_000);
      const now = await thread("t");
      steps.push([name, { cut: cut(), failure: now.thread.rollbackFailure?.message ?? null }]);
      steps.push([`${name}: the runs listed`, now.runs.map((r) => r.status)]);
    };
    await rewind("a rewind to before the last turn", 3);
    await rewind("a rewind past a command", 1);

    message = 5;
    await send("after", false);
    await sleep(5_000);
    const last = await thread("t");
    steps.push(["a turn after the rewinds", last.runs.at(-1)?.status]);
    steps.push(["its checkpoint", last.checkpoints.some((c) => c.appRunOrdinal === 6)]);
    socket.close();
  } catch (error) {
    // Both lists are still compared, up to where this one stopped.
    steps.push([`stopped: ${error instanceof Error ? error.message : String(error)}`, cut()]);
  } finally {
    if (process.env.DEBUG_NODE || process.env.DEBUG_RUST) {
      console.log(
        server
          .output()
          .split("\n")
          .filter((line) => /opencode|error|cause/i.test(line))
          .slice(-40)
          .join("\n"),
      );
    }
    await server.stop();
  }
  return steps;
}

const node = await see("node");
if (process.env.DEBUG_NODE) console.log(node.map((step) => JSON.stringify(step)).join("\n"));
const rust = await see("rust");
let passed = 0;
let failed = 0;
for (const [index, [name, expected]] of node.entries()) {
  try {
    NodeAssert.ok(!name.startsWith("stopped"), "the Node server did not finish");
    NodeAssert.deepStrictEqual(rust[index], node[index]);
    passed += 1;
    console.log(`SAME    ${name}: ${JSON.stringify(expected)}`);
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(rust[index]?.[0] === name ? rust[index]?.[1] : rust[index])}`,
    );
  }
}
console.log(`OpenCode rewind comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
