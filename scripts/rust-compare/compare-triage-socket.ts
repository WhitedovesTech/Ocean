#!/usr/bin/env node
// Asks the Node server and the Rust server to prepare a triage session, which
// Ocean has off, and compares every reply.
//
//   node scripts/rust-compare/compare-triage-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args, restrictedCookie } = openWorkspace("triage");

const PAYLOADS: ReadonlyArray<readonly [name: string, payload: Json]> = [
  ["a bare client", { client: {} }],
  [
    "a described client",
    {
      client: {
        label: "laptop",
        deviceType: "desktop",
        os: "Windows",
        osMajorVersion: 11,
        surface: "web",
        webDeployment: "server",
        browser: "Edge",
        appVersion: "1.0.0",
      },
    },
  ],
  ["keys it does not know", { client: { other: 1 }, more: true }],
  ["no client", {}],
  ["a client that is not an object", { client: "me" }],
  ["a blank label", { client: { label: "  " } }],
  ["an unknown device", { client: { deviceType: "watch" } }],
  ["an unknown surface", { client: { surface: "car" } }],
  ["a version that is not whole", { client: { osMajorVersion: 1.5 } }],
];

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    for (const [who, cookie] of [
      ["owner", server.cookie],
      ["reader", await restrictedCookie(server, ["orchestration:read"])],
    ] as const) {
      const socket = await connect(server, cookie);
      // A reader is refused for its permission. With a payload no one may send,
      // Node refuses the payload first and the Rust server the permission, as
      // it does for every method.
      for (const [name, payload] of who === "owner" ? PAYLOADS : PAYLOADS.slice(0, 3)) {
        const reply = (await socket.call("server.prepareTriage", payload)) as {
          exit?: { _tag: string; cause?: Array<{ _tag: string; error?: unknown }> };
        };
        const cause = reply.exit?.cause?.[0];
        // A refused payload is worded by each decoder; that it is one is not.
        steps.push([
          `${who}: ${name}`,
          [reply.exit?._tag, cause?._tag, cause?._tag === "Fail" ? cause.error : null],
        ]);
      }
      socket.close();
    }
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Triage", node, rust, args.includes("--show"));
if (failed === 0)
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
