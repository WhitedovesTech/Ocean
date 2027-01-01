#!/usr/bin/env node
// Makes OpenCode the model that writes text, over the same fake, and compares a
// thread's title, a commit message and what OpenCode was asked for each.
//
//   node scripts/rust-compare/compare-opencode-text-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-text");

const stateFile = NodePath.join(run, "opencode-state.json");
const writesFile = NodePath.join(run, "opencode-writes.log");
NodeFS.writeFileSync(
  stateFile,
  JSON.stringify({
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

const git = (...args: string[]) =>
  NodeChildProcess.execFileSync("git", ["-C", project, ...args], { encoding: "utf8" });
git("init", "-q", "-b", "main");
git("config", "user.name", "Made Up");
git("config", "user.email", "made.up@example.com");
git("commit", "-q", "--allow-empty", "-m", "first");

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
      textGenerationModelSelection: { instanceId: "chat", model: "openai/gpt-9" },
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
  /** What OpenCode was asked for since the last look. */
  const asked = () => {
    const lines = NodeFS.readFileSync(writesFile, "utf8").split("\n").filter(Boolean);
    const added = lines.slice(seen).map((line) => JSON.parse(line) as unknown);
    seen = lines.length;
    return added;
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
      title: "made up words",
      modelSelection: { instanceId: "chat", model: "openai/gpt-9" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    await dispatch({
      type: "message.dispatch",
      commandId: "send",
      threadId: "t",
      messageId: "m1",
      text: "made up words",
      titleSeed: "made up words",
      attachments: [],
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    let title = "";
    for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
      const thread = (await call("orchestration.getThreadProjection", { threadId: "t" })) as {
        readonly thread: { readonly title: string; readonly titleRegeneration?: unknown };
      };
      title = thread.thread.title;
      if (title !== "made up words" || !thread.thread.titleRegeneration) break;
    }
    await sleep(2_000);
    steps.push(["a new thread's title", { title, asked: asked() }]);

    NodeFS.writeFileSync(NodePath.join(project, `${kind}.txt`), "made up\n");
    const id = socket.send("git.runStackedAction", {
      actionId: "a1",
      cwd: project,
      action: "commit",
    });
    const queue = await socket.until(
      id,
      (seenSoFar) => seenSoFar.some((message) => "exit" in message),
      "commit",
    );
    const exit = queue.find((message) => "exit" in message) as { exit: { _tag: string } };
    await sleep(2_000);
    steps.push([
      "a commit with no message given",
      { exit: exit.exit._tag, message: git("log", "-1", "--format=%B").trim(), asked: asked() },
    ]);
    socket.close();
  } catch (error) {
    // Both lists are still compared, up to where this one stopped.
    steps.push([`stopped: ${error instanceof Error ? error.message : String(error)}`, {}]);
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
      `DIFFER  ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(rust[index]?.[1])}`,
    );
  }
}
console.log(`OpenCode text comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
