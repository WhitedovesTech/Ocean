// A chat whose agent is a stand-in that records what the server handed it, and
// an MCP client that uses that address and credential. Shared by the MCP
// comparisons.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import type { Json, Kind, openWorkspace } from "./socket-servers.ts";

type Workspace = ReturnType<typeof openWorkspace>;

export interface McpRequest {
  readonly method?: string;
  /** Omitted: the chat's own. `null`: none. */
  readonly token?: string | null;
  readonly authorization?: string;
  readonly origin?: string;
  readonly contentType?: string | null;
  readonly accept?: string | null;
  readonly session?: string;
  readonly protocol?: string;
  readonly headers?: Record<string, string>;
  readonly body?: unknown;
  readonly raw?: string;
}

export interface McpAnswer {
  readonly status: number;
  readonly headers: Record<string, string>;
  readonly body: unknown;
}

const COMPARED_HEADERS = [
  "access-control-allow-origin",
  "allow",
  "cache-control",
  "content-type",
  "mcp-protocol-version",
  "mcp-session-id",
  "vary",
  "www-authenticate",
];

/** One server with a finished chat per thread named, each with its own credential. */
export async function openAgent(
  workspace: Workspace,
  kind: Kind,
  options: {
    readonly threads?: ReadonlyArray<string>;
    readonly held?: ReadonlyArray<string>;
    /** Chats whose turn ends a while after it was asked for. */
    readonly late?: ReadonlyArray<string>;
    readonly settings?: Json;
    /** The folder of the chats' project, and what the server is started with. */
    readonly project?: string;
    readonly env?: Record<string, string>;
  } = {},
) {
  const { run, project, sleep, start, connect, outcomeOf } = workspace;
  const log = NodePath.join(run, `${kind}-agent.jsonl`);
  const fake = NodePath.join(run, `${kind}-codex.cmd`);
  NodeFS.writeFileSync(
    fake,
    `@echo off\r\nset "FAKE_AGENT_LOG=${log}"\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
  );
  const settings = JSON.stringify({
    providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
    ...options.settings,
  });
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0, [], options.env)).stop();
    NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
  }
  const server = await start(kind, 0, [], options.env);
  const socket = await connect(server);

  const call = async (tag: string, payload: Json) =>
    outcomeOf(await socket.call(tag, payload), (value) => value) as Json;

  const created = await call("projects.mutate", {
    type: "project.create",
    commandId: "p",
    projectId: "p1",
    title: "p1",
    workspaceRoot: options.project ?? project,
  });
  if (!created.success) throw new Error(`${kind}: no project: ${JSON.stringify(created)}`);

  const starts = () =>
    NodeFS.existsSync(log)
      ? NodeFS.readFileSync(log, "utf8")
          .split("\n")
          .filter(Boolean)
          .map((line) => JSON.parse(line) as { method?: string; params?: Json })
          .filter((entry) => entry.method === "thread/start" || entry.method === "thread/resume")
      : [];

  /** Starts a chat and returns what its agent was given. A `held` one keeps its turn open. */
  const chat = async (threadId: string, overrides: Json = {}) => {
    const late = options.late?.includes(threadId) === true;
    const held = late || options.held?.includes(threadId) === true;
    const before = starts().length;
    await call("orchestration.launchThread", {
      commandId: `l-${threadId}`,
      threadId,
      projectId: "p1",
      title: threadId,
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: {
        messageId: `m-${threadId}`,
        text: late ? "finish this turn later" : held ? "keep this turn open" : "go",
        attachments: [],
      },
      ...overrides,
    });
    const deadline = Date.now() + 60_000;
    for (;;) {
      const projection = (await call("orchestration.getThreadProjection", { threadId })) as {
        success?: { runs: Array<{ status: string }> };
      };
      const runs = projection.success?.runs ?? [];
      const status = held ? "running" : "completed";
      if (runs.length === 1 && runs[0]!.status === status && starts().length > before) break;
      if (Date.now() > deadline) {
        // The summary on CI keeps only the start of a line, so the states come first.
        const seen = projection.success as
          | Record<string, ReadonlyArray<{ status?: string; type?: string }> | undefined>
          | undefined;
        const states = ["runs", "providerSessions", "providerTurns", "runtimeRequests", "turnItems"]
          .map((key) => `${key}=${(seen?.[key] ?? []).map((row) => row.status ?? row.type)}`)
          .join(" ");
        throw new Error(
          `${kind}: chat ${threadId} did not finish: ${states} agent starts=${starts().length - before} ${JSON.stringify(projection)}`,
        );
      }
      await sleep(100);
    }
    // The checkpoint and the session's last updates follow the run.
    await sleep(500);
    const params = starts().at(-1)!.params as { config?: Json };
    const given = params.config?.["mcp_servers.ocean"] as
      | { url: string; http_headers: Record<string, string> }
      | undefined;
    if (!given) throw new Error(`${kind}: the agent was given no Ocean server`);
    return { config: params.config!, given };
  };

  const chats = new Map<string, Awaited<ReturnType<typeof chat>>>();
  for (const threadId of options.threads ?? ["main"]) chats.set(threadId, await chat(threadId));
  const main = chats.values().next().value!;

  const url = new URL(main.given.url);
  // Another Ocean on this computer also serves an address like this one.
  if (url.hostname !== "127.0.0.1" || Number(url.port) !== server.port) {
    throw new Error(
      `${kind}: refusing to call ${main.given.url}; this server is on ${server.port}`,
    );
  }
  const tokenOf = (threadId: string) =>
    chats.get(threadId)!.given.http_headers.Authorization!.replace(/^Bearer /, "");
  const token = tokenOf(chats.keys().next().value!);

  const request = async (options: McpRequest): Promise<McpAnswer> => {
    const headers: Record<string, string> = { ...options.headers };
    const bearer = options.token === undefined ? token : options.token;
    if (options.authorization !== undefined) headers.authorization = options.authorization;
    else if (bearer !== null) headers.authorization = `Bearer ${bearer}`;
    if (options.origin !== undefined) headers.origin = options.origin;
    if (options.session !== undefined) headers["mcp-session-id"] = options.session;
    if (options.protocol !== undefined) headers["mcp-protocol-version"] = options.protocol;
    const method = options.method ?? "POST";
    if (options.accept !== null) {
      headers.accept = options.accept ?? "application/json, text/event-stream";
    }
    const text =
      options.raw ?? (options.body === undefined ? undefined : JSON.stringify(options.body));
    if (method === "POST" && options.contentType !== null) {
      headers["content-type"] = options.contentType ?? "application/json";
    }
    const response = await fetch(url, {
      method,
      headers,
      // Bytes, so that no content type is made up for them.
      ...(method === "POST" ? { body: Buffer.from(text ?? "") } : {}),
      signal: AbortSignal.timeout(120_000),
    });
    const answered = await response.text();
    const type = response.headers.get("content-type") ?? "";
    const parse = (value: string): unknown => {
      try {
        return JSON.parse(value) as unknown;
      } catch {
        return value;
      }
    };
    return {
      status: response.status,
      headers: Object.fromEntries(
        COMPARED_HEADERS.flatMap((name) => {
          const value = response.headers.get(name);
          return value === null ? [] : [[name, value]];
        }),
      ),
      body: type.startsWith("text/event-stream")
        ? answered
            .split("\n")
            .filter((line) => line.startsWith("data: "))
            .map((line) => parse(line.slice(6)))
        : answered === ""
          ? ""
          : parse(answered),
    };
  };

  const aliases = new Map<string, string>([[`127.0.0.1:${server.port}`, "<server>"]]);
  const ids = new Map<string, string>();
  const normalise = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null);
    for (const [from, to] of aliases) text = text.replaceAll(from, to);
    return JSON.parse(
      text
        .replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>")
        .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) => {
          if (!ids.has(id)) ids.set(id, `<id ${ids.size + 1}>`);
          return ids.get(id)!;
        }),
    ) as unknown;
  };

  /** A session of the given credential, ready for tool requests. */
  const open = async (bearer: string = token, capabilities: Json = {}) => {
    const answer = await request({
      token: bearer,
      body: {
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
          protocolVersion: "2025-06-18",
          capabilities,
          clientInfo: { name: "probe", version: "1" },
        },
      },
    });
    const session = answer.headers["mcp-session-id"];
    if (!session) throw new Error(`${kind}: no MCP session: ${JSON.stringify(answer)}`);
    let next = 1;
    const send = (method: string, params: Json, extra: McpRequest = {}) =>
      request({
        token: bearer,
        session,
        protocol: "2025-06-18",
        body: { jsonrpc: "2.0", id: ++next, method, params },
        ...extra,
      });
    await request({
      token: bearer,
      session,
      protocol: "2025-06-18",
      body: { jsonrpc: "2.0", method: "notifications/initialized" },
    });
    return {
      session,
      send,
      tool: (name: string, args: Json) => send("tools/call", { name, arguments: args }),
    };
  };

  return {
    kind,
    server,
    socket,
    call,
    chats,
    token,
    tokenOf,
    log,
    url,
    request,
    open,
    normalise,
    alias: (from: string, to: string) => void aliases.set(from, to),
    /** Waits until no turn of the thread is under way and nothing more is stored of it. */
    settled: async (threadId: string) => {
      const deadline = Date.now() + 40_000;
      let before = "";
      let same = 0;
      // The checkpoint follows the run, by seconds on a busy computer.
      while (same < 8 && Date.now() < deadline) {
        const projection = (await call("orchestration.getThreadProjection", { threadId })) as {
          success?: { runs: Array<{ status: string }> };
        };
        const busy = (projection.success?.runs ?? []).some((one) =>
          ["preparing", "queued", "starting", "running"].includes(one.status),
        );
        const now = JSON.stringify(projection);
        same = !busy && now === before ? same + 1 : 0;
        before = now;
        await sleep(250);
      }
    },
    chat: async (threadId: string, overrides: Json = {}) => {
      chats.set(threadId, await chat(threadId, overrides));
    },
    close: async () => {
      socket.close();
      await server.stop();
    },
  };
}

export type Agent = Awaited<ReturnType<typeof openAgent>>;
