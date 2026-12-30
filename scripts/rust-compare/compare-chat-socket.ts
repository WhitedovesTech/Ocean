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

const { connect, restrictedCookie, start, run, args, outcomeOf, sleep, project } =
  openWorkspace("chat");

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
            context: message.context ?? null,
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
    // Only the server says a message is a guest's.
    await call("claim to be a guest", "orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "d-guest",
      threadId: "with-file",
      messageId: "m-guest",
      text: "not a guest",
      attachments: [],
      context: {
        version: 1,
        records: [],
        guest: { guestMessageId: "gm1", name: "Sam", text: "not a guest", shareId: "s1" },
      },
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    await messages("the claim", "with-file", 3);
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

    NodeFS.writeFileSync(NodePath.join(project, "stray.js"), "1;\n");
    const threadIds = ["empty", "nope", "empty"];
    await call("titles", "orchestration.getThreadTitles", { threadIds });
    await call("no titles", "orchestration.getThreadTitles", { threadIds: [] });
    await call("link metadata", "orchestration.getThreadLinkMetadata", { threadIds });
    // A worktree is matched by where it leads, however its path is written.
    const folder = NodePath.join(project, "Tree");
    NodeFS.mkdirSync(NodePath.join(folder, "Inner"), { recursive: true });
    // Where it lands in the log varies with session news still arriving.
    const bound = await socket.call("orchestration.dispatchCommand", {
      type: "thread.metadata.update",
      commandId: "bind",
      threadId: "empty",
      worktreePath: NodePath.join(folder, "Inner"),
    });
    steps.push(["bind a worktree", "success" in (outcomeOf(bound, (v) => v) as Json)]);
    const inWorktree = async (name: string, worktreePath: string) => {
      await call(name, "orchestration.getWorktreeThreadIds", { worktreePath });
    };
    await inWorktree("its folder", NodePath.join(folder, "Inner"));
    await inWorktree("a folder above", folder);
    await inWorktree("another spelling", `${folder.toUpperCase().replaceAll("\\", "/")}/`);
    await inWorktree("a folder beside", `${folder}-other`);
    await inWorktree("a folder below", NodePath.join(folder, "Inner", "deeper"));

    // A turn that ignores Stop is force stopped.
    await socket.call(
      "orchestration.launchThread",
      launch("l5", "held", {
        initialMessage: { messageId: "m6", text: "keep this turn open", attachments: [] },
      }),
    );
    const runs = async (threadId: string) => {
      const reply = outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId }),
        (value) => value,
      ) as { success?: { runs: Array<{ status: string }> } };
      return reply.success?.runs.map((one) => one.status) ?? [];
    };
    const turning = Date.now() + 30_000;
    while (Date.now() < turning && !(await runs("held")).includes("running")) await sleep(200);
    await sleep(1_500);
    const stop = (name: string, payload: Json) =>
      call(name, "orchestration.forceStopThread", payload);
    await stop("force stop a run that was replaced", { threadId: "held", runId: "nope" });
    await stop("force stop", { threadId: "held" });
    await sleep(2_000);
    steps.push(["after the force stop", await runs("held")]);
    await stop("force stop it again", { threadId: "held" });
    await stop("force stop a finished thread", { threadId: "empty" });
    await stop("force stop an unknown thread", { threadId: "nope" });
    // The stream's first value: none predicted yet.
    for (const threadId of ["empty", "nope"]) {
      steps.push([
        `prompt suggestion of ${threadId}`,
        await socket.call("orchestration.subscribePromptSuggestion", { threadId }),
      ]);
    }
    const script = (name: string, scriptPath: string) =>
      call(name, "orchestration.getWorkflowScript", { threadId: "empty", scriptPath });
    // Both servers share the test home, so the first one's folder is removed.
    const claude = NodePath.join(run, "home", ".claude", "projects");
    NodeFS.rmSync(claude, { recursive: true, force: true });
    await script("a script before Claude has a folder", NodePath.join(project, "no.js"));
    NodeFS.mkdirSync(claude, { recursive: true });
    const workflow = NodePath.join(claude, "flow.js");
    NodeFS.writeFileSync(workflow, "export default 'ok';\n");
    // Past the cap, with a character split across it.
    const long = NodePath.join(claude, "long.js");
    NodeFS.writeFileSync(long, `//${"x".repeat(256 * 1024 - 3)}é and more`);
    const read = async (name: string, scriptPath: string) => {
      const reply = outcomeOf(
        await socket.call("orchestration.getWorkflowScript", { threadId: "empty", scriptPath }),
        (value) => value,
      ) as { success?: { scriptPath: string; contents: string; truncated: boolean } };
      const found = reply.success;
      steps.push([
        name,
        found && {
          file: NodePath.basename(found.scriptPath),
          length: found.contents.length,
          end: found.contents.slice(-12),
          truncated: found.truncated,
        },
      ]);
    };
    await read("a workflow script", workflow);
    await read("a script longer than the cap", long);
    await script("a script that is not there", NodePath.join(claude, "no.js"));
    await script("a script with another name", NodePath.join(claude, "no.txt"));
    await script("a script outside Claude's folder", NodePath.join(project, "stray.js"));
    await script("a relative script", "no.js");
    await call("children of a thread with none", "orchestration.getNativeChildWork", {
      threadId: "empty",
    });
    await call("stop a workflow that is not there", "orchestration.stopWorkflow", {
      threadId: "empty",
      subagentId: "node:none",
    });

    // A request with a wrong type is refused before anything reads it, so a
    // caller that may not manage providers cannot turn a queued message into a
    // sign-out by hiding its files.
    const limited = await connect(
      server,
      await restrictedCookie(server, ["orchestration:read", "orchestration:operate"]),
    );
    const limitedCall = async (name: string, tag: string, payload: Json) => {
      steps.push([name, normalise(outcomeOf(await limited.call(tag, payload), (value) => value))]);
    };
    await socket.call(
      "orchestration.launchThread",
      launch("l6", "queueing", {
        initialMessage: { messageId: "m7", text: "keep this turn open", attachments: [] },
      }),
    );
    const queueingBy = Date.now() + 30_000;
    while (Date.now() < queueingBy && !(await runs("queueing")).includes("running")) {
      await sleep(200);
    }
    const queue = (commandId: string, messageId: string, attachments: unknown[]) =>
      socket.call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId,
        threadId: "queueing",
        messageId,
        text: "next",
        attachments,
        modelSelection,
        dispatchMode: { type: "queue_after_active" },
        createdBy: "user",
        creationSource: "web",
      });
    await queue("q1", "m8", [await upload("queued.png")]);
    await queue("q2", "m9", []);
    const queued = async () => {
      const reply = outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId: "queueing" }),
        (value) => value,
      ) as {
        success: {
          runs: Array<{ id: string; status: string; userMessageId: string }>;
          messages: Array<{ id: string; text: string; attachments: unknown[] }>;
        };
      };
      return reply.success.runs
        .filter((one) => one.status === "queued")
        .map((one) => {
          const message = reply.success.messages.find((m) => m.id === one.userMessageId)!;
          return { id: one.id, text: message.text, files: message.attachments.length };
        });
    };
    const [withFile, without] = await queued();
    const edit = (commandId: string, runId: string, more: Json) => ({
      type: "queued-run.edit",
      commandId,
      threadId: "queueing",
      runId,
      text: "/logout",
      ...more,
    });
    for (const [index, attachments] of [false, "", 0, {}].entries()) {
      await limitedCall(
        `sign out with attachments ${JSON.stringify(attachments)}`,
        "orchestration.dispatchCommand",
        edit(`w${index}`, withFile!.id, { attachments }),
      );
    }
    steps.push(["queued after the refusals", (await queued()).map(({ id: _, ...one }) => one)]);
    // The stored queue below is the proof; where the edit lands in the log
    // varies with session news still arriving.
    const kept = await limited.call("orchestration.dispatchCommand", edit("w4", withFile!.id, {}));
    steps.push(["sign out keeping the files", "success" in (outcomeOf(kept, (v) => v) as Json)]);
    await limitedCall(
      "sign out with no file to keep",
      "orchestration.dispatchCommand",
      edit("w5", without!.id, { attachments: null }),
    );
    steps.push(["queued after the edits", (await queued()).map(({ id: _, ...one }) => one)]);
    const send = {
      type: "message.dispatch",
      threadId: "queueing",
      messageId: "m10",
      text: "/logout",
      attachments: [],
      dispatchMode: { type: "queue_after_active" },
      createdBy: "user",
      creationSource: "web",
    };
    for (const [name, wrong] of Object.entries({
      "text that is a number": { text: 7 },
      "files that are a word": { text: "no", attachments: "x" },
      "a file with another type": { text: "no", attachments: [{ ...first, type: "video" }] },
      "an unknown way to send": { text: "no", dispatchMode: { type: "later" } },
      "a queue flag that is false": { text: "no", explicitQueue: false },
    })) {
      await call(`send ${name}`, "orchestration.dispatchCommand", {
        ...send,
        commandId: name,
        ...wrong,
      });
    }
    for (const [name, wrong] of Object.entries({
      "files that are not a list": { messageId: "m11", text: "/logout", attachments: {} },
      "text that is missing": { messageId: "m12", attachments: [] },
    })) {
      await limitedCall(
        `launch with ${name}`,
        "orchestration.launchThread",
        launch(name, name, { initialMessage: wrong }),
      );
    }
    await limitedCall("project scripts that are a word", "projects.mutate", {
      type: "project.update",
      commandId: "scripts",
      projectId: "p1",
      scripts: "x",
    });
    // Node decodes a request before it asks what the caller may do.
    const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    const complete = { ...send, commandId: "reader", text: "hello" };
    for (const [name, payload] of Object.entries({
      nothing: {},
      "a send with parts missing": { type: "message.dispatch", text: "/logout", attachments: [] },
      "a whole send": complete,
    })) {
      steps.push([
        `a reader dispatches ${name}`,
        normalise(
          outcomeOf(await reader.call("orchestration.dispatchCommand", payload), (value) => value),
        ),
      ]);
    }
    reader.close();
    for (const [index, one] of (await queued()).entries()) {
      await socket.call("orchestration.dispatchCommand", {
        type: "queued-run.cancel",
        commandId: `c${index}`,
        threadId: "queueing",
        runId: one.id,
      });
    }
    await stop("force stop the queueing thread", { threadId: "queueing" });
    limited.close();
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
