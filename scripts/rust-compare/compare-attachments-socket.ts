#!/usr/bin/env node
// Uploads, sends and drops chat attachments on the Node server and the Rust
// server over their real sockets and upload routes.
//
//   node scripts/rust-compare/compare-attachments-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("attachments");

const png = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4]);
/** Random ids and signatures are each server's own. */
const normalise = (value: unknown): unknown =>
  JSON.parse(
    JSON.stringify(value ?? null, (key, part: unknown) => {
      if (key === "cause") return undefined;
      if (key === "expiresAt" && typeof part === "number") {
        return Math.round((part - Date.now()) / 60_000);
      }
      if (typeof part !== "string") return part;
      return part
        .replaceAll(
          /pending-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
          "pending-<uuid>",
        )
        .replace(/^(\/api\/(?:attachments\/upload|assets)\/)[^/]+/, "$1<token>");
    }),
  );

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, port);
  const base = `http://127.0.0.1:${server.port}`;
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const reply = await on.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
      return (reply.exit as { value?: Json }).value ?? {};
    };
    const create = (name: string, extra: Json) =>
      call(`upload link ${name}`, "attachments.createUploadUrl", {
        name: "shot.png",
        mimeType: "image/png",
        sizeBytes: png.length,
        ...extra,
      });
    const post = async (name: string, url: unknown, body: Buffer) => {
      if (typeof url !== "string") {
        steps.push([`upload ${name}`, "no link"]);
        return;
      }
      const response = await fetch(`${base}${url}`, { method: "POST", body: new Uint8Array(body) });
      steps.push([`upload ${name}`, { status: response.status, body: await response.text() }]);
    };
    const serve = async (name: string, id: unknown, extra: Json = {}) => {
      const reply = await socket.call("assets.createUrl", {
        resource: { _tag: "attachment", attachmentId: id, ...extra },
      });
      const value = (reply.exit as { value?: { relativeUrl: string } }).value;
      if (!value) {
        steps.push([name, normalise(outcomeOf(reply, normalise))]);
        return;
      }
      const response = await fetch(`${base}${value.relativeUrl}`);
      steps.push([
        name,
        {
          status: response.status,
          type: response.headers.get("content-type"),
          disposition: response.headers.get("content-disposition"),
          body: Buffer.from(await response.arrayBuffer()).toString("base64"),
        },
      ]);
    };

    const image = await create("image", {});
    await post("image with a wrong length", image.relativeUrl, png.subarray(0, 5));
    await post("image", image.relativeUrl, png);
    await post("image again", image.relativeUrl, png);
    await post("image replaced", image.relativeUrl, Buffer.from(png).reverse());
    await post(
      "with a forged link",
      typeof image.relativeUrl === "string" ? `${image.relativeUrl}x` : undefined,
      png,
    );
    await serve("image served", image.attachmentId);
    const text = await create("file", {
      type: "file",
      name: "Notes Ünï.TXT",
      mimeType: "text/plain",
      sizeBytes: 5,
    });
    await post("file", text.relativeUrl, Buffer.from("hello"));
    await serve("file served", text.attachmentId, { fileName: "Notes Ünï.TXT" });
    await create("svg without an extension", {
      type: "file",
      name: "drawing",
      mimeType: "image/svg+xml",
    });
    await create("odd extension", { type: "file", name: "a.part", mimeType: "x/y" });
    await create("large file", {
      type: "file",
      name: "big.bin",
      mimeType: "x/y",
      sizeBytes: 60_000_000,
    });
    await create("image too large", { sizeBytes: 20_000_000 });
    await create("empty", { sizeBytes: 0 });
    await create("wrong image type", { mimeType: "image/svg+xml" });
    await create("blank name", { name: "  " });
    await create("unknown type", { type: "other" });

    await call("delete", "attachments.delete", { attachmentId: image.attachmentId });
    await serve("deleted image", image.attachmentId);
    await call("delete again", "attachments.delete", { attachmentId: image.attachmentId });
    await call("delete blank", "attachments.delete", { attachmentId: " " });
    await call("delete outside", "attachments.delete", { attachmentId: "pending-../../x" });

    const upload = (extra: Json) => ({
      type: "image",
      name: "inline.png",
      mimeType: "image/png",
      sizeBytes: png.length,
      dataUrl: `data:image/png;base64,${png.toString("base64")}`,
      ...extra,
    });
    const persist = (name: string, attachments: unknown, threadId = "Thread One!") =>
      call(`persist ${name}`, "assets.persistChatAttachments", {
        threadId,
        messageId: "message-1",
        attachments,
      } as Json);
    const stored = await persist("two", [upload({}), upload({ name: "second.png" })]);
    const first = (stored.attachments as Json[] | undefined)?.[0];
    await serve("persisted served", first?.id);
    await call("delete a thread's", "attachments.delete", { attachmentId: first?.id as string });
    await serve("thread's still served", first?.id);
    await persist("another type", [upload({ mimeType: "image/gif" })]);
    await persist("wrong size", [upload({ sizeBytes: 3 })]);
    await persist("bad base64", [upload({ dataUrl: "data:image/png;base64,!!!" })]);
    await persist("no data url", [upload({ dataUrl: "hello" })]);
    await persist("not an image", [upload({ mimeType: "text/plain" })]);
    await persist("none", []);

    const narrow = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    await call(
      "upload link without permission",
      "attachments.createUploadUrl",
      {
        name: "a.png",
        mimeType: "image/png",
        sizeBytes: 1,
      },
      narrow,
    );
    await call("delete without permission", "attachments.delete", { attachmentId: "a" }, narrow);
    await call(
      "persist without permission",
      "assets.persistChatAttachments",
      { threadId: "t", messageId: "m", attachments: [] },
      narrow,
    );
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node", 4985);
const rust = await ask("rust", 4986);
const failed = compareSteps("Attachments", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
