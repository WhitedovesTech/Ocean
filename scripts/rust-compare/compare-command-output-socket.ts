#!/usr/bin/env node
// Compares live command output streaming (`orchestration.subscribeCommandOutput`)
// between the Node server and the Rust server over real WebSockets:
//   - chunk order (including CR overwrites and split ANSI escapes)
//   - cut-off limits (64 KiB live tail and >256 KiB settled output)
//   - end of the command (final replace frame + clean stream close)
//   - second viewer joining mid-command
//   - reconnect after closing the first viewer mid-command
//   - missing/non-command item error
//
//   node scripts/rust-compare/compare-command-output-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import {
  appendTerminalOutput,
  EMPTY_TERMINAL_OUTPUT,
  TERMINAL_OUTPUT_TAIL_CHARS,
  type TerminalOutputState,
} from "../../packages/shared/src/terminalOutput.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args, outcomeOf, sleep, project } = openWorkspace("command-output");

const FAKE_CODEX_SCRIPT = NodePath.join(run, "fake-codex-output.mjs");
const CONTROL_DIR = NodePath.join(run, "fake-control");
NodeFS.mkdirSync(CONTROL_DIR, { recursive: true });

NodeFS.writeFileSync(
  FAKE_CODEX_SCRIPT,
  `import * as fs from "node:fs";
import * as path from "node:path";
import * as readline from "node:readline";

const controlDir = process.env.FAKE_OUTPUT_CONTROL_DIR;
if (process.argv.includes("--version")) {
  process.stdout.write("codex-cli 0.156.1\\n");
  process.exit(0);
}
const send = (msg) => process.stdout.write(JSON.stringify(msg) + "\\n");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let threadN = 0;
let turnN = 0;
const waitFor = async (name) => {
  const file = path.join(controlDir, name);
  const deadline = Date.now() + 25000;
  while (!fs.existsSync(file)) {
    if (Date.now() > deadline) throw new Error("timed out waiting for " + name);
    await sleep(25);
  }
  const text = fs.readFileSync(file, "utf8");
  fs.unlinkSync(file);
  return text;
};
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", async (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  const { id, method, params } = msg;
  if (method === "initialize") {
    return send({ id, result: { userAgent: "ocean_desktop/0.156.1 (Windows 11; x86_64)", codexHome: process.env.CODEX_HOME || process.cwd(), platformFamily: process.platform === "win32" ? "windows" : "unix", platformOs: process.platform === "win32" ? "windows" : "linux" } });
  }
  if (method === "account/read") {
    return send({ id, result: { account: { type: "apiKey" }, requiresOpenaiAuth: false } });
  }
  if (method === "skills/list") return send({ id, result: { data: [] } });
  if (method === "configRequirements/read") return send({ id, result: { requirements: null } });
  if (method === "thread/turns/list") return send({ id, result: { data: [], nextCursor: null } });
  if (method === "model/list") {
    return send({
      id,
      result: {
        data: [{ id: "gpt-6-luna", model: "gpt-6-luna", displayName: "gpt-6-luna", description: "", hidden: false, isDefault: true, supportedReasoningEfforts: [{ reasoningEffort: "low", description: "" }], defaultReasoningEffort: "low" }],
        nextCursor: null,
      },
    });
  }
  if (method === "config/read") return send({ id, result: { config: {}, origins: {} } });
  if (method === "thread/start" || method === "thread/resume") {
    const tid = method === "thread/resume" ? (params?.threadId ?? "thread-1") : ("thread-" + (++threadN));
    const cwd = params?.cwd ?? process.cwd();
    return send({
      id,
      result: {
        thread: {
          id: tid,
          environments: [{ environmentId: "local", cwd, runtimeWorkspaceRoots: [cwd] }],
          extra: null,
          sessionId: tid,
          forkedFromId: null,
          parentThreadId: null,
          preview: "",
          ephemeral: false,
          section: null,
          sectionEnteredAt: null,
          projectId: null,
          historyMode: "paginated",
          modelProvider: "openai",
          model: "gpt-6-luna",
          reasoningEffort: null,
          createdAt: 1790295404,
          updatedAt: 1790295404,
          recencyAt: 1790295404,
          status: { type: "idle" },
          path: path.join(cwd, "rollout.jsonl"),
          cwd,
          cliVersion: "0.156.1",
          originator: "ocean_desktop",
          source: "vscode",
          canAcceptDirectInput: true,
          threadSource: null,
          agentNickname: null,
          agentRole: null,
          gitInfo: null,
          name: null,
          daybreakEnabled: null,
          turns: [],
        },
        model: "gpt-6-luna",
        modelProvider: "openai",
        serviceTier: null,
        disabledPluginIds: [],
        cwd,
        runtimeWorkspaceRoots: [cwd],
        instructionSources: [],
        approvalPolicy: "on-request",
        approvalsReviewer: "user",
        sandbox: { type: "workspaceWrite", writableRoots: [], networkAccess: false, excludeTmpdirEnvVar: false, excludeSlashTmp: false },
        activePermissionProfile: { id: ":workspace", extends: null },
        reasoningEffort: null,
        multiAgentMode: "explicitRequestOnly",
      },
    });
  }
  if (method === "turn/start") {
    const turnId = "turn-" + (++turnN);
    const threadId = params?.threadId ?? "thread-1";
    const prompt = (params?.input ?? []).map((p) => p.text ?? "").join(" ");
    const makeTurn = (status) => ({ id: turnId, items: [], itemsView: "notLoaded", status, error: null, startedAt: null, completedAt: null, durationMs: null });
    const makeCmd = (itemId, command, status, exitCode, aggregatedOutput) => ({
      type: "commandExecution",
      id: itemId,
      pluginId: null,
      scriptPath: null,
      command,
      cwd: process.cwd(),
      processId: "proc-" + turnN,
      source: "unifiedExecStartup",
      status,
      commandActions: [{ type: "unknown", command }],
      aggregatedOutput,
      exitCode,
      durationMs: null,
    });
    send({ id, result: { turn: makeTurn("inProgress") } });
    send({ method: "turn/started", params: { threadId, turn: makeTurn("inProgress") } });

    if (prompt.includes("STREAM_ORDER")) {
      const itemId = "cmd-order-" + turnN;
      send({ method: "item/started", params: { threadId, turnId, item: makeCmd(itemId, "build", "inProgress", null, null), startedAtMs: Date.now() } });
      await waitFor("order-1");
      send({ method: "item/commandExecution/outputDelta", params: { threadId, turnId, itemId, delta: "\\u001b[32mbuilding\\u001b[0m\\n10%" } });
      send({ method: "item/commandExecution/outputDelta", params: { threadId, turnId, itemId, delta: "\\r55%\\u001b[3" } });
      await waitFor("order-2");
      send({ method: "item/commandExecution/outputDelta", params: { threadId, turnId, itemId, delta: "1m" } });
      send({ method: "item/commandExecution/outputDelta", params: { threadId, turnId, itemId, delta: "\\r100%\\u001b[0m\\ndone\\n" } });
      await waitFor("order-end");
      send({ method: "item/completed", params: { threadId, turnId, item: makeCmd(itemId, "build", "completed", 0, "building\\n100%\\ndone\\n"), startedAtMs: Date.now() - 10, completedAtMs: Date.now() } });
    } else if (prompt.includes("STREAM_BIG")) {
      const itemId = "cmd-big-" + turnN;
      send({ method: "item/started", params: { threadId, turnId, item: makeCmd(itemId, "big", "inProgress", null, null), startedAtMs: Date.now() } });
      await waitFor("big-1");
      const chunk = Array.from({ length: 1200 }, (_, i) => "live-line-" + String(i).padStart(4, "0") + " " + "x".repeat(60)).join("\\n") + "\\n";
      send({ method: "item/commandExecution/outputDelta", params: { threadId, turnId, itemId, delta: chunk } });
      await waitFor("big-end");
      const huge = Array.from({ length: 12000 }, (_, i) => "final-" + String(i).padStart(5, "0") + " " + "y".repeat(20)).join("\\n");
      send({ method: "item/completed", params: { threadId, turnId, item: makeCmd(itemId, "big", "completed", 0, huge), startedAtMs: Date.now() - 10, completedAtMs: Date.now() } });
    }

    send({ method: "turn/completed", params: { threadId, turn: makeTurn("completed") } });
    return;
  }
  if (id !== undefined) send({ id, result: {} });
});
`,
);

const fakeWrapper = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(fakeWrapper, `@echo off\r\nnode "${FAKE_CODEX_SCRIPT}" %*\r\n`);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fakeWrapper }, claudeAgent: { enabled: false } },
});

const signal = (name: string) => NodeFS.writeFileSync(NodePath.join(CONTROL_DIR, name), "go");

interface OutputFrame {
  readonly kind: "replace" | "append";
  readonly text: string;
  readonly truncated: boolean;
  readonly running: boolean;
}

const isFrame = (value: Json): value is Json & OutputFrame =>
  value.kind === "replace" || value.kind === "append";

function applyFrame(state: TerminalOutputState, frame: OutputFrame): TerminalOutputState {
  return appendTerminalOutput(frame.kind === "replace" ? EMPTY_TERMINAL_OUTPUT : state, frame.text);
}

const foldAll = (frames: ReadonlyArray<OutputFrame>) =>
  frames.reduce<TerminalOutputState>(applyFrame, EMPTY_TERMINAL_OUTPUT);

const isEnded = (queue: Json[]) => queue.some((entry) => "exit" in entry);

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  for (const name of NodeFS.readdirSync(CONTROL_DIR)) {
    NodeFS.unlinkSync(NodePath.join(CONTROL_DIR, name));
  }
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    await (await start(kind, port, [], { FAKE_OUTPUT_CONTROL_DIR: CONTROL_DIR })).stop();
    NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
  }
  const server = await start(kind, port, [], { FAKE_OUTPUT_CONTROL_DIR: CONTROL_DIR });
  try {
    const socket = await connect(server);
    const socket2 = await connect(server);
    const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
    const projectRes = outcomeOf(
      await socket.call("projects.mutate", {
        type: "project.create",
        commandId: `cmd-proj-${kind}`,
        projectId: `proj-${kind}`,
        title: "CmdOut",
        workspaceRoot: project,
      }),
      (v) => v,
    );
    if ("failure" in (projectRes as Json)) {
      throw new Error(`${kind} project.create failed: ${JSON.stringify(projectRes)}`);
    }

    const threadId = `thread-out-${kind}`;
    const dispatchRes = outcomeOf(
      await socket.call("orchestration.launchThread", {
        commandId: `cmd-msg-order-${kind}`,
        threadId,
        projectId: `proj-${kind}`,
        title: "CmdOut",
        modelSelection,
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: { messageId: `msg-order-${kind}`, text: "STREAM_ORDER", attachments: [] },
      }),
      (v) => v,
    );
    if ("failure" in (dispatchRes as Json)) {
      throw new Error(`${kind} launchThread failed: ${JSON.stringify(dispatchRes)}`);
    }

    const threadSub = socket.send("orchestration.subscribeThread", { threadId });
    const commandItemId = await (async () => {
      const deadline = Date.now() + 25_000;
      while (Date.now() < deadline) {
        const events = socket.events(threadSub);
        for (const entry of events) {
          const items =
            entry.kind === "snapshot"
              ? (((entry.snapshot as Json)?.turnItems as Json[] | undefined) ?? [])
              : entry.kind === "event" && (entry.event as Json)?.type === "turn-item.updated"
                ? [(entry.event as Json).payload as Json]
                : [];
          const found = items.find(
            (item) =>
              item?.type === "command_execution" && String(item.input ?? "").includes("build"),
          );
          if (found?.id) return String(found.id);
        }
        await sleep(30);
      }
      throw new Error(
        `${kind} timed out waiting for command_execution item; server=${server.output().slice(-600)}; seen=${JSON.stringify(socket.events(threadSub).slice(-10))}`,
      );
    })();

    // Missing item error.
    const missingId = socket.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: "does-not-exist",
    });
    const missingReply = await socket.until(missingId, (q) => q.length > 0, "missing item");
    const missingOutcome = outcomeOf(missingReply[0]!, (v) => v) as Json;
    steps.push([
      "missing item error",
      {
        failure: missingOutcome.failure,
        tag: (missingOutcome.error as Json)?._tag,
        message: (missingOutcome.error as Json)?.message,
      },
    ]);

    // Viewer 1 subscribes before first delta.
    const v1 = socket.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: commandItemId,
    });
    await socket.until(v1, (q) => q.some(isFrame), "v1 initial frame");

    signal("order-1");
    await socket.until(
      v1,
      (q) => foldAll(q.filter(isFrame)).text.includes("55%"),
      "v1 order-1 delta",
    );

    // Viewer 2 joins mid-command (second viewer).
    const v2 = socket2.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: commandItemId,
    });
    await socket2.until(v2, (q) => q.some(isFrame), "v2 initial frame");
    const v2First = socket2.events(v2).filter(isFrame)[0]!;
    steps.push([
      "second viewer starts with replace",
      {
        kind: v2First.kind,
        running: v2First.running,
        foldedText: foldAll([v2First]).text,
      },
    ]);

    // Viewer 1 disconnects (interrupt) and reconnects mid-command.
    socket.interrupt(v1);
    const v1Reconnect = socket.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: commandItemId,
    });
    await socket.until(v1Reconnect, (q) => q.some(isFrame), "v1 reconnect frame");
    const recFirst = socket.events(v1Reconnect).filter(isFrame)[0]!;
    steps.push([
      "reconnect starts with replace",
      {
        kind: recFirst.kind,
        running: recFirst.running,
        foldedText: foldAll([recFirst]).text,
      },
    ]);

    signal("order-2");
    await socket2.until(
      v2,
      (q) => foldAll(q.filter(isFrame)).text.includes("done\n"),
      "v2 order-2 delta",
    );
    await socket.until(
      v1Reconnect,
      (q) => foldAll(q.filter(isFrame)).text.includes("done\n"),
      "v1 reconnect order-2 delta",
    );
    steps.push([
      "order mid-stream matches",
      {
        v2: foldAll(socket2.events(v2).filter(isFrame)).text,
        reconnect: foldAll(socket.events(v1Reconnect).filter(isFrame)).text,
      },
    ]);

    // Command ends.
    signal("order-end");
    await socket2.until(v2, isEnded, "v2 end");
    await socket.until(v1Reconnect, isEnded, "v1 reconnect end");
    const v2Final = socket2.events(v2).filter(isFrame).at(-1)!;
    const recFinal = socket.events(v1Reconnect).filter(isFrame).at(-1)!;
    const v2Exit = (socket2.events(v2).find((e) => "exit" in e)?.exit as Json)?._tag;
    steps.push([
      "end of command",
      {
        kind: v2Final.kind,
        running: v2Final.running,
        truncated: v2Final.truncated,
        text: v2Final.text,
        reconnectMatches: v2Final.text === recFinal.text && recFinal.running === false,
        exit: v2Exit,
      },
    ]);

    // Cut-off limits: live >64 KiB and settled >256 KiB.
    await socket.call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: `cmd-msg-big-${kind}`,
      threadId,
      messageId: `msg-big-${kind}`,
      text: "STREAM_BIG",
      attachments: [],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    const bigItemId = await (async () => {
      const deadline = Date.now() + 25_000;
      while (Date.now() < deadline) {
        const events = socket.events(threadSub);
        for (const entry of events) {
          const items =
            entry.kind === "snapshot"
              ? (((entry.snapshot as Json)?.turnItems as Json[] | undefined) ?? [])
              : entry.kind === "event" && (entry.event as Json)?.type === "turn-item.updated"
                ? [(entry.event as Json).payload as Json]
                : [];
          const found = items.find(
            (item) =>
              item?.type === "command_execution" && String(item.input ?? "").includes("big"),
          );
          if (found?.id) return String(found.id);
        }
        await sleep(30);
      }
      throw new Error(`${kind} timed out waiting for big command item`);
    })();

    const bigSub = socket.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: bigItemId,
    });
    await socket.until(bigSub, (q) => q.some(isFrame), "big initial frame");
    signal("big-1");
    await socket.until(
      bigSub,
      (q) => q.filter(isFrame).some((f) => f.truncated),
      "big truncated frame",
    );
    const bigLive = socket.events(bigSub).filter(isFrame).at(-1)!;
    steps.push([
      "live tail cut-off",
      {
        truncated: bigLive.truncated,
        running: bigLive.running,
        withinLimit: bigLive.text.length <= TERMINAL_OUTPUT_TAIL_CHARS,
        endsWithLastLine: bigLive.text.includes("live-line-1199"),
      },
    ]);

    signal("big-end");
    await socket.until(bigSub, isEnded, "big end");
    const bigFinal = socket.events(bigSub).filter(isFrame).at(-1)!;
    steps.push([
      "settled tail cut-off",
      {
        kind: bigFinal.kind,
        running: bigFinal.running,
        truncated: bigFinal.truncated,
        withinLimit: bigFinal.text.length <= TERMINAL_OUTPUT_TAIL_CHARS,
        endsWithLastLine: bigFinal.text.endsWith("final-11999 " + "y".repeat(20)),
      },
    ]);

    // Late subscriber on already-finished huge command gets bounded final output.
    const bigLate = socket2.send("orchestration.subscribeCommandOutput", {
      threadId,
      itemId: bigItemId,
    });
    await socket2.until(bigLate, isEnded, "big late end");
    const bigLateFinal = socket2.events(bigLate).filter(isFrame).at(-1)!;
    steps.push([
      "late settled subscriber",
      {
        count: socket2.events(bigLate).filter(isFrame).length,
        running: bigLateFinal.running,
        truncated: bigLateFinal.truncated,
        withinLimit: bigLateFinal.text.length <= TERMINAL_OUTPUT_TAIL_CHARS,
        matchesFinal: bigLateFinal.text === bigFinal.text,
      },
    ]);

    socket.close();
    socket2.close();
    return steps;
  } finally {
    await server.stop();
  }
}

const nodeSteps = await ask("node", 0);
const rustSteps = await ask("rust", 1);
const failed = compareSteps("command output", nodeSteps, rustSteps, args.includes("--show"));
if (args.includes("--keep")) console.log(`kept ${run}`);
process.exit(failed === 0 ? 0 : 1);
