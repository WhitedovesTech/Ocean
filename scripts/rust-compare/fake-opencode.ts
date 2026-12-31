#!/usr/bin/env node
// Stands in for OpenCode 2: the few endpoints a status check reads, and, run as
// a program, `--version` and `serve`. What it lists comes from a JSON file, so a
// comparison can change it between steps.
//
//   node scripts/rust-compare/fake-opencode.ts <state.json> --version | serve ...
//
// With `agents` in the state it keeps sessions of their own and records every
// write that decides what a session may do, one JSON object a line.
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
  /** The agents it lists. A prompt that says "permission" then asks before it answers. */
  readonly agents?: ReadonlyArray<{
    readonly id: string;
    readonly permissions: ReadonlyArray<object>;
  }>;
  /** What the usage route answers; without it, nothing. */
  readonly usage?: { readonly status?: number; readonly type?: string; readonly body?: unknown };
}

/** Serves the API as `state()` says, checking the password `password()` gives. */
export function createOpenCode(
  state: () => OpenCodeState,
  password: () => string | undefined,
  log: (line: string) => void = () => {},
  record: (write: object) => void = () => {},
) {
  const listeners = new Set<NodeHttp.ServerResponse>();
  let seq = 0;
  const sessions = new Map<string, { agent: string; permissions: unknown; model?: unknown }>();
  const waiting = new Map<string, () => void>();
  const mcpServers = new Map<string, string>();
  let turns = 0;
  const emit = (type: string, data: object, sessionID = SESSION) => {
    seq += 1;
    const durable =
      type === "session.text.delta" ? {} : { durable: { aggregateID: sessionID, seq, version: 1 } };
    const event = {
      id: `evt_${seq}`,
      created: 1_700_000_000_000 + seq,
      type,
      ...durable,
      data: { sessionID, ...data },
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
    const { agents } = state();
    if (agents && url.pathname === "/api/agent") {
      const listed = agents.map((agent) => ({
        name: agent.id,
        request: { settings: {}, headers: {}, body: {} },
        mode: "primary",
        hidden: false,
        ...agent,
      }));
      return send(200, { location, data: listed });
    }
    if (agents && url.pathname === "/api/mcp") {
      const data = [...mcpServers].map(([name, status]) => ({ name, status: { status } }));
      return send(200, { location, data });
    }
    const instructed = /\/session\/ses_fake_\d+\/instructions\/entries\/([^/]+)$/.exec(
      url.pathname,
    );
    if (agents && instructed && request.method === "PUT") {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () => {
        const { value } = JSON.parse(body) as { value: string };
        record({ write: "instructions", key: instructed[1], value });
        send(204, "");
      });
      return undefined;
    }
    const [, mcp, connect] =
      /^\/api\/experimental\/mcp\/([^/]+)(\/connect)?$/.exec(url.pathname) ?? [];
    if (agents && mcp !== undefined) {
      const server = decodeURIComponent(mcp);
      if (request.method === "DELETE") {
        if (!mcpServers.delete(server)) {
          return send(404, { _tag: "McpServerNotFoundError", server, message: "not found" });
        }
        record({ write: "mcp.remove", server });
        return send(204, "");
      }
      if (connect !== undefined) {
        mcpServers.set(server, "connected");
        record({ write: "mcp.connect", server });
        return send(204, "");
      }
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () => {
        const { config } = JSON.parse(body) as { config: { disabled?: boolean } };
        mcpServers.set(server, config.disabled === true ? "disabled" : "connected");
        record({ write: "mcp.add", server, config });
        send(204, "");
      });
      return undefined;
    }
    const [, id, action] =
      /^\/api\/session(?:\/(ses_fake_\d+)(?:\/(.+?))?)?$/.exec(url.pathname)?.map(String) ?? [];
    if (
      agents &&
      url.pathname.startsWith("/api/session") &&
      url.pathname !== "/api/session/active"
    ) {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () => {
        const input = JSON.parse(body || "{}");
        const info = (sessionID: string) => ({
          id: sessionID,
          projectID: "p",
          title: "made up",
          cost: 0,
          tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
          time: { created: 1_700_000_000_000, updated: 1_700_000_000_000 },
          location: { directory: location.directory },
          ...sessions.get(sessionID),
        });
        const open = (permissions: unknown, model: unknown) => {
          const sessionID = `ses_fake_${sessions.size + 1}`;
          sessions.set(sessionID, { agent: "build", permissions, ...(model ? { model } : {}) });
          return sessionID;
        };
        if (request.method === "POST" && url.pathname === "/api/session") {
          const sessionID = open(input.permissions, input.model);
          record({ write: "create", session: sessionID, permissions: input.permissions });
          return send(200, { data: info(sessionID) });
        }
        const session = id === undefined ? undefined : sessions.get(id);
        if (id === undefined || session === undefined) return send(404, { name: "NotFound" });
        if (action === undefined || action === "undefined") {
          if (request.method === "GET") return send(200, { data: info(id) });
          if (input.permissions) {
            session.permissions = input.permissions;
            record({ write: "update", session: id, permissions: input.permissions });
          }
          return send(204, "");
        }
        if (action === "agent") {
          session.agent = input.agent;
          record({ write: "agent", session: id, agent: input.agent });
          return send(204, "");
        }
        if (action === "model") {
          session.model = input.model;
          record({ write: "model", session: id, model: input.model });
          return send(204, "");
        }
        if (action === "fork") {
          const forked = open(session.permissions, session.model);
          record({ write: "fork", session: forked, from: id });
          return send(200, { data: info(forked) });
        }
        const answer = () => {
          turns += 1;
          const reply = { assistantMessageID: `msg_reply_${turns}` };
          for (const [type, data] of turn) {
            emit(type, "assistantMessageID" in data ? { ...data, ...reply } : data, id);
          }
        };
        if (action === "prompt") {
          const { id: prompt = "msg_prompt", text = "" } = input;
          send(200, {
            data: {
              id: prompt,
              sessionID: id,
              time: { created: 1_700_000_000_000 },
              type: "user",
              payload: { text },
              delivery: "steer",
            },
          });
          setTimeout(() => {
            if (!String(text).includes("permission")) return answer();
            const asked = `per_${turns + 1}`;
            waiting.set(asked, answer);
            emit(
              "permission.asked",
              { id: asked, action: "shell", resources: ["echo FIRST"], save: ["echo *"] },
              id,
            );
          }, 500);
          return undefined;
        }
        const permission = /^permission\/([^/]+)\/reply$/.exec(action);
        if (permission) {
          send(204, "");
          emit(
            "permission.replied",
            { requestID: permission[1], reply: input.reply ?? "once" },
            id,
          );
          setTimeout(() => waiting.get(permission[1]!)?.(), 200);
          return undefined;
        }
        if (request.method === "GET") return send(200, { data: [] });
        return send(204, "");
      });
      return undefined;
    }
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
      (write) =>
        NodeFS.appendFileSync(
          NodePath.join(NodePath.dirname(file!), "opencode-writes.log"),
          `${JSON.stringify(write)}\n`,
        ),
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
