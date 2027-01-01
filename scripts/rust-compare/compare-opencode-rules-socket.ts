#!/usr/bin/env node
// Has both servers start the same fake OpenCode 2 as their own, takes a thread
// through every change of what an agent may do, and compares each write that
// sets a session's permissions or agent, step by step.
//
//   node scripts/rust-compare/compare-opencode-rules-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-rules");

const rule = (action: string, resource: string, effect: string) => ({ action, resource, effect });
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
    // Only the folder and edit allows with a path of their own are kept.
    agents: [
      {
        id: "build",
        permissions: [
          rule("*", "*", "allow"),
          rule("external_directory", "*", "ask"),
          rule("external_directory", "C:\\fake\\tool-output\\*", "allow"),
          rule("read", "C:\\fake\\read\\*", "allow"),
          rule("edit", "C:\\fake\\no\\*", "deny"),
          rule("edit", "shared/*", "allow"),
        ],
      },
      {
        id: "plan",
        permissions: [
          rule("edit", "*", "deny"),
          rule("edit", ".opencode/plans/*", "allow"),
          rule("edit", "shared/*", "allow"),
        ],
      },
    ],
  }),
);
const program = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  program,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-opencode.ts")}" "${stateFile}" %*\r\n`,
);

interface Run {
  readonly ordinal: number;
  readonly status: string;
}
interface Thread {
  readonly runs: ReadonlyArray<Run>;
  readonly runtimeRequests?: ReadonlyArray<{ readonly id: string; readonly status: string }>;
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
  /** What was written since the last step, once nothing more arrives. */
  const step = async (name: string) => {
    await sleep(1_000);
    const lines = NodeFS.readFileSync(writesFile, "utf8").split("\n").filter(Boolean);
    // Each server offers its tools at its own address, under its own token.
    const same = (line: string) =>
      line
        .replace(/Bearer [^"]+/g, "Bearer <token>")
        .replace(/http:\/\/(127\.0\.0\.1|localhost):\d+/g, "http://<ocean>");
    steps.push([name, lines.slice(seen).map((line) => JSON.parse(same(line)) as unknown)]);
    seen = lines.length;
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
    const waitFor = async (what: string, done: () => Promise<boolean>) => {
      for (const deadline = Date.now() + 60_000; !(await done()); await sleep(100)) {
        if (Date.now() > deadline) throw new Error(`${kind}: no ${what}`);
      }
    };
    const ran = (threadId: string, ordinal: number) =>
      waitFor(`turn ${ordinal} of ${threadId}`, async () => {
        const status = (await thread(threadId)).runs.find((r) => r.ordinal === ordinal)?.status;
        if (status === "failed") throw new Error(`${kind}: turn ${ordinal} of ${threadId} failed`);
        return status === "completed";
      });
    let message = 0;
    const send = (threadId: string, text: string) => {
      message += 1;
      return dispatch({
        type: "message.dispatch",
        commandId: `send${message}`,
        threadId,
        messageId: `m${message}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
    };
    let change = 0;
    const set = (threadId: string, field: "runtime-mode" | "interaction-mode", value: string) => {
      change += 1;
      return dispatch({
        type: `thread.${field}.set`,
        commandId: `set${change}`,
        threadId,
        [field === "runtime-mode" ? "runtimeMode" : "interactionMode"]: value,
      });
    };
    const create = (threadId: string, runtimeMode: string, interactionMode: string) =>
      dispatch({
        type: "thread.create",
        commandId: `create-${threadId}`,
        threadId,
        projectId: "p1",
        title: "made up",
        modelSelection: { instanceId: "chat", model: "openai/gpt-9" },
        runtimeMode,
        interactionMode,
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });

    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("server.refreshProviders", { instanceId: "chat" });
    await create("first", "full-access", "default");
    await send("first", "hello");
    await ran("first", 1);
    await step("a session with full access");
    const turns = [
      ["access lowered to asking", "runtime-mode", "approval-required"],
      ["then edits accepted", "runtime-mode", "auto-accept-edits"],
      ["plan mode turned on", "interaction-mode", "plan"],
      ["plan mode turned off", "interaction-mode", "default"],
      ["asking again", "runtime-mode", "approval-required"],
    ] as const;
    let ordinal = 1;
    for (const [name, field, value] of turns) {
      await set("first", field, value);
      await send("first", "again");
      await ran("first", (ordinal += 1));
      await step(name);
    }
    await send("first", "permission please");
    ordinal += 1;
    let asked: string | undefined;
    await waitFor("approval request", async () => {
      asked = (await thread("first")).runtimeRequests?.find((r) => r.status === "pending")?.id;
      return asked !== undefined;
    });
    await dispatch({
      type: "runtime-request.respond",
      commandId: "respond",
      threadId: "first",
      requestId: asked,
      decision: "acceptForSession",
    });
    await ran("first", ordinal);
    await step("allowed for the session");
    await send("first", "nothing changed");
    await ran("first", (ordinal += 1));
    await step("a turn with nothing changed");
    await set("first", "runtime-mode", "full-access");
    await send("first", "again");
    await ran("first", (ordinal += 1));
    await step("full access again, the grant kept aside");
    await dispatch({
      type: "thread.fork",
      commandId: "fork",
      sourceThreadId: "first",
      targetThreadId: "forked",
      sourcePoint: { type: "latest_stable" },
      createdBy: "user",
      creationSource: "web",
    });
    await send("forked", "in the fork");
    await ran("forked", 1);
    await step("a fork");
    await create("planned", "approval-required", "plan");
    await send("planned", "plan this");
    await ran("planned", 1);
    await step("a new session in plan mode");
    socket.close();
  } catch (error) {
    // Both lists are still compared, up to where this one stopped.
    await step(`stopped: ${error instanceof Error ? error.message : String(error)}`);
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
  const actual = rust[index]?.[1];
  try {
    NodeAssert.ok(!name.startsWith("stopped"), "the Node server did not finish");
    NodeAssert.deepStrictEqual(rust[index], node[index]);
    passed += 1;
    console.log(`SAME    ${name}: ${(expected as unknown[]).length} writes`);
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}
console.log(`OpenCode permission comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
