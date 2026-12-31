#!/usr/bin/env node
// An agent's uploads (`ocean_attachment_prepare_upload`,
// `ocean_attachment_discard`) and sending them
// (`ocean_thread_send_attachments`), asked the same things on the Node server
// and the Rust server by stand-in agents.
//
//   node scripts/rust-compare/compare-mcp-attachments-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-attachments");
const { run, args, sleep } = workspace;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main"],
    held: ["main", "other"],
  });
  await agent.chat("other");
  await agent.chat("done");
  await agent.chat("late");
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  const stored = () =>
    NodeFS.readdirSync(NodePath.join(state, "attachments")).filter((name) =>
      name.startsWith("pending-"),
    ).length;
  /** Ids, tokens and times differ between any two runs. */
  const settle = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null)
        .replace(/pending-[0-9a-f-]{36}/g, "pending-<id>")
        .replace(/\/api\/attachments\/upload\/[\w.-]+/g, "/api/attachments/upload/<token>")
        .replace(/(\\*"expiresAt\\*":)\d+/g, "$10")
        .replace(/(message(?::|%3A)mcp(?::|%3A)attachments(?::|%3A))[0-9a-f]{64}/g, "$1<digest>")
        // No machine can be linked to the Rust server yet, so it says nothing of one.
        .replace(
          / Thread ids belong to one environment: for a thread on a linked one, find it with `ocean_environment_links` and pass its `environmentId` to a tool that takes one\./g,
          "",
        )
        // A counter of everything either server has stored.
        .replace(/(\\*"sequence\\*":)\d+/g, "$10")
        .replaceAll(`:${agent.server.port}`, ":<port>"),
    );
  const step = (name: string, value: unknown) =>
    void steps.push([name, settle(agent.normalise(value))]);
  const tool = async (name: string, from: string, toolName: string, input: Json) => {
    const session = await agent.open(agent.tokenOf(from));
    const body = (await session.tool(toolName, input)).body as {
      result?: { structuredContent?: Record<string, unknown> };
    };
    step(name, body);
    return body.result?.structuredContent ?? {};
  };
  const prepare = (name: string, upload: Json, from = "main") =>
    tool(name, from, "ocean_attachment_prepare_upload", { upload });
  const discard = (name: string, attachmentId: unknown, from = "main") =>
    tool(name, from, "ocean_attachment_discard", { attachmentId: String(attachmentId) });

  try {
    const text = { type: "file", name: "notes.txt", mimeType: "text/plain", sizeBytes: 5 };
    const file = await prepare("a file", text);
    const sent = await fetch(String(file.uploadUrl), { method: "POST", body: "hello" });
    step("its bytes posted to the address given", {
      status: sent.status,
      body: await sent.text(),
    });
    step("pending files after the upload", stored());
    const image = await prepare("an image", {
      type: "image",
      name: "shot.png",
      mimeType: "image/png",
      sizeBytes: 4,
    });
    await prepare("an image of another kind", {
      type: "image",
      name: "shot.svg",
      mimeType: "image/svg+xml",
      sizeBytes: 4,
    });
    await prepare("too large", { ...text, sizeBytes: 60 * 1024 * 1024 });
    await prepare("with no name", { ...text, name: "   " });
    await prepare("with nothing to upload", {});
    await prepare("with wrong types", { type: "file", name: 4, mimeType: 4, sizeBytes: "5" });
    await prepare("of an unknown shape", { ...text, type: "video" });
    await prepare("of half a byte", { ...text, sizeBytes: 0.5 });
    await prepare("from a finished chat", text, "done");
    await discard("another chat discards it", file.attachmentId, "other");
    step("pending files still there", stored());
    await discard("its own chat discards it", file.attachmentId);
    step("pending files after the discard", stored());
    await discard("discarding it again", file.attachmentId);
    await discard("discarding one never prepared", "pending-nothing");
    await discard("discarding the unsent image", image.attachmentId);

    /** A prepared upload as `ocean_thread_send_attachments` names it. */
    const uploaded = async (name: string, bytes: string, upload: Json = text) => {
      const { attachmentId, uploadUrl } = await prepare(`prepare ${name}`, {
        ...upload,
        sizeBytes: bytes.length,
      });
      await (await fetch(String(uploadUrl), { method: "POST", body: bytes })).arrayBuffer();
      return { ...upload, id: String(attachmentId), sizeBytes: bytes.length };
    };
    const send = (name: string, input: Json, from = "main") =>
      tool(name, from, "ocean_thread_send_attachments", input);
    // A sent message reaches the agent on one server sooner than on the other.
    const read = async (name: string, threadId: string) => {
      await sleep(3_000);
      return tool(name, "main", "ocean_thread_read", { threadId, view: "messages" });
    };

    const note = await uploaded("a note to send", "hello");
    const keyed = {
      threadId: "other",
      message: "see the note",
      attachments: [note],
      clientRequestId: "s1",
    };
    await send("a file to another chat", keyed);
    // The name Ocean gave the copy the chat now holds.
    const claimed = NodeFS.readdirSync(NodePath.join(state, "attachments"))
      .filter((name) => !name.startsWith("pending-") && name.endsWith(".txt"))
      .map((name) => name.slice(0, -".txt".length))[0];
    step("a copy the chat holds", claimed !== undefined);
    const held = { ...note, id: claimed ?? note.id };
    await send("the same send again", keyed);
    await send("the same key with other words", { ...keyed, message: "another" });
    step("pending files after sending", stored());
    await read("the chat it went to", "other");
    await send("a file the chat already holds", { threadId: "other", attachments: [held] });
    await send("a file another chat holds", { threadId: "done", attachments: [held] });
    const picture = await uploaded("a picture to send", "png!", {
      type: "image",
      name: "shot.png",
      mimeType: "image/png",
    });
    await send("a picture to a finished chat", { threadId: "late", attachments: [picture] });
    await read("the finished chat", "late");
    const own = await uploaded("a note for itself", "mine");
    await send("a file to its own chat", { attachments: [own], clientRequestId: "s2" });
    const never = await prepare("prepare a file never uploaded", text);
    await send("a file never uploaded", {
      threadId: "other",
      attachments: [{ ...text, id: String(never.attachmentId) }],
    });
    const twice = await uploaded("a note named twice", "twice");
    await send("the same file twice", { threadId: "other", attachments: [twice, twice] });
    step("pending files after a refused send", stored());
    await send("to no chat", { threadId: "nowhere", attachments: [twice] });
    await send("with no attachment", { threadId: "other", attachments: [] });
    await send("with nothing", { threadId: "other" });
    await agent.chat("gone");
    await send("from a finished chat", { threadId: "other", attachments: [twice] }, "gone");
    await tool("archive the finished chat", "main", "ocean_thread_organize", {
      action: "archive",
      threadId: "gone",
    });
    await send("to an archived chat", { threadId: "gone", attachments: [twice] });
  } finally {
    await agent.close();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("MCP attachments", node, rust, args.includes("--show")) ? 1 : 0;
