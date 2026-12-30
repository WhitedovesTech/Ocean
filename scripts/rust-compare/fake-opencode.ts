#!/usr/bin/env node
// Stands in for OpenCode 2: the few endpoints a status check reads, and, run as
// a program, `--version` and `serve`. What it lists comes from a JSON file, so a
// comparison can change it between steps.
//
//   node scripts/rust-compare/fake-opencode.ts <state.json> --version | serve ...
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-timers -- Standalone fake program.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const SESSION = "ses_fake";

const message = { assistantMessageID: "msg_reply" };
const part = { ...message, ordinal: 0 };

/** One assistant reply, as OpenCode 2 streams it; only deltas are not durable. */
const turn: ReadonlyArray<readonly [type: string, data: object]> = [
  [
    "session.step.started",
    { ...message, agent: "build", model: { providerID: "openai", id: "gpt-9" }, started: 1 },
  ],
  ["session.text.started", part],
  ["session.text.delta", { ...part, delta: "made-up reply" }],
  ["session.text.ended", { ...part, text: "made-up reply" }],
  [
    "session.step.ended",
    {
      ...message,
      finish: "stop",
      cost: 0,
      tokens: { input: 10, output: 5, reasoning: 0, cache: { read: 0, write: 0 } },
    },
  ],
  ["session.execution.succeeded", {}],
];

/** What the fake serves. */
export interface OpenCodeState {
  readonly version?: string;
  readonly noVersion?: boolean;
  readonly models?: ReadonlyArray<object>;
  readonly providers?: ReadonlyArray<object>;
  readonly fallback?: object;
  /** The model list answers with a server error. */
  readonly broken?: boolean;
  /** Something that is not OpenCode is listening. */
  readonly page?: boolean;
  /** What the usage route answers; without it, nothing. */
  readonly usage?: { readonly status?: number; readonly type?: string; readonly body?: unknown };
}

/** Serves the API as `state()` says, checking the password `password()` gives. */
export function createOpenCode(
  state: () => OpenCodeState,
  password: () => string | undefined,
  log: (line: string) => void = () => {},
) {
  const listeners = new Set<NodeHttp.ServerResponse>();
  let seq = 0;
  const emit = (type: string, data: object) => {
    seq += 1;
    const durable =
      type === "session.text.delta" ? {} : { durable: { aggregateID: SESSION, seq, version: 1 } };
    const event = {
      id: `evt_${seq}`,
      created: 1_700_000_000_000 + seq,
      type,
      ...durable,
      data: { sessionID: SESSION, ...data },
    };
    for (const listener of listeners) listener.write(`data: ${JSON.stringify(event)}\n\n`);
  };
  return NodeHttp.createServer((request, response) => {
    const url = new URL(request.url ?? "/", "http://fake");
    const usageRoute = url.pathname === "/api/experimental/usage/limits";
    // The folder asked about is part of what the usage route is asked.
    log(`${request.method} ${url.pathname}${usageRoute ? decodeURIComponent(url.search) : ""}`);
    const expected = password();
    const given = request.headers.authorization ?? "";
    const send = (status: number, body: unknown, type = "application/json") => {
      response.writeHead(status, { "content-type": type });
      response.end(typeof body === "string" ? body : JSON.stringify(body));
    };
    if (expected && given !== `Basic ${Buffer.from(`opencode:${expected}`).toString("base64")}`) {
      return send(401, { name: "Unauthorized" });
    }
    const { version = "2.3.0", models = [], providers = [], fallback, broken, page } = state();
    if (page) return send(200, "<html></html>", "text/html");
    const { usage } = state();
    if (usage && usageRoute) return send(usage.status ?? 200, usage.body ?? "", usage.type);
    const location = { directory: "C:\\fake", project: { id: "p", directory: "C:\\fake" } };
    switch (url.pathname) {
      case "/api/info":
        // OpenCode 2's `ServerInfo`; a client rejects a partial one.
        return send(200, { version, pid: process.pid, urls: [], paths: { tmp: "C:\\fake" } });
      case "/global/health":
        return send(200, { healthy: true, version });
      case "/api/model":
        return broken ? send(500, { name: "Broken" }) : send(200, { location, data: models });
      case "/api/model/default":
        return send(200, { location, data: fallback ?? null });
      case "/api/provider":
        return send(200, { location, data: providers });
      case "/api/event": {
        response.writeHead(200, { "content-type": "text/event-stream" });
        response.write(`data: ${JSON.stringify({ type: "server.connected", data: {} })}\n\n`);
        listeners.add(response);
        response.on("close", () => listeners.delete(response));
        return undefined;
      }
      case "/api/session":
      case `/api/session/${SESSION}`:
        return send(200, {
          data: {
            id: SESSION,
            projectID: "p",
            title: "made up",
            cost: 0,
            tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
            time: { created: 1_700_000_000_000, updated: 1_700_000_000_000 },
            location: { directory: location.directory },
          },
        });
      case `/api/session/${SESSION}/prompt`: {
        let body = "";
        request.on("data", (chunk) => (body += String(chunk)));
        request.on("end", () => {
          const { id = "msg_prompt", text = "" } = JSON.parse(body || "{}");
          send(200, {
            data: {
              id,
              sessionID: SESSION,
              time: { created: 1_700_000_000_000 },
              type: "user",
              payload: { text },
              delivery: "steer",
            },
          });
          // After the client has had time to note the prompt it sent.
          setTimeout(() => turn.forEach(([type, data]) => emit(type, data)), 500);
        });
        return undefined;
      }
      default:
        if (
          url.pathname.startsWith(`/api/session/${SESSION}/`) ||
          url.pathname.startsWith("/api/experimental/")
        ) {
          return send(204, "");
        }
        return send(404, { name: "NotFound" });
    }
  });
}

if (process.argv[1] === NodeURL.fileURLToPath(import.meta.url)) {
  const [file, command] = process.argv.slice(2);
  const state = () => JSON.parse(NodeFS.readFileSync(file!, "utf8")) as OpenCodeState;
  if (command === "--version") {
    const { version = "2.3.0", noVersion } = state();
    if (noVersion) process.exit(1);
    console.log(version);
  } else if (command === "serve") {
    const log = NodePath.join(NodePath.dirname(file!), "opencode-requests.log");
    const server = createOpenCode(
      state,
      () => process.env.OPENCODE_PASSWORD,
      (line) => NodeFS.appendFileSync(log, `${line}\n`),
    );
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      console.log(
        `server listening on http://127.0.0.1:${typeof address === "object" && address?.port}`,
      );
    });
  } else {
    process.exit(1);
  }
}
