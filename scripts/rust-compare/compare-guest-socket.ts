#!/usr/bin/env node
// Guest links on a server with no Ocean Connect tunnel: what `guestShare.create`
// refuses, and to whom, and what every `/api/guest` route answers to someone
// with no link. Rust has no tunnel yet, so this is all of guest links it has.
//
//   node scripts/rust-compare/compare-guest-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, restrictedCookie, outcomeOf, args } = openWorkspace("guest");

const REDEEM = "/api/guest/redeem";
const redeem = (body: string): [string, string, string] => ["POST", REDEEM, body];
const named = (name: unknown) =>
  redeem(JSON.stringify({ credential: "abc.def", name } as Record<string, unknown>));

const REQUESTS: Array<[label: string, request: [method: string, path: string, body?: string]]> = [
  ["a link nobody made", named("Sam")],
  ["a name with spaces around it", named("  Sam  ")],
  ["a name of 40", named("a".repeat(40))],
  ["a name of 41", named("a".repeat(41))],
  ["a name of two lines", named("Sam\nOwner")],
  ["a name that reads backwards", named("Sam\u202Eenwo")],
  ["no name", named(undefined)],
  ["a blank name", named("   ")],
  ["no credential", redeem(JSON.stringify({ name: "Sam" }))],
  ["not JSON", redeem("{")],
  ["a body too large", redeem(JSON.stringify({ name: "a".repeat(70_000) }))],
  ["the session", ["GET", "/api/guest/session?share=x"]],
  ["the session of no share", ["GET", "/api/guest/session"]],
  ["a message", ["POST", "/api/guest/messages?share=x", JSON.stringify({ text: "hi" })]],
  ["the stream", ["GET", "/api/guest/stream?share=x"]],
  ...["render", "item", "command-output"].flatMap((route): Array<[string, [string, string]]> => [
    [route, ["GET", `/api/guest/${route}?share=x&item=y`]],
    [`${route} of nothing`, ["GET", `/api/guest/${route}?share=x&item=`]],
  ]),
  ["history", ["GET", "/api/guest/history?share=x&cursor=c"]],
  ["history from nowhere", ["GET", "/api/guest/history?share=x"]],
  ["an attachment", ["GET", "/api/guest/attachment?share=x&id=a"]],
  ["an attachment with no id", ["GET", "/api/guest/attachment?share=x"]],
  ["a host image", ["GET", "/api/guest/media?share=x&path=C%3A%5Ca.png"]],
  ["a host image with no path", ["GET", "/api/guest/media"]],
];

async function ask(kind: Kind) {
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  for (const [label, [method, path, body]] of REQUESTS) {
    const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
      method,
      ...(body === undefined ? {} : { body, headers: { "content-type": "application/json" } }),
    });
    steps.push([
      label,
      {
        status: response.status,
        type: response.headers.get("content-type")?.split(";")[0] ?? null,
        cache: response.headers.get("cache-control"),
        body: await response.text(),
      },
    ]);
  }
  const owner = await connect(server);
  const create = async (socket: typeof owner) =>
    outcomeOf(await socket.call("guestShare.create", { threadId: "thread-nobody-has" }), (v) => v);
  steps.push(["a link while sharing is off", await create(owner)]);
  await owner.call("server.updateSettings", { patch: { guestSharingEnabled: true } });
  steps.push(["a link with no tunnel", await create(owner)]);
  for (const scopes of [["orchestration:read"], ["access:write"]]) {
    const narrow = await connect(server, await restrictedCookie(server, scopes));
    steps.push([`a link asked for with only ${scopes.join()}`, await create(narrow)]);
    narrow.close();
  }
  owner.close();
  await server.stop();
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Guest links", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
