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
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, project, start, connect, sleep } = openWorkspace("opencode-turns");

const stateFile = NodePath.join(run, "opencode-state.json");
const writesFile = NodePath.join(run, "opencode-writes.log");
NodeFS.writeFileSync(
  stateFile,
  JSON.stringify({
    folder: run,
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
    readonly title?: string | null;
    readonly failure?: unknown;
    readonly exitCode?: number;
    readonly input?: unknown;
    readonly output?: unknown;
  }>;
  readonly providerThreads: ReadonlyArray<{
    readonly pendingBackgroundTasks?: ReadonlyArray<object>;
    readonly goal?: unknown;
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
    const upload = async (messageId: string, names = ["made up.png"]) =>
      (
        (await call("assets.persistChatAttachments", {
          threadId: "t",
          messageId,
          attachments: names.map((name) => ({
            type: "image",
            name,
            mimeType: "image/png",
            sizeBytes: png.length,
            dataUrl: `data:image/png;base64,${png.toString("base64")}`,
          })),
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
    /** The rows that say a provider retried. */
    let retries = 0;
    const retriedRows = async () => {
      const added = (await thread()).turnItems
        .filter((item) => item.type === "error")
        .slice(retries);
      retries += added.length;
      return added.map(({ status, title, failure }) => ({ status, title, failure }));
    };

    await send("retry then answer");
    await settled(19);
    await step("a provider that retries and gets through");
    steps.push(["its retry row", await retriedRows()]);

    await send("retry until it gives up");
    await settled(20);
    await step("a provider that retries and gives up");
    steps.push(["its failed row", await retriedRows()]);

    await send("lose it");
    await waitFor((now) => now.runs.at(-1)?.status === "running", 20);
    await sleep(2_000);
    await dispatch({ type: "thread.stop", commandId: "stop-lost", threadId: "t" });
    await waitFor((now) => SETTLED.includes(now.runs.at(-1)?.status ?? ""), 20);
    await step("a Stop on a run OpenCode dropped");

    const mixed = await upload("m24", ["made up.png", "broken.png"]);
    await send("see these", { attachments: mixed });
    await settled(22);
    await step("an image OpenCode cannot decode");
    steps.push(["what it was sent again", prompted(mixed.map((a) => a.id))]);

    // From here OpenCode keeps Ocean's server failed; a new thread's is new to it.
    const settings = JSON.parse(NodeFS.readFileSync(stateFile, "utf8")) as object;
    NodeFS.writeFileSync(stateFile, JSON.stringify({ ...settings, mcpFails: true }));
    await dispatch({
      type: "thread.create",
      commandId: "create-failed",
      threadId: "failed",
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
    const connects = () =>
      NodeFS.readFileSync(writesFile, "utf8")
        .split("\n")
        .filter((line) => line.includes('"write":"mcp.connect"')).length;
    await send("hello again", { threadId: "failed" });
    for (const deadline = Date.now() + 30_000; Date.now() < deadline && connects() === 0;) {
      await sleep(200);
    }
    steps.push(["a server OpenCode left failed is connected", connects()]);
    // Every thread here is one OpenCode session: its turn has to end first.
    for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(200)) {
      const now = (await call("orchestration.getThreadProjection", {
        threadId: "failed",
      })) as Thread;
      if (SETTLED.includes(now.runs.at(-1)?.status ?? "")) break;
    }
    NodeFS.writeFileSync(stateFile, JSON.stringify(settings));
    await send("use $review, $unknown and $20 here");
    await settled(23);
    await step("skills mentioned in a message");
    steps.push(["the prompt that names them", prompted([])]);

    // Each in a thread of its own: a usage limit holds what would follow it.
    for (const [threadId, text] of [
      ["quota", "spent quota"],
      ["plan", "spent plan"],
    ] as const) {
      await dispatch({
        type: "thread.create",
        commandId: `create-${threadId}`,
        threadId,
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
      await send(text, { threadId });
      const read = async () =>
        (await call("orchestration.getThreadProjection", { threadId })) as Thread;
      for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(200)) {
        if (SETTLED.includes((await read()).runs.at(-1)?.status ?? "")) break;
      }
      await sleep(3_000);
      steps.push([
        `a ${threadId} that is spent`,
        (await read()).turnItems
          .filter((item) => item.type === "error")
          .map(({ status, title, failure }) => ({ status, title, failure })),
      ]);
    }
    // Images and background scripts, in a thread of their own.
    await dispatch({
      type: "thread.create",
      commandId: "create-jobs",
      threadId: "jobs",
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
    const jobs = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "jobs" })) as Thread;
    const until = async (done: (now: Thread) => boolean) => {
      for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(100)) {
        if (done(await jobs())) return true;
      }
      return false;
    };
    const listedJobs = async () =>
      (await jobs()).providerThreads.flatMap((t) => t.pendingBackgroundTasks ?? []);
    const settledRuns = (runs: number) => (now: Thread) =>
      now.runs.length >= runs && SETTLED.includes(now.runs.at(-1)!.status);
    /** The tool rows as a row's details give them, the picture by its size. */
    const toolRows = async () => {
      const rows = (await jobs()).turnItems.filter((item) => item.type === "dynamic_tool");
      return Promise.all(
        rows.map(async (row) => {
          const full = (await call("orchestration.getTurnItem", {
            threadId: "jobs",
            itemId: (row as { id?: string }).id!,
          })) as { item: { status: string; toolName: string; output?: unknown } };
          return {
            status: full.item.status,
            toolName: full.item.toolName,
            output: JSON.parse(
              JSON.stringify(full.item.output ?? null, (key, value: unknown) =>
                key === "data" && typeof value === "string" ? value.length : value,
              ),
            ) as unknown,
          };
        }),
      );
    };

    await send("draw something", { threadId: "jobs" });
    await until(settledRuns(1));
    await until((now) =>
      now.providerThreads.some((t) => (t.pendingBackgroundTasks?.length ?? 0) > 0),
    );
    steps.push(["an image being generated", await listedJobs()]);
    await until((now) =>
      now.providerThreads.every((t) => (t.pendingBackgroundTasks?.length ?? 0) === 0),
    );
    await sleep(2_000);
    steps.push(["the picture once made", { listed: await listedJobs(), rows: await toolRows() }]);

    await send("run a script", { threadId: "jobs" });
    await until(settledRuns(2));
    await until((now) =>
      now.providerThreads.some((t) => (t.pendingBackgroundTasks?.length ?? 0) > 0),
    );
    steps.push(["a script still running", await listedJobs()]);
    await until(settledRuns(3));
    await sleep(2_000);
    steps.push([
      "the script's report wakes the chat",
      {
        listed: await listedJobs(),
        runs: (await jobs()).runs.map((r) => r.status),
        said: (await jobs()).messages.filter((m) => m.role === "assistant").map((m) => m.text),
      },
    ]);

    await send("run a script to stop", { threadId: "jobs" });
    await until(settledRuns(4));
    await until((now) =>
      now.providerThreads.some((t) => (t.pendingBackgroundTasks?.length ?? 0) > 0),
    );
    await dispatch({ type: "thread.stop", commandId: "stop-script", threadId: "jobs" });
    await until((now) =>
      now.providerThreads.every((t) => (t.pendingBackgroundTasks?.length ?? 0) === 0),
    );
    await sleep(2_000);
    steps.push([
      "a Stop with a script running",
      {
        listed: await listedJobs(),
        asked: NodeFS.readFileSync(writesFile, "utf8")
          .split("\n")
          .filter((line) => line.includes('"write":"cancel"'))
          .map((line) => JSON.parse(line) as unknown),
      },
    ]);

    // Goals, in a thread of their own, and last: an engine that refuses
    // `/goal` stops the script here.
    await dispatch({
      type: "thread.create",
      commandId: "create-goals",
      threadId: "goals",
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
    const aimed = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "goals" })) as Thread;
    const goalDone = async (runs: number) => {
      for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(100)) {
        const now = await aimed();
        if (now.runs.length >= runs && SETTLED.includes(now.runs.at(-1)!.status)) break;
      }
      await sleep(2_000);
      const now = await aimed();
      return {
        runs: now.runs.map((r) => r.status),
        goal: now.providerThreads.map((t) => t.goal ?? null),
        said: now.messages.map(({ role, text }) => `${role}: ${text}`),
      };
    };
    for (const [index, text] of ["/goal clear", "/goal", "/goal ship it"].entries()) {
      await send(text, { threadId: "goals" });
      if (text === "/goal ship it") {
        await sleep(2_500);
        steps.push(["a goal between two rounds", (await aimed()).runs.at(-1)?.status]);
      }
      steps.push([text, await goalDone(index + 1)]);
    }
    steps.push([
      "what the goal commands sent",
      NodeFS.readFileSync(writesFile, "utf8")
        .split("\n")
        .filter((line) => line.includes('"name":"goal"'))
        .map((line) => JSON.parse(line) as unknown),
    ]);

    // A finished run can leave its turn stored as running; Node starts the
    // next message anyway.
    await dispatch({
      type: "thread.create",
      commandId: "create-left",
      threadId: "left",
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
    const left = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "left" })) as Thread;
    const leftRuns = async (runs: number) => {
      for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(200)) {
        const now = await left();
        if (now.runs.length >= runs && SETTLED.includes(now.runs.at(-1)!.status)) break;
      }
      await sleep(3_000);
      return (await left()).runs.map((run) => run.status);
    };
    await send("hello", { threadId: "left" });
    await leftRuns(1);
    const database = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    database.exec(`PRAGMA busy_timeout = 5000;
      UPDATE orchestration_v2_projection_provider_turns
      SET status = 'running', payload_json = json_set(payload_json, '$.status', 'running')
      WHERE thread_id = 'left'`);
    database.close();
    await send("hello again", { threadId: "left" });
    steps.push(["a message after a run that left its turn running", await leftRuns(2)]);
    // A chat that moves itself to another folder mid-turn: that turn is done,
    // and what comes next runs there.
    await dispatch({
      type: "thread.create",
      commandId: "create-moved",
      threadId: "moved",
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
    const moved = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "moved" })) as Thread;
    await send("hold", { threadId: "moved" });
    for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(100)) {
      if ((await moved()).runs.at(-1)?.status === "running") break;
    }
    await sleep(2_000);
    const elsewhere = NodePath.join(run, `elsewhere-${kind}`);
    NodeFS.mkdirSync(elsewhere);
    await dispatch({
      type: "thread.metadata.update",
      commandId: "move-held",
      threadId: "moved",
      worktreePath: elsewhere,
      expectedWorktreePath: null,
      continuation: { messageId: "carry-on", text: "carry on" },
    });
    for (const deadline = Date.now() + 30_000; Date.now() < deadline; await sleep(200)) {
      const runs = (await moved()).runs;
      if (runs.length >= 2 && SETTLED.includes(runs.at(-1)!.status)) break;
    }
    await sleep(3_000);
    steps.push(["a turn that moved its chat", (await moved()).runs.map((one) => one.status)]);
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
