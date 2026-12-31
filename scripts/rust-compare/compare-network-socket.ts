#!/usr/bin/env node
// A server the owner opened to the network: who it says may sign in, what its
// cookie is called, whose address it believes and what it advertises, on the
// Node server and the Rust server.
//
//   node scripts/rust-compare/compare-network-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder> --listen-on-network
//
// Both servers listen on every interface while this runs, so it refuses without
// `--listen-on-network`. Windows asks the person at the screen about a new
// program that does that; it is meant for a runner.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-timers, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("network");
const { run, args, start, sleep } = workspace;
if (!args.includes("--listen-on-network")) {
  throw new Error("This comparison listens on the network. Pass --listen-on-network to allow it.");
}

/** This computer's own address on its network: a peer that is not loopback. */
const lan = Object.values(NodeOS.networkInterfaces())
  .flatMap((entries) => entries ?? [])
  .find(
    (entry) =>
      !entry.internal &&
      entry.family === "IPv4" &&
      /^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.)/.test(entry.address),
  )?.address;
if (!lan) throw new Error("This computer has no private network address to test with.");

interface Answer {
  readonly status: number;
  readonly cookies: ReadonlyArray<string>;
  readonly body: unknown;
}

function request(
  host: string,
  port: number,
  path: string,
  options: { method?: string; headers?: Record<string, string>; body?: string } = {},
) {
  return new Promise<Answer>((resolve) => {
    const sent = NodeHttp.request(
      { host, port, path, method: options.method ?? "GET", headers: options.headers },
      (response) => {
        let text = "";
        response.on("data", (chunk) => (text += chunk));
        response.on("end", () => {
          let body: unknown = text;
          try {
            body = JSON.parse(text);
          } catch {}
          resolve({
            status: response.statusCode!,
            cookies: response.headers["set-cookie"] ?? [],
            body,
          });
        });
      },
    );
    // A connection that fails is that step's answer, so the run says which.
    sent.on("error", (error: NodeJS.ErrnoException) =>
      resolve({ status: 0, cookies: [], body: { failed: error.code ?? error.message } }),
    );
    sent.end(options.body);
  });
}

/** A large upload is refused from its headers; an accepted one waits for the bytes. */
function announceUpload(
  host: string,
  port: number,
  path: string,
  size: number,
  forwarded?: string,
) {
  return new Promise<unknown>((resolve) => {
    const sent = NodeHttp.request(
      {
        host,
        port,
        path,
        method: "POST",
        headers: {
          "content-length": String(size),
          ...(forwarded === undefined ? {} : { "x-forwarded-for": forwarded }),
        },
      },
      (response) => {
        let body = "";
        response.on("data", (chunk) => (body += chunk));
        response.on("end", () => {
          sent.destroy();
          resolve({ status: response.statusCode, body });
        });
      },
    );
    sent.on("error", () => resolve({ error: true }));
    sent.flushHeaders();
    setTimeout(() => {
      sent.destroy();
      resolve("waiting for the file");
    }, 3_000);
  });
}

/** One request over a socket opened from `host`, with `headers` on the upgrade. */
async function overSocket(
  host: string,
  port: number,
  headers: Record<string, string>,
  tag: string,
  payload: Json,
) {
  const socket = new WebSocket(`ws://${host}:${port}/ws?orchestrationProtocol=2&ackWindow=4`, {
    headers,
  } as never);
  return new Promise<Json>((resolve, reject) => {
    socket.addEventListener("error", () => resolve({ refused: true }));
    socket.addEventListener("open", () =>
      socket.send(JSON.stringify({ _tag: "Request", id: 1, tag, payload, headers: [] })),
    );
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(String(event.data)) as Json;
      if (message.requestId !== 1) return;
      resolve(message);
      socket.close();
    });
    setTimeout(() => reject(new Error(`${host}: no answer to ${tag}`)), 30_000);
  });
}

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0, [], {}, "0.0.0.0");
  const port = server.port;
  const base = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  const environmentId = NodeFS.readFileSync(NodePath.join(base, "environment-id"), "utf8").trim();
  const [cookieName, token] = server.cookie.split("=") as [string, string];

  /** Ids, times, ports and tokens differ between any two runs. */
  const settle = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null)
      .replaceAll(environmentId, "<environment>")
      .replaceAll(token, "<token>")
      .replaceAll(cookieName, "<cookie name>")
      .replaceAll(`:${port}`, ":<port>")
      .replaceAll(lan!, "<lan>");
    text = text
      .replace(/ocean_session_[0-9a-f]{12}/g, "ocean_session_<hash>")
      .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "<id>")
      .replace(/Expires=[^;"]+/g, "Expires=<time>")
      .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>");
    return JSON.parse(text);
  };
  const step = (name: string, value: unknown) => void steps.push([name, settle(value)]);

  try {
    step("cookie named for the environment alone", /^ocean_session_[0-9a-f]{12}$/.test(cookieName));
    for (const [name, host] of [
      ["this computer", "127.0.0.1"],
      ["the network", lan!],
    ] as const) {
      step(`signed out from ${name}`, (await request(host, port, "/api/auth/session")).body);
      step(
        `signed in from ${name}`,
        (await request(host, port, "/api/auth/session", { headers: { cookie: server.cookie } }))
          .body,
      );
      step(
        `without credentials from ${name}`,
        await overSocket(host, port, {}, "server.getConfig", {}),
      );
    }

    const legacy = await request(lan!, port, "/api/auth/session", {
      headers: { cookie: `ocean_session=${token}` },
    });
    step("the old cookie name still signs in", legacy);
    step(
      "another site's page with the cookie",
      (
        await request(lan!, port, "/api/auth/session", {
          headers: { cookie: server.cookie, origin: "http://elsewhere.example" },
        })
      ).body,
    );

    // Signing in again from each route, then asking what address was recorded.
    const pair = async (name: string, host: string, forwarded: string) => {
      const link = (await request("127.0.0.1", port, "/api/auth/pairing-token", {
        method: "POST",
        headers: { "content-type": "application/json", cookie: server.cookie },
        body: JSON.stringify({ label: name }),
      })) as { body: { credential: string } };
      const signedIn = await request(host, port, "/api/auth/browser-session", {
        method: "POST",
        headers: { "content-type": "application/json", "x-forwarded-for": forwarded },
        body: JSON.stringify({ credential: link.body.credential }),
      });
      step(`pairing ${name}`, {
        status: signedIn.status,
        cookie: signedIn.cookies.map((cookie) => cookie.replace(/=[^;]+/, "=<session>")),
      });
    };
    await pair("through a proxy here", "127.0.0.1", "198.51.100.7, 203.0.113.9");
    await pair("from the network", lan!, "127.0.0.1");
    const access = await workspace.connect(server);
    const watching = access.send("subscribeAuthAccess", {});
    const [first] = (await access.until(
      watching,
      (queue) => queue.length > 0,
      "who is signed in",
    )) as unknown as Array<{
      payload: { clientSessions: Array<{ client: { label?: string; ipAddress?: string } }> };
    }>;
    step(
      "addresses recorded",
      first!.payload.clientSessions
        .filter((one) => one.client.label !== undefined)
        .map((one) => [one.client.label, one.client.ipAddress])
        .toSorted(),
    );
    access.close();

    const config = async (name: string, host: string, headers: Record<string, string>) => {
      const reply = (await overSocket(
        host,
        port,
        { cookie: server.cookie, ...headers },
        "server.getConfig",
        {},
      )) as { exit?: { value?: Json & { environment: { capabilities: Json } } } };
      const value = reply.exit?.value;
      step(`config ${name}`, {
        auth: value?.auth,
        directEndpoints: value?.directEndpoints,
        fileAttachments: value?.environment.capabilities.fileAttachments,
      });
    };
    await config("from this computer", "127.0.0.1", {});
    await config("from the network", lan!, {});
    await config("forwarded from a public address", "127.0.0.1", {
      "x-forwarded-for": "203.0.113.9",
    });
    await config("forwarded from the tailnet", "127.0.0.1", { "x-forwarded-for": "100.64.0.9" });
    await config("through Cloudflare", "127.0.0.1", { "cf-ray": "x" });
    await config("from the network claiming a tunnel", lan!, {
      "x-forwarded-for": "203.0.113.9",
    });

    const size = 51 * 1024 * 1024;
    for (const [name, host, forwarded] of [
      ["from the network", lan!, undefined],
      ["from this computer", "127.0.0.1", undefined],
      ["forwarded from a public address", "127.0.0.1", "203.0.113.9"],
    ] as const) {
      const reply = (await overSocket(
        "127.0.0.1",
        port,
        { cookie: server.cookie },
        "attachments.createUploadUrl",
        { type: "file", name: "large.bin", mimeType: "application/octet-stream", sizeBytes: size },
      )) as { exit?: { value?: { relativeUrl: string } } };
      const url = reply.exit?.value?.relativeUrl;
      step(
        `a large upload ${name}`,
        url === undefined ? reply : await announceUpload(host, port, url, size, forwarded),
      );
    }
    await sleep(200);
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
/** Where two answers first differ; a report on a runner keeps only short lines. */
function firstDifference(a: unknown, b: unknown, path: string): string | null {
  if (JSON.stringify(a) === JSON.stringify(b)) return null;
  if (a !== null && b !== null && typeof a === "object" && typeof b === "object") {
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) {
      const found = firstDifference(
        (a as Record<string, unknown>)[key],
        (b as Record<string, unknown>)[key],
        `${path}.${key}`,
      );
      if (found !== null) return found;
    }
    return null;
  }
  return `${path} node=${JSON.stringify(a)} rust=${JSON.stringify(b)}`;
}
for (const [index, [name, value]] of node.entries()) {
  const found = firstDifference(value, rust[index]?.[1], "");
  if (found !== null) console.log(`DIFF ${name}: ${found}`);
}
process.exitCode = compareSteps("Network", node, rust, args.includes("--show")) ? 1 : 0;
