#!/usr/bin/env node
// Answers a question of a stand-in Claude Code with a picture, and compares
// what the chat keeps and what Claude is told.
//
//   node scripts/rust-compare/compare-answer-files-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("answer-files");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
const image = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64",
);

interface Thread {
  readonly runs: ReadonlyArray<{ readonly status: string }>;
  readonly turnItems: ReadonlyArray<Json>;
  readonly runtimeRequests: ReadonlyArray<{ readonly id: string; readonly status: string }>;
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
  // Each server has folders, times and ids of its own.
  const own = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null);
    for (const form of [state, state.replaceAll("\\", "/")]) {
      const once = JSON.stringify(form).slice(1, -1);
      text = text.replaceAll(JSON.stringify(once).slice(1, -1), "<state>");
      text = text.replaceAll(once, "<state>").replaceAll(form, "<state>");
    }
    return JSON.parse(
      text
        .replaceAll(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g, "<time>")
        .replaceAll(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "<uuid>")
        .replaceAll(/toolu-ask-\d+-\d+/g, "toolu-ask")
        .replaceAll(/(?<=[:"])[A-Za-z0-9_-]{22}(?=[:"])/g, "<id>"),
    ) as unknown;
  };
  try {
    const socket = await connect(server);
    const ask = async (tag: string, payload: Json) =>
      (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown; cause?: unknown };
      };
    const call = async (tag: string, payload: Json) => {
      const reply = await ask(tag, payload);
      if (reply.exit._tag !== "Success") {
        throw new Error(`${kind} ${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    const projection = async () =>
      (await call("orchestration.getThreadProjection", { threadId: "ask" })) as Thread;
    const until = async (done: (thread: Thread) => boolean) => {
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        const thread = await projection();
        if (done(thread) || Date.now() > deadline) return thread;
      }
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
      threadId: "ask",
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
    await call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "send",
      threadId: "ask",
      messageId: "m0",
      text: "ask me the way",
      attachments: [],
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    const asked = await until((thread) =>
      thread.runtimeRequests.some((entry) => entry.status === "pending"),
    );
    const request = asked.runtimeRequests.find((entry) => entry.status === "pending")!;
    const card = asked.turnItems.find((item) => item.type === "user_input_request")!;
    const question = (card.questions as ReadonlyArray<{ id: string }>)[0]!.id;
    const link = (await call("attachments.createUploadUrl", {
      type: "image",
      name: "map.png",
      mimeType: "image/png",
      sizeBytes: image.length,
    })) as { attachmentId: string; uploadUrl?: string; relativeUrl?: string };
    const url = link.uploadUrl ?? link.relativeUrl!;
    const uploaded = await fetch(new URL(url, `http://127.0.0.1:${server.port}`), {
      method: "POST",
      headers: { "content-type": "image/png" },
      body: image,
    });
    if (!uploaded.ok) throw new Error(`${kind} upload failed: ${uploaded.status}`);
    const reply = await ask("orchestration.dispatchCommand", {
      type: "runtime-request.respond",
      commandId: "answer",
      threadId: "ask",
      requestId: request.id,
      answers: { [question]: "Left" },
      attachmentsByQuestionId: {
        [question]: [
          {
            type: "image",
            id: link.attachmentId,
            name: "map.png",
            mimeType: "image/png",
            sizeBytes: image.length,
          },
        ],
      },
      createdBy: "user",
      creationSource: "web",
    });
    const refused = JSON.stringify(reply.exit.cause ?? null).match(/"message":"([^"]*)"/)?.[1];
    steps.push(["answer", [reply.exit._tag, refused ?? null]]);
    const after = await until((thread) => thread.runs[0]?.status === "completed");
    steps.push(["run", after.runs.map((entry) => entry.status)]);
    const answered = after.turnItems.find((item) => item.type === "user_input_request");
    steps.push(["the card", own([answered?.status, answered?.questionAnswer])]);
    steps.push([
      "Claude was told",
      own(
        NodeFS.readFileSync(log, "utf8")
          .split("\n")
          .filter(Boolean)
          .map((line) => (JSON.parse(line) as { answered?: unknown }).answered)
          .filter((answers) => answers !== undefined),
      ),
    ]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Answer files", node, rust, false) === 0 ? 0 : 1;
