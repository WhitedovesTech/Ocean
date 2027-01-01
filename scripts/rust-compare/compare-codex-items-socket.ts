#!/usr/bin/env node
// Has a stand-in Codex report one item of every kind a turn can hold, then
// leave some running when a turn fails, and compares the chat both servers
// keep: every row, its node and the reply.
//
//   node scripts/rust-compare/compare-codex-items-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("codex-items");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);

const PROMPTS = [
  ["every kind of item", "use every tool"],
  // Before the failed turn: the next one's input quotes what came before.
  ["hooks that warn and stop the turn", "run the hooks"],
  ["a question asked in a message", "ask in a message"],
  ["tools running when the turn fails", "leave the tools running"],
] as const;

interface Thread {
  readonly runs: ReadonlyArray<{ readonly ordinal: number; readonly status: string }>;
  readonly turnItems: ReadonlyArray<Json>;
  readonly nodes: ReadonlyArray<Json>;
  readonly messages: ReadonlyArray<Json>;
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
      providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  // Each server makes ids and times of its own; equal ids stay equal.
  const ids = new Map<string, string>();
  const own = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value)
        // A subagent's chat is named after its native id, which holds a process id.
        .replaceAll(/thread:subagent:[0-9a-f]{16}/g, "thread:subagent:<child>")
        .replaceAll(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g, "<time>")
        .replaceAll(
          /(?<=[:"])[A-Za-z0-9_-]{22}(?=[:"])|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
          (id) => {
            if (!ids.has(id)) ids.set(id, `<id${ids.size + 1}>`);
            return ids.get(id)!;
          },
        ),
    );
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
      threadId: "items",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "codex", model: "gpt-6.3-astra" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    for (const [index, [name, text]] of PROMPTS.entries()) {
      await call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: `send${index}`,
        threadId: "items",
        messageId: `m${index}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let thread: Thread;
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", {
          threadId: "items",
        })) as Thread;
        const status = thread.runs.find((entry) => entry.ordinal === index + 1)?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) break;
      }
      // What a settled turn still writes, such as a picture under the reply.
      await sleep(1_500);
      thread = (await call("orchestration.getThreadProjection", { threadId: "items" })) as Thread;
      const ofRun = (entry: Json) => String(entry.runId).endsWith(`:${index + 1}`);
      steps.push([
        `${name}: run`,
        thread.runs.find((entry) => entry.ordinal === index + 1)?.status,
      ]);
      // The card can be put away without an answer, once.
      const card = thread.turnItems.filter(ofRun).find((i) => i.type === "user_input_request");
      if (card !== undefined) {
        for (const attempt of ["dismiss", "dismiss-again"]) {
          const reply = (await socket.call("orchestration.dispatchCommand", {
            type: "thread.user-input.dismiss",
            commandId: attempt,
            threadId: "items",
            requestId: card.requestId,
          })) as { exit: { _tag: string; cause?: unknown } };
          const refused = JSON.stringify(reply.exit.cause ?? null).match(
            /"message":"([^"]*)"/,
          )?.[1];
          steps.push([`${name}: ${attempt}`, [reply.exit._tag, refused]]);
        }
        await sleep(500);
        const after = (await call("orchestration.getThreadProjection", {
          threadId: "items",
        })) as Thread & { readonly runtimeRequests: ReadonlyArray<Json> };
        steps.push([
          `${name}: after dismiss`,
          own([
            after.turnItems.find((i) => i.id === card.id),
            after.runtimeRequests.map((r) => [r.status, r.decision]),
            after.runs.map((r) => r.status),
          ]),
        ]);
      }
      for (const item of thread.turnItems.filter(ofRun)) {
        const native = (item.nativeItemRef as Json | null)?.nativeId;
        // The chat list leaves bodies out; opening the row fetches them.
        const full =
          item.type === "dynamic_tool"
            ? await call("orchestration.getTurnItem", { threadId: "items", itemId: item.id })
            : item;
        if (item.type === "dynamic_tool" && !(full as Json).item) {
          throw new Error(`${kind} answered a tool row without an item`);
        }
        const row = String(native).split(`-${String(item.threadId)}`)[0];
        steps.push([`${name}: row ${String(item.type)} ${row}`, own(full)]);
      }
      steps.push([`${name}: rows`, thread.turnItems.filter(ofRun).map((item) => item.type)]);
      steps.push([
        `${name}: tool nodes`,
        own(thread.nodes.filter((node) => ofRun(node) && node.kind === "tool_call")),
      ]);
      for (const spawned of thread.turnItems.filter((i) => ofRun(i) && i.type === "subagent")) {
        const child = (await call("orchestration.getThreadProjection", {
          threadId: spawned.childThreadId,
        })) as Thread;
        steps.push([`${name}: the subagent's row`, own(spawned)]);
        for (const item of child.turnItems) {
          const full =
            item.type === "dynamic_tool" || item.type === "file_change"
              ? await call("orchestration.getTurnItem", {
                  threadId: spawned.childThreadId,
                  itemId: item.id,
                })
              : item;
          if (item.type === "file_change") {
            steps.push([`${name}: subagent row ${String(item.type)} listed`, own(item)]);
          }
          steps.push([`${name}: subagent row ${String(item.type)}`, own(full)]);
        }
        steps.push([`${name}: subagent rows`, child.turnItems.map((item) => item.type)]);
      }
      steps.push([
        `${name}: reply`,
        thread.messages.filter((m) => ofRun(m) && m.role === "assistant").map((m) => m.text),
      ]);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
if (process.env.DEBUG_NODE) console.log(node.map((entry) => JSON.stringify(entry)).join("\n"));
const rust = await see("rust");
process.exitCode = compareSteps("Codex item", node, rust, false) === 0 ? 0 : 1;
