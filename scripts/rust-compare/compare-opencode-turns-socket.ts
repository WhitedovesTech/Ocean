#!/usr/bin/env node
// Has both servers start the same fake OpenCode 2 as their own and takes one
// thread through the turns that go wrong: the event stream drops or the server
// dies in the middle, and slash commands that run long, never call the model or
// fail. Compares what the thread shows after each.
//
//   node scripts/rust-compare/compare-opencode-turns-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-turns");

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

interface Thread {
  readonly runs: ReadonlyArray<{
    readonly id: string;
    readonly ordinal: number;
    readonly status: string;
  }>;
  readonly messages: ReadonlyArray<{
    readonly id: string;
    readonly role: string;
    readonly text: string;
    readonly streaming: boolean;
  }>;
  readonly turnItems: ReadonlyArray<{
    readonly type: string;
    readonly status: string;
    readonly toolName?: string;
    readonly source?: unknown;
    readonly outcome?: string;
    readonly summary?: string;
    readonly exitCode?: number;
    readonly input?: unknown;
    readonly output?: unknown;
  }>;
  readonly providerThreads: ReadonlyArray<{
    readonly pendingBackgroundTasks?: ReadonlyArray<object>;
  }>;
  readonly runtimeRequests: ReadonlyArray<{ readonly id: string; readonly status: string }>;
}

const SETTLED = ["completed", "failed", "interrupted", "cancelled"];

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
    const thread = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "t" })) as Thread;
    /** Whether `done` came true in time; a turn that never settles is a result too. */
    const waitFor = async (done: (now: Thread) => boolean, seconds: number) => {
      for (const deadline = Date.now() + seconds * 1_000; Date.now() < deadline;) {
        if (done(await thread())) return true;
        await sleep(100);
      }
      return false;
    };
    let message = 0;
    const send = (text: string, extra: Json = {}) => {
      message += 1;
      return dispatch({
        type: "message.dispatch",
        commandId: `send${message}`,
        threadId: "t",
        messageId: `m${message}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
        ...extra,
      });
    };
    const settled = (ordinal: number) =>
      waitFor(
        (now) => SETTLED.includes(now.runs.find((r) => r.ordinal === ordinal)?.status ?? ""),
        60,
      );
    const said = new Set<string>();
    /** The turn as it ended, and what it added to the chat. */
    const step = async (name: string, extra: object = {}) => {
      await sleep(10_000);
      const now = await thread();
      steps.push([
        name,
        {
          ...extra,
          run: now.runs.at(-1)?.status,
          said: now.messages
            .filter((added) => !said.has(added.id))
            .map(({ role, text, streaming }) => ({ role, text, streaming })),
          open: now.runtimeRequests.filter((r) => r.status === "pending").length,
        },
      ]);
      for (const added of now.messages) said.add(added.id);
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
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });

    await send("drop busy");
    // Nothing may settle it while OpenCode still works.
    const early = await waitFor((now) => SETTLED.includes(now.runs.at(-1)?.status ?? ""), 4);
    await settled(1);
    await step("the stream drops and OpenCode works on", { settledWhileWorking: early });

    await send("drop done");
    await settled(2);
    await step("OpenCode finishes while the stream is down");

    await send("drop ask");
    let asked: string | undefined;
    await waitFor((now) => {
      asked = now.runtimeRequests.find((r) => r.status === "pending")?.id;
      return asked !== undefined;
    }, 30);
    if (asked !== undefined) {
      await dispatch({
        type: "runtime-request.respond",
        commandId: "respond",
        threadId: "t",
        requestId: asked,
        decision: "accept",
      });
    }
    await settled(3);
    await step("a question asked while the stream is down", { shown: asked !== undefined });

    await send("die now");
    await settled(4);
    await step("the server dies in a turn");

    await send("still there?");
    await settled(5);
    await step("the message after it died");

    let items = 0;
    /** The tool items a turn added; a page is named by what it holds, not its id. */
    const tooled = async () => {
      const added = (await thread()).turnItems
        .filter((item) => item.type === "dynamic_tool")
        .slice(items);
      items += added.length;
      // Node's projection leaves a script's own input and output out, which is
      // the projection's to match; what the script recovered is compared whole.
      return added.map(({ status, toolName, input, output }) =>
        toolName === "execute"
          ? { status, toolName }
          : {
              status,
              toolName,
              input,
              output: JSON.parse(
                JSON.stringify(output ?? null, (key, value: unknown) =>
                  key === "attachmentId" ? "page" : value,
                ),
              ) as unknown,
            },
      );
    };

    await send("code mode");
    await settled(6);
    await step("a script that sends a message and a page");
    steps.push(["the items of that script", await tooled()]);

    await send("code mode returning");
    await settled(7);
    await step("a script that returns what it sent");
    steps.push(["the items of the returning script", await tooled()]);

    const png = Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      "base64",
    );
    const upload = async (messageId: string) =>
      (
        (await call("assets.persistChatAttachments", {
          threadId: "t",
          messageId,
          attachments: [
            {
              type: "image",
              name: "made up.png",
              mimeType: "image/png",
              sizeBytes: png.length,
              dataUrl: `data:image/png;base64,${png.toString("base64")}`,
            },
          ],
        })) as { attachments: Array<{ id: string }> }
      ).attachments;
    let prompts = 0;
    /** The prompts OpenCode got since the last look, without each server's own names. */
    const prompted = (attachmentIds: ReadonlyArray<string>) => {
      const lines = NodeFS.readFileSync(writesFile, "utf8")
        .split("\n")
        .filter((line) => line.includes('"write":"prompt"'));
      const added = lines.slice(prompts).map((line) => {
        let plain = line.replaceAll("\\\\", "/").replaceAll("%5C", "/");
        for (const [index, id] of attachmentIds.entries()) {
          plain = plain.replaceAll(id, `attachment-${index}`);
        }
        const folder = `${run.replaceAll("\\", "/")}/${kind === "node" ? "node/userdata" : "rust-state"}`;
        return JSON.parse(plain.replaceAll(folder, "<state>")) as unknown;
      });
      prompts = lines.length;
      return added;
    };

    const attached = await upload("m8");
    await send("look at this", { attachments: attached });
    await settled(8);
    await step("an image attached");
    steps.push(["the prompt with an image", prompted(attached.map((a) => a.id))]);

    await send("hold");
    let steered: string | undefined;
    await waitFor((now) => {
      const last = now.runs.at(-1);
      steered = last?.ordinal === 9 && last.status === "running" ? last.id : undefined;
      return steered !== undefined;
    }, 30);
    await sleep(1_000);
    const added = await upload("m10");
    await send("and this too", {
      attachments: added,
      dispatchMode: { type: "steer_active", targetRunId: steered },
    });
    await settled(9);
    await step("a steer with an image");
    steps.push(["the steered prompt", prompted(added.map((a) => a.id))]);

    await send("/slow");
    // Past any limit on the request, with the command still at work.
    const cut = await waitFor((now) => SETTLED.includes(now.runs.at(-1)?.status ?? ""), 35);
    await settled(10);
    await step("a slash command that runs long", { settledWhileWorking: cut });

    await send("/quiet");
    await settled(11);
    await step("a command that never calls the model");

    await send("/broken");
    await settled(12);
    await step("a command that fails");

    await send("/echo two words");
    await settled(13);
    await step("a command with arguments");
    steps.push([
      "what each command was sent",
      NodeFS.readFileSync(writesFile, "utf8")
        .split("\n")
        .filter(Boolean)
        .filter((line) => line.includes('"write":"command"'))
        .map((line) => JSON.parse(line) as unknown),
    ]);
    /** The rows that say background work reported. */
    let notices = 0;
    const noticed = async () => {
      const added = (await thread()).turnItems
        .filter((item) => item.type === "notification")
        .slice(notices);
      notices += added.length;
      return added.map(({ status, source, outcome, summary }) => ({
        status,
        source,
        outcome,
        summary,
      }));
    };

    await send("background");
    await settled(14);
    const woke = await waitFor((now) => now.runs.at(-1)?.ordinal === 15, 30);
    await settled(15);
    await step("background work finishes after its turn", { woke });
    steps.push(["what says it reported", await noticed()]);

    await send("report during");
    await settled(16);
    await step("background work finishes during a turn");
    steps.push(["what says so", await noticed()]);
    /** What the thread lists as still running, and its command rows. */
    const running = async () => {
      const now = await thread();
      return {
        listed: now.providerThreads.flatMap((t) => t.pendingBackgroundTasks ?? []),
        rows: now.turnItems
          .filter((item) => item.type === "command_execution")
          .map(({ status, input, exitCode }) => ({ status, input, exitCode })),
      };
    };
    const listed = (now: Thread) =>
      now.providerThreads.some((t) => (t.pendingBackgroundTasks?.length ?? 0) > 0);

    await send("a job that exits");
    await settled(17);
    await waitFor(listed, 10);
    steps.push(["a command still running after its turn", await running()]);
    await waitFor((now) => !listed(now), 20);
    await sleep(2_000);
    steps.push(["once it has exited", await running()]);

    await send("a job to stop");
    await settled(18);
    await waitFor(listed, 10);
    const writes = () =>
      NodeFS.readFileSync(writesFile, "utf8")
        .split("\n")
        .filter((line) => /"write":"(interrupt|shell removed)"/.test(line))
        .map((line) => JSON.parse(line) as unknown);
    const before = writes().length;
    await dispatch({ type: "thread.stop", commandId: "stop", threadId: "t" });
    await waitFor((now) => !listed(now), 20);
    await sleep(8_000);
    steps.push([
      "a Stop with a command running",
      {
        ...(await running()),
        asked: writes().slice(before),
        runs: (await thread()).runs.length,
      },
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
console.log(`OpenCode turn comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
