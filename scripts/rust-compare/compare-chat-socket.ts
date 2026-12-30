#!/usr/bin/env node
// Starts chats on the Node server and the Rust server over their real sockets,
// with a stand-in for the agent program, and compares what each stored.
//
//   node scripts/rust-compare/compare-chat-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args, outcomeOf, sleep, project } = openWorkspace("chat");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

const image = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]);

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, port)).stop();
    NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
  }
  const server = await start(kind, port);
  try {
    const socket = await connect(server);
    const ids = new Map<string, string>();
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => (key === "cause" ? undefined : part))
          .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>")
          .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) => {
            if (!ids.has(id)) ids.set(id, `<id ${ids.size + 1}>`);
            return ids.get(id)!;
          }),
      );
    const call = async (name: string, tag: string, payload: Json) => {
      const result = outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
      steps.push([name, normalise(result)]);
      return result;
    };

    const upload = async (name: string) => {
      const link = outcomeOf(
        await socket.call("attachments.createUploadUrl", {
          type: "image",
          name,
          mimeType: "image/png",
          sizeBytes: image.length,
        }),
        (value) => value,
      ) as { success: { attachmentId: string; uploadUrl?: string; relativeUrl?: string } };
      const url = link.success.uploadUrl ?? link.success.relativeUrl!;
      const response = await fetch(new URL(url, `http://127.0.0.1:${server.port}`), {
        method: "POST",
        headers: { "content-type": "image/png" },
        body: image,
      });
      if (!response.ok) throw new Error(`${kind} upload failed: ${response.status}`);
      return {
        type: "image",
        id: link.success.attachmentId,
        name,
        mimeType: "image/png",
        sizeBytes: image.length,
      };
    };

    const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
    await call("project", "projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    const launch = (commandId: string, threadId: string, more: Json = {}) => ({
      commandId,
      threadId,
      projectId: "p1",
      title: "Chat",
      modelSelection,
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      ...more,
    });

    /** Waits for the thread's runs to end, then returns what it holds. */
    const settled = async (threadId: string, runs: number) => {
      const deadline = Date.now() + 30_000;
      for (;;) {
        const reply = outcomeOf(
          await socket.call("orchestration.getThreadProjection", { threadId }),
          (value) => value,
        ) as { success?: { runs: Array<{ status: string }>; messages: Json[] } };
        const found = reply.success;
        if (
          found &&
          found.runs.length === runs &&
          found.runs.every((one) => one.status === "completed")
        ) {
          // The checkpoint and the session's last updates follow the run.
          await sleep(1_500);
          return found;
        }
        if (Date.now() > deadline) return reply;
        await sleep(200);
      }
    };
    const messages = async (name: string, threadId: string, runs: number) => {
      const found = (await settled(threadId, runs)) as { messages?: Json[] };
      steps.push([
        name,
        normalise(
          found.messages?.map((message) => ({
            role: message.role,
            text: message.text,
            attachments: (message.attachments as Json[] | undefined)?.map((attachment) => ({
              name: attachment.name,
              sizeBytes: attachment.sizeBytes,
              ownCopy: String(attachment.id).startsWith(threadId),
            })),
            createdBy: message.createdBy,
          })) ?? found,
        ),
      ]);
    };
    const status = (result: Json) => ({
      resumed: (result.success as Json | undefined)?.resumed,
    });

    const first = await upload("first.png");
    const launched = await socket.call(
      "orchestration.launchThread",
      launch("l1", "with-file", {
        initialMessage: { messageId: "m1", text: "look", attachments: [first] },
      }),
    );
    steps.push(["launch with a file", status(outcomeOf(launched, (value) => value) as Json)]);
    await messages("its messages", "with-file", 1);

    await call("send another", "orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "d1",
      threadId: "with-file",
      messageId: "m2",
      text: "again",
      attachments: [await upload("second.png")],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    await messages("both turns", "with-file", 2);
    await call("a file that is gone", "orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "d2",
      threadId: "with-file",
      messageId: "m3",
      text: "lost",
      attachments: [{ ...first, id: "pending-00000000-0000-4000-8000-000000000000" }],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });

    await socket.call("orchestration.launchThread", launch("l2", "empty"));
    const reused = await socket.call(
      "orchestration.launchThread",
      launch("l3", "empty", {
        reuseExistingThread: true,
        initialMessage: { messageId: "m4", text: "later", attachments: [] },
      }),
    );
    steps.push(["start in an empty thread", status(outcomeOf(reused, (v) => v) as Json)]);
    await messages("the reused thread", "empty", 1);
    await call(
      "start in a used thread",
      "orchestration.launchThread",
      launch("l4", "empty", {
        reuseExistingThread: true,
        initialMessage: { messageId: "m5", text: "no", attachments: [] },
      }),
    );
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node", 4987);
const rust = await ask("rust", 4988);
const failed = compareSteps("Chat", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
