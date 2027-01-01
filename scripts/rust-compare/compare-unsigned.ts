#!/usr/bin/env node
// Every route both servers have, asked by callers who never signed in: with
// nothing, a made-up token or a made-up cookie, directly and as Tailscale Serve
// forwards a request from another machine. Status and body are compared, and
// nothing private may come back.
//
//   node scripts/rust-compare/compare-unsigned.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { fakeAgentSettings } from "./decoy.ts";
import { type DesktopServer, type Kind, startDesktop, testProfile } from "./desktop-server.ts";
import { openWorkspace } from "./socket-servers.ts";
import { OWN } from "./own-capabilities.ts";

const { args, run } = openWorkspace("unsigned");
const rustBin = args[args.indexOf("--rust-bin") + 1]!;
const webDir = NodePath.join(run, "web");

const ROUTES: ReadonlyArray<readonly [method: string, path: string]> = [
  ["GET", "/.well-known/ocean/environment"],
  ["GET", "/api/auth/session"],
  ["POST", "/api/auth/browser-session"],
  ["POST", "/oauth/token"],
  ["POST", "/api/auth/websocket-ticket"],
  ["POST", "/api/auth/websocket-ticket/voice"],
  ["POST", "/api/auth/pairing-token"],
  ["POST", "/api/auth/pairing-links/revoke"],
  ["POST", "/api/auth/clients/revoke"],
  ["POST", "/api/auth/clients/revoke-others"],
  ["POST", "/api/auth/connect-devices/approve"],
  ["POST", "/api/auth/connect-devices/revoke"],
  ["GET", "/api/assets/made-up/file.png"],
  ["POST", "/api/attachments/upload/made-up"],
  ["GET", "/api/orchestration/shell"],
  ["GET", "/api/orchestration/threads/made-up/history"],
  ["POST", "/api/observability/v1/traces"],
  ["GET", "/api/device-hub/"],
  ["POST", "/api/device-hub/session"],
  ["POST", "/api/voice/transcribe"],
  ["POST", "/api/voice/cloud/openai/transcribe"],
  ["GET", "/api/voice/cloud/keys"],
  ["POST", "/api/voice/cloud/openai/key"],
  ["POST", "/api/voice/cloud/openrouter/sign-in"],
  ["POST", "/api/voice/cloud/openrouter/sign-in/code"],
  ["POST", "/api/voice/cloud/openrouter/sign-in/status"],
  ["GET", "/api/voice/cloud/openrouter/models"],
  ["GET", "/api/voice/status"],
  ["GET", "/api/voice/models"],
  ["POST", "/api/voice/models/prepare"],
  ["POST", "/api/voice/models/unload"],
  ["POST", "/api/voice/models/link"],
  ["POST", "/api/voice/models/select"],
  ["POST", "/api/voice/acceleration"],
  ["POST", "/api/voice/model-unload-timeout"],
  ["POST", "/api/voice/post-process"],
];
const SOCKETS = [
  "/ws?orchestrationProtocol=2",
  "/ws?orchestrationProtocol=2&wsTicket=made-up",
  "/ws?orchestrationProtocol=2&wsToken=made-up",
  "/ws/voice",
];

const BODIES: Record<string, string> = {
  "/api/auth/browser-session": JSON.stringify({ credential: "made-up" }),
  "/oauth/token": new URLSearchParams({
    grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
    subject_token: "made-up",
    subject_token_type: "urn:ocean:params:oauth:token-type:environment-bootstrap",
    requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
  }).toString(),
};

const PROXIED = {
  host: "box.example-tailnet.ts.net",
  origin: "https://box.example-tailnet.ts.net",
  "x-forwarded-for": "100.101.102.103",
  "x-forwarded-proto": "https",
  "x-forwarded-host": "box.example-tailnet.ts.net",
  "tailscale-user-login": "someone@example.com",
};

function ask(
  port: number,
  method: string,
  path: string,
  headers: Record<string, string>,
  body?: string,
) {
  return new Promise<{ status: number; type: string; body: unknown; cookie: boolean }>(
    (resolve, reject) => {
      const request = NodeHttp.request(
        { host: "127.0.0.1", port, path, method, headers },
        (response) => {
          let text = "";
          response.on("data", (chunk: Buffer) => (text += String(chunk)));
          response.on("end", () => {
            const type = String(response.headers["content-type"] ?? "").split(";")[0]!;
            let parsed: unknown = text.length > 200 ? "<long>" : text;
            try {
              const json = JSON.parse(text) as Record<string, unknown>;
              delete json.traceId;
              parsed = json;
            } catch {
              if (type === "text/html") parsed = "<page>";
            }
            resolve({
              status: response.statusCode!,
              type,
              body: parsed,
              cookie: response.headers["set-cookie"] !== undefined,
            });
          });
        },
      );
      // A server may just close the connection on a caller it refuses.
      request.on("error", (error: NodeJS.ErrnoException) => {
        if (error.code !== "ECONNRESET") reject(error);
        else resolve({ status: 0, type: "", body: "closed", cookie: false });
      });
      // A socket upgrade that is accepted would answer here; none may be.
      request.on("upgrade", (response, socket) => {
        socket.destroy();
        resolve({ status: response.statusCode!, type: "", body: "upgraded", cookie: false });
      });
      request.end(body);
    },
  );
}

/** Strips what names one run, and puts keys in one order. */
const stable = (value: unknown, server: DesktopServer) =>
  JSON.stringify(value, (key, part: unknown) => {
    if (key === "environmentId" || key === "serverVersion" || key === "label") return "<own>";
    return part !== null && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)))
      : part;
  }).replaceAll(String(server.port), "<port>");

async function answers(server: DesktopServer) {
  const results: Array<[string, string]> = [];
  const callers: Array<[string, Record<string, string>]> = [
    ["nobody", {}],
    ["a made-up token", { authorization: "Bearer made-up" }],
    ["a made-up cookie", { cookie: `ocean_session_${server.port}=made-up` }],
  ];
  for (const [from, forwarded] of [
    ["", {}],
    [", forwarded", PROXIED],
  ] as const) {
    for (const [caller, identity] of callers) {
      const headers = { ...forwarded, ...identity };
      for (const [method, path] of ROUTES) {
        const body = method === "POST" ? (BODIES[path] ?? "{}") : undefined;
        const type =
          path === "/oauth/token" ? "application/x-www-form-urlencoded" : "application/json";
        const reply = await ask(
          server.port,
          method,
          path,
          {
            ...headers,
            "x-ocean-orchestration-protocol": "2",
            ...(body === undefined
              ? {}
              : { "content-type": type, "content-length": String(Buffer.byteLength(body)) }),
          },
          body,
        );
        results.push([`${method} ${path} by ${caller}${from}`, stable(reply, server)]);
      }
      for (const path of SOCKETS) {
        const reply = await ask(server.port, "GET", path, {
          ...headers,
          connection: "Upgrade",
          upgrade: "websocket",
          "sec-websocket-version": "13",
          "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==",
        });
        results.push([`socket ${path} by ${caller}${from}`, stable(reply, server)]);
      }
    }
  }
  return results;
}

async function scenario(kind: Kind) {
  const root = NodePath.join(run, kind);
  const { env } = testProfile(root);
  const home = NodePath.join(root, "ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), fakeAgentSettings(root));
  const server = await startDesktop({ kind, rustBin, webDir, home, env });
  try {
    return await answers(server);
  } finally {
    await server.stop();
  }
}

const node = await scenario("node");
const rust = await scenario("rust");

interface Reply {
  readonly status: number;
  readonly body: unknown;
}

/**
 * The public descriptor where Rust offers fewer features than Node: every
 * feature it names Node names alike, and nothing else differs.
 */
function fewerFeatures(node: Reply, rust: Reply) {
  const split = (reply: Reply) => {
    const { capabilities, ...rest } = reply.body as { capabilities?: Record<string, unknown> };
    return { capabilities, rest: JSON.stringify([reply.status, rest]) };
  };
  const a = split(node);
  const b = split(rust);
  return (
    a.capabilities !== undefined &&
    a.rest === b.rest &&
    Object.entries(b.capabilities ?? {}).every(
      ([key, value]) =>
        // Fields Node never sends, at exactly the values Rust means to send.
        (a.capabilities![key] === undefined &&
          key in OWN &&
          JSON.stringify(OWN[key]) === JSON.stringify(value)) ||
        // Clients treat an omitted voiceSynthesis as true, so Rust sends false explicitly.
        (key === "voiceSynthesis" && value === false && a.capabilities![key] === true) ||
        JSON.stringify(a.capabilities![key]) === JSON.stringify(value),
    )
  );
}

let same = 0;
let features = 0;
let dropped = 0;
const different: string[] = [];
for (const [index, [name, expected]] of node.entries()) {
  const actual = rust[index]![1];
  const [a, b] = [JSON.parse(expected) as Reply, JSON.parse(actual) as Reply];
  if (actual === expected) same++;
  else if (name.startsWith("GET /.well-known/ocean/environment ") && fewerFeatures(a, b))
    features++;
  // Node drops a socket it refuses without a word; Rust says 401.
  else if (name.startsWith("socket ") && a.body === "closed" && b.status === 401) dropped++;
  else different.push(`${name}\n  node ${expected}\n  rust ${actual}`);
}
/** What an unsigned caller may learn: that the server is there, and how to sign in. */
const open = /^GET (\/\.well-known\/ocean\/environment|\/api\/auth\/session) /;
const let_in = rust.filter(
  ([name, value]) =>
    !open.test(name) &&
    (JSON.parse(value) as { status: number; cookie: boolean; body: unknown }).status < 300 &&
    !name.includes("/api/observability/"),
);
for (const [name, value] of let_in) different.push(`let in: ${name}\n  rust ${value}`);

console.log(
  `\n${same} identical, ${features} differ only by features Rust does not offer yet, ` +
    `${dropped} sockets refused both ways, ${different.length} different (details in ${run})`,
);
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
for (const difference of different.slice(0, 30)) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
