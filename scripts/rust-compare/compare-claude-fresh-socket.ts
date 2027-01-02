#!/usr/bin/env node
// Starts fresh sessions in a chat with a stand-in Claude Code, and compares the
// runs, sessions and rows both servers keep and whether Claude was resumed.
//
//   node scripts/rust-compare/compare-claude-fresh-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-fresh");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

const SENDS = [
  ["first", false],
  ["a fresh start", true],
  ["after it", false],
  ["another fresh start", true],
  // The next one waits behind it, and the one after that follows the new session.
  ["take your time", false],
  ["a fresh start that waited", true],
  ["after the one that waited", false],
] as const;

interface Thread {
  readonly runs: ReadonlyArray<Json & { readonly status: string; readonly ordinal: number }>;
  readonly turnItems: ReadonlyArray<Json>;
  readonly providerThreads: ReadonlyArray<Json>;
  readonly providerSessions: ReadonlyArray<Json>;
}

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  const log = NodePath.join(run, `${kind}.log`);
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providers: { codex: { enabled: false } },
      providerInstances: {
        claudeAgent: {
          driver: "claudeAgent",
          // The Agent SDK runs a script with Node itself; Rust starts the command file.
          config: { binaryPath: kind === "node" ? script : wrapper },
          environment: [{ name: "FAKE_AGENT_LOG", value: log, sensitive: false }],
        },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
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
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "create",
      threadId: "fresh",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-4-6" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    let seen = 0;
    for (const [index, [text, freshContext]] of SENDS.entries()) {
      await call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: `send${index}`,
        threadId: "fresh",
        messageId: `m${index}`,
        text,
        attachments: [],
        ...(freshContext ? { freshContext } : {}),
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      // The slow turn is left running, so what follows it waits in the queue.
      if (text === "take your time") {
        await sleep(1_000);
        continue;
      }
      let thread: Thread;
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", {
          threadId: "fresh",
        })) as Thread;
        const status = thread.runs.find((entry) => entry.ordinal === index + 1)?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) break;
      }
      await sleep(1_000);
      thread = (await call("orchestration.getThreadProjection", { threadId: "fresh" })) as Thread;
      steps.push([`${text}: runs`, thread.runs.map((entry) => [entry.status, entry.freshContext])]);
      steps.push([`${text}: conversations`, thread.providerThreads.map((entry) => entry.status)]);
      steps.push([`${text}: sessions`, thread.providerSessions.map((entry) => entry.status)]);
      steps.push([
        `${text}: prompts`,
        thread.turnItems
          .filter((item) => item.type === "user_message")
          .map((item) => [item.text, item.freshContext, item.modelSwitch]),
      ]);
      const lines = NodeFS.existsSync(log)
        ? NodeFS.readFileSync(log, "utf8").split("\n").filter(Boolean)
        : [];
      const started = lines
        .slice(seen)
        .map((line) => (JSON.parse(line) as { spawn?: ReadonlyArray<string> }).spawn)
        .filter((argv) => argv !== undefined)
        .map((argv) => (argv.some((arg) => arg.startsWith("--resume")) ? "resumed" : "new"));
      seen = lines.length;
      steps.push([`${text}: Claude started`, started]);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude fresh session", node, rust, false) === 0 ? 0 : 1;
