#!/usr/bin/env node
// The preview tunnel: the same refusals and the same bytes carried to and from a
// loopback port on the Node server and the Rust server.
//
//   node scripts/rust-compare/compare-tunnel-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";

import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("tunnel");
const { start, connect, restrictedCookie, sleep, args } = workspace;

/** What the loopback port did, one line for each thing. */
let seen: Array<string> = [];
const sockets = new Set<NodeNet.Socket>();
/** Answers what it is sent; "large" and "bye" ask for more, or for the end. */
const port = NodeNet.createServer((socket) => {
  sockets.add(socket);
  seen.push("connected");
  socket.on("data", (data) => {
    const text = data.toString("latin1");
    if (text === "large") socket.write(Buffer.alloc(3_000_000, 7));
    else if (text === "bye") socket.end("last words");
    else socket.write(data);
  });
  socket.on("close", () => {
    sockets.delete(socket);
    seen.push("closed");
  });
  socket.on("error", () => {});
});
await new Promise<void>((resolve) => port.listen(0, "127.0.0.1", resolve));
const open = (port.address() as NodeNet.AddressInfo).port;
// A port that just stopped listening.
const dead = await new Promise<number>((resolve) => {
  const probe = NodeNet.createServer().listen(0, "127.0.0.1", () => {
    const { port: number } = probe.address() as NodeNet.AddressInfo;
    probe.close(() => resolve(number));
  });
});

/**
 * Node closes a refused upgrade's connection at once, so its answer is sometimes
 * lost to a reset. Asked again, up to a limit, to compare what it sends.
 */
async function refusal(
  server: number,
  path: string,
  headers: Record<string, string>,
  upgrade = true,
) {
  for (let attempt = 0; ; attempt++) {
    const answer = await refusedOnce(server, path, headers, upgrade);
    if ((answer as { error?: string }).error !== "ECONNRESET" || attempt === 20) return answer;
  }
}

/** A request that asks to become a socket, and what a refusal answers. */
function refusedOnce(
  server: number,
  path: string,
  headers: Record<string, string>,
  upgrade: boolean,
) {
  return new Promise<unknown>((resolve) => {
    const request = NodeHttp.request({
      port: server,
      host: "127.0.0.1",
      path,
      headers: {
        ...(upgrade
          ? {
              connection: "Upgrade",
              upgrade: "websocket",
              "sec-websocket-version": "13",
              "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==",
            }
          : {}),
        ...headers,
      },
    });
    request.on("response", (response) => {
      let body = "";
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => {
        let shown: unknown = body;
        try {
          const { traceId: _, ...error } = JSON.parse(body) as Record<string, unknown>;
          shown = error;
        } catch {}
        resolve({
          status: response.statusCode,
          type: response.headers["content-type"],
          refusedPort: response.headers["x-ocean-tunnel-port-refused"] ?? null,
          disabled: response.headers["x-ocean-tunnel-disabled"] ?? null,
          body: shown,
        });
      });
    });
    request.on("upgrade", (_response, socket) => {
      socket.destroy();
      resolve({ upgraded: true });
    });
    request.on("error", (error) => resolve({ error: (error as NodeJS.ErrnoException).code }));
    request.end();
  });
}

async function tunnel(server: number, cookie: string, target: number) {
  const socket = new WebSocket(`ws://127.0.0.1:${server}/api/preview/tunnel?port=${target}`, {
    headers: { Cookie: cookie },
  } as never);
  socket.binaryType = "arraybuffer";
  let bytes: Array<Buffer> = [];
  let text = 0;
  let closed = false;
  socket.addEventListener("message", (event) => {
    if (typeof event.data === "string") text += 1;
    else bytes.push(Buffer.from(event.data as ArrayBuffer));
  });
  socket.addEventListener("close", () => (closed = true));
  await new Promise<void>((resolve, reject) => {
    socket.addEventListener("open", () => resolve());
    socket.addEventListener("error", () => reject(new Error("no tunnel")));
  });
  const wait = async (done: () => boolean) => {
    for (let waited = 0; !done() && waited < 10_000; waited += 20) await sleep(20);
    return done();
  };
  return {
    send: (data: string | Uint8Array) => socket.send(data as never),
    /** Waits for `length` bytes, and takes what came. */
    receive: async (length: number) => {
      await wait(() => bytes.reduce((sum, chunk) => sum + chunk.length, 0) >= length);
      const all = Buffer.concat(bytes);
      bytes = [];
      return all;
    },
    ends: () => wait(() => closed),
    textMessages: () => text,
    close: () => socket.close(),
  };
}

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  const rpc = await connect(server);
  const at = (query: string) => `/api/preview/tunnel${query}`;
  const signed = { cookie: server.cookie };
  seen = [];
  try {
    const step = (name: string, value: unknown) => steps.push([name, value]);
    step("without an upgrade", await refusal(server.port, at(`?port=${open}`), signed, false));
    step("without a port", await refusal(server.port, at(""), signed));
    step("port zero", await refusal(server.port, at("?port=0"), signed));
    step("a port too high", await refusal(server.port, at("?port=65536"), signed));
    step("a port that is a word", await refusal(server.port, at("?port=web"), signed));
    step("without signing in", await refusal(server.port, at(`?port=${open}`), {}));
    const reader = await restrictedCookie(server, ["orchestration:read"]);
    step(
      "without terminal access",
      await refusal(server.port, at(`?port=${open}`), { cookie: reader }),
    );
    const own = await refusal(server.port, at(`?port=${server.port}`), signed);
    step(
      "the server's own port",
      JSON.parse(JSON.stringify(own).replace(`${server.port}`, "<own>")),
    );
    step("a port nothing listens on", await refusal(server.port, at(`?port=${dead}`), signed));
    step("nothing was connected by refusals", seen);
    const first = await tunnel(server.port, server.cookie, open);
    first.send(Buffer.from("GET / HTTP/1.1\r\n\r\n"));
    step("bytes come back", (await first.receive(18)).toString("latin1"));
    first.send("typed as text");
    step("a text message is carried as bytes", (await first.receive(13)).toString("latin1"));
    first.send(Buffer.from([0, 255, 128, 10, 13]));
    step("any byte", [...(await first.receive(5))]);
    first.send("large");
    const large = await first.receive(3_000_000);
    step("a large answer", [large.length, large.every((byte) => byte === 7)]);
    step("nothing arrives as text", first.textMessages());
    first.send("bye");
    step("the port's last words", (await first.receive(10)).toString("latin1"));
    step("the port ending ends the socket", await first.ends());

    seen = [];
    const second = await tunnel(server.port, server.cookie, open);
    second.send("open");
    await second.receive(4);
    second.close();
    await sleep(500);
    step("closing the socket ends the connection", seen);

    seen = [];
    const third = await tunnel(server.port, server.cookie, open);
    third.send("open");
    await third.receive(4);
    await rpc.call("server.updateSettings", { patch: { enablePreviewTunnel: false } });
    step("switching the tunnel off ends it", await third.ends());
    await sleep(500);
    step("and its connection", seen);
    step("while switched off", await refusal(server.port, at(`?port=${open}`), signed));
    await rpc.call("server.updateSettings", { patch: { enablePreviewTunnel: true } });
    const again = await tunnel(server.port, server.cookie, open);
    again.send("on");
    step("switched on again", (await again.receive(2)).toString("latin1"));
    again.close();
  } finally {
    rpc.close();
    await server.stop();
  }
  return steps;
}

try {
  const node = await ask("node");
  const rust = await ask("rust");
  const failed = compareSteps("tunnel", node, rust, args.includes("--show-node"));
  process.exitCode = failed === 0 ? 0 : 1;
} finally {
  for (const socket of sockets) socket.destroy();
  port.close();
}
