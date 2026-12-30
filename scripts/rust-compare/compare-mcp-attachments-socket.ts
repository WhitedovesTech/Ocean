#!/usr/bin/env node
// An agent's pending uploads (`ocean_attachment_prepare_upload` and
// `ocean_attachment_discard`), asked the same things on the Node server and the
// Rust server by stand-in agents.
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
const { run, args } = workspace;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main"],
    held: ["main", "other"],
  });
  await agent.chat("other");
  await agent.chat("done");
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
