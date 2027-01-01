#!/usr/bin/env node
// Stands in for OpenCode 2: the few endpoints a status check reads, and, run as
// a program, `--version` and `serve`. What it lists comes from a JSON file, so a
// comparison can change it between steps.
//
//   node scripts/rust-compare/fake-opencode.ts <state.json> --version | serve ...
//
// With `agents` in the state it keeps sessions of their own and records every
// write that decides what a session may do, one JSON object a line.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-timers, effecttsgo/global-fetch -- Standalone fake program.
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
  /** Where an image it generates is saved. */
  readonly folder?: string;
  /** OpenCode keeps a server it is given failed until asked to connect it. */
  readonly mcpFails?: boolean;
  /** Keeps the fixed session's history, so it can be cut and forked. */
  readonly history?: boolean;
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
  // What the fixed session keeps: read again by a client whose stream dropped.
  const history: object[] = [];
  const active = new Set<string>();
  const unanswered = new Map<string, { id: string; finish: () => void }>();
  // The MCP servers it was given, as OpenCode would hold them.
  const tools = new Map<string, { url: string; headers?: Record<string, string> }>();
  const emit = (type: string, data: object, sessionID = SESSION) => {
    seq += 1;
    const durable =
      type === "session.text.delta"
        ? {}
        : {
            durable: {
              aggregateID: sessionID,
              seq,
              version: type === "session.tool.success" ? 2 : 1,
            },
          };
    const event = {
      id: `evt_${seq}`,
      created: 1_700_000_000_000 + seq,
      type,
      ...durable,
      data: { sessionID, ...data },
      // A plugin's event says where it happened.
      ...(type.startsWith("rpc.") ? { location: { directory: "C:\\fake" } } : {}),
    };
    for (const listener of listeners) listener.write(`data: ${JSON.stringify(event)}\n\n`);
  };
  const drop = () => {
    for (const listener of listeners) listener.destroy();
    listeners.clear();
  };
  /**
   * A turn whose text says how OpenCode is lost in the middle of it: the event
   * stream drops while it works on ("drop busy"), after which it has finished
   * ("drop done") or is asking ("drop ask"), or the server dies ("die now").
   */
  const lost = (prompt: string, text: string) => {
    const how = /drop (busy|done|ask)|die now/.exec(text)?.[0];
    if (how === undefined) return false;
    const reply = { assistantMessageID: `msg_reply_${prompt.replace(/^msg_/, "")}` };
    const time = { created: 1_700_000_000_000 };
    history.push({ id: prompt, type: "user", text, time });
    active.add(SESSION);
    const [step, textStarted, delta, textEnded, stepEnded, succeeded] = turn.map(
      ([type, data]) =>
        [type, "assistantMessageID" in data ? { ...data, ...reply } : data] as const,
    );
    emit(step![0], step![1]);
    emit(textStarted![0], textStarted![1]);
    emit(delta![0], { ...delta![1], delta: "made-up " });
    const finish = () => {
      active.delete(SESSION);
      history.push(
        {
          id: reply.assistantMessageID,
          type: "assistant",
          agent: "build",
          model: { providerID: "openai", id: "gpt-9" },
          content: [{ type: "text", text: "made-up reply" }],
          finish: "stop",
          time: { ...time, streamed: time.created, completed: time.created },
        },
        { id: `msg_idle_${prompt.replace(/^msg_/, "")}`, type: "idle", outcome: "succeeded", time },
      );
      for (const [type, data] of [textEnded!, stepEnded!, succeeded!]) emit(type, data);
    };
    setTimeout(() => {
      if (how === "die now") process.exit(1);
      drop();
      if (how === "drop done") return finish();
      if (how === "drop busy") return void setTimeout(finish, 8_000);
      const id = "per_gap";
      unanswered.set(id, { id, finish });
      emit("permission.asked", { id, action: "shell", resources: ["echo FIRST"] });
      return undefined;
    }, 500);
    return true;
  };
  // The goal OpenCode keeps for the fixed session.
  let goal: { objective: string; status: string; rounds: number } | null = null;
  const changed = () => emit("rpc.opencode.goal.changed", { goal });
  /** "/goal ...": pausing or clearing answers at once; a new goal runs two rounds. */
  const pursue = (text: string, reply: (status: number, body?: object) => void) => {
    if (text === "pause" || text === "clear") {
      if (goal === null) {
        return reply(500, {
          _tag: "CommandExecutionError",
          command: "goal",
          message: "No goal is set.",
        });
      }
      goal = text === "clear" ? null : { ...goal, status: "paused" };
      changed();
      return reply(204);
    }
    goal = { objective: text, status: "active", rounds: 0 };
    const round = (number: number) => {
      emit("session.execution.started", {});
      for (const [type, data] of turn) {
        const id = `msg_round_${number}`;
        emit(type, "assistantMessageID" in data ? { ...data, assistantMessageID: id } : data);
      }
    };
    setTimeout(() => {
      changed();
      round(1);
      reply(204);
    }, 500);
    setTimeout(() => round(2), 3_000);
    return void setTimeout(() => {
      goal = { objective: text, status: "complete", rounds: 2 };
      changed();
    }, 4_000);
  };
  /**
   * The slash commands: one answers only when its turn ends, long after a
   * request limit; one never calls the model; one fails; one just runs.
   */
  const command = (name: string, text: string, reply: (status: number, body?: object) => void) => {
    record({ write: "command", name, text });
    if (name === "goal") return pursue(text, reply);
    if (name === "broken") return reply(500);
    if (name === "quiet") return reply(204);
    const id = `msg_reply_${name}`;
    const events = turn.map(
      ([type, data]) =>
        [type, "assistantMessageID" in data ? { ...data, assistantMessageID: id } : data] as const,
    );
    active.add(SESSION);
    setTimeout(() => {
      emit("session.execution.started", {});
      setTimeout(
        () => {
          active.delete(SESSION);
          for (const [type, data] of events) emit(type, data);
          reply(204);
        },
        name === "slow" ? 40_000 : 500,
      );
    }, 500);
    return undefined;
  };
  /**
   * A Code Mode script that sends a message through Ocean's own tools, and
   * renders a page when the prompt says "page". It returns what sending gave
   * when the prompt says "returning".
   */
  const script = async (prompt: string, returning: boolean, page: boolean) => {
    const [name, server] = [...tools].at(-1) ?? [];
    if (name === undefined || server === undefined) return;
    let session: string | null = null;
    let id = 0;
    const call = async (method: string, params: object, notification = false) => {
      const response = await fetch(server.url, {
        method: "POST",
        headers: {
          ...server.headers,
          accept: "application/json, text/event-stream",
          "content-type": "application/json",
          ...(session === null ? {} : { "mcp-session-id": session }),
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          ...(notification ? {} : { id: (id += 1) }),
          method,
          params,
        }),
      });
      session = response.headers.get("mcp-session-id") ?? session;
      const text = await response.text();
      const data = /^data: (.*)$/m.exec(text)?.[1] ?? text;
      return data === "" ? undefined : (JSON.parse(data) as { result?: { content?: unknown } });
    };
    await call("initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "fake-opencode", version: "1" },
    });
    await call("notifications/initialized", {}, true);
    // Ocean offers the page tool only where it has a browser.
    const calls = [
      { tool: "send_to_user", input: { message: `made-up note ${returning}` } },
      ...(page
        ? [
            {
              tool: "html_render",
              input: { html: "<p>made-up</p>", title: "Made up", height: 120 },
            },
          ]
        : []),
    ];
    let sent: unknown;
    for (const { tool, input } of calls) {
      const answer = await call("tools/call", { name: tool, arguments: input });
      sent ??= answer?.result;
    }
    const reply = { assistantMessageID: `msg_reply_${prompt.replace(/^msg_/, "")}` };
    const tool = { id: `call_${prompt.replace(/^msg_/, "")}` };
    const step = turn[0]!;
    emit(step[0], { ...step[1], ...reply });
    emit("session.tool.input.started", { ...reply, ...tool, name: "execute" });
    emit("session.tool.called", {
      ...reply,
      ...tool,
      input: { code: "made up" },
      executed: true,
    });
    emit("session.tool.success", {
      ...reply,
      ...tool,
      executed: true,
      content: [{ type: "text", text: returning ? JSON.stringify(sent) : "done" }],
      metadata: {
        toolCalls: calls.map(({ tool, input }) => ({
          tool: `${name}.${tool}`,
          status: "completed",
          input,
        })),
      },
    });
    for (const [type, data] of turn.slice(4)) {
      emit(type, "assistantMessageID" in data ? { ...data, ...reply } : data);
    }
  };
  /**
   * The session text is written in, apart from any chat: it asks for a tool
   * first, and once refused replies with JSON wrapped in prose.
   */
  const writing = (route: string, input: Record<string, unknown>) => {
    const id = "ses_text";
    if (route === "create") {
      const { title, model, permissions } = input;
      return record({ write: "generate", title, model, permissions });
    }
    if (route === "prompt") {
      setTimeout(
        () => emit("permission.asked", { id: "per_text", action: "read", resources: ["*"] }, id),
        500,
      );
      return undefined;
    }
    record({ write: "refused", ...input });
    const reply = { assistantMessageID: "msg_text", ordinal: 0 };
    emit(
      "session.text.ended",
      {
        ...reply,
        text: 'Here it is: ```json\n{"title":"Made up title","needsRefinement":false,"subject":"Made up subject","body":"","branch":"made-up"}\n```',
      },
      id,
    );
    return emit("session.execution.succeeded", {}, id);
  };
  // A turn that runs until something is added to it.
  let held: ((id: string, text: string) => void) | undefined;
  const hold = (prompt: string) => {
    const reply = { assistantMessageID: `msg_reply_${prompt.replace(/\W/g, "_")}` };
    const [step, textStarted, , textEnded, stepEnded, succeeded] = turn.map(
      ([type, data]) =>
        [type, "assistantMessageID" in data ? { ...data, ...reply } : data] as const,
    );
    emit("session.execution.started", {});
    emit(step![0], step![1]);
    held = (id, text) => {
      held = undefined;
      emit("session.inbox.enqueued", { inboxID: id, item: { type: "user", payload: { text } } });
      emit("session.inbox.delivered", { inboxID: id });
      for (const [type, data] of [textStarted!, textEnded!, stepEnded!, succeeded!]) {
        emit(type, data);
      }
    };
  };
  /**
   * A background command that reports. After its turn ("background") OpenCode
   * takes the report up by itself; in one ("report during") it lands in it.
   */
  const background = (prompt: string, during: boolean) => {
    const name = prompt.replace(/\W/g, "_");
    const answer = (suffix: string, text: string) => {
      const reply = { assistantMessageID: `msg_${suffix}_${name}` };
      for (const [type, data] of turn.slice(0, 5)) {
        const said = type === "session.text.delta" ? { delta: text } : { text };
        emit(
          type,
          "assistantMessageID" in data
            ? { ...data, ...reply, ...("text" in data || "delta" in data ? said : {}) }
            : data,
        );
      }
    };
    const report = `msg_report_${name}`;
    const enqueue = () =>
      emit("session.inbox.enqueued", {
        inboxID: report,
        item: {
          type: "synthetic",
          delivery: "queue",
          payload: {
            text: "made-up report",
            description: "make the thing",
            metadata: { source: "shell", shellID: "sh_made_up", state: "completed" },
          },
        },
      });
    emit("session.execution.started", {});
    if (during) {
      enqueue();
      emit("session.inbox.delivered", { inboxID: report });
      answer("reply", "made-up reply");
      return emit("session.execution.succeeded", {});
    }
    answer("reply", "made-up reply");
    emit("session.execution.succeeded", {});
    return void setTimeout(() => {
      enqueue();
      setTimeout(() => {
        emit("session.execution.started", {});
        emit("session.inbox.delivered", { inboxID: report });
        answer("more", "made-up follow-up");
        emit("session.execution.succeeded", {});
      }, 500);
    }, 2_000);
  };
  /** A shell command still running when its call returns; with "exits" it ends by itself. */
  const job = (prompt: string, exits: boolean) => {
    const name = prompt.replace(/\W/g, "_");
    const reply = { assistantMessageID: `msg_job_${name}` };
    const tool = { id: `call_${name}` };
    const shellID = exits ? "sh_exits" : "sh_stopped";
    emit("session.execution.started", {});
    emit(turn[0]![0], { ...turn[0]![1], ...reply });
    emit("session.tool.input.started", { ...reply, ...tool, name: "shell" });
    emit("session.tool.called", {
      ...reply,
      ...tool,
      input: { command: "make the thing", background: true },
      executed: true,
    });
    emit("session.tool.success", {
      ...reply,
      ...tool,
      content: [{ type: "text", text: "running" }],
      metadata: { shellID, status: "running" },
      executed: true,
    });
    emit(turn[4]![0], { ...turn[4]![1], ...reply });
    emit("session.execution.succeeded", {});
    if (exits) {
      setTimeout(() => emit("shell.exited", { id: shellID, exit: 0, status: "exited" }), 4_000);
    }
  };
  /** What OpenCode does once a command it ran is removed: reports it, and starts to answer. */
  const removed = (shellID: string) => {
    record({ write: "shell removed", shellID });
    setTimeout(() => {
      emit("session.inbox.enqueued", {
        inboxID: "msg_report_stopped",
        item: {
          type: "synthetic",
          delivery: "queue",
          payload: { text: "made-up report", metadata: { source: "shell", shellID } },
        },
      });
      emit("session.execution.started", {});
    }, 500);
  };
  // A run OpenCode drops without saying: nothing ends it, and it has nothing to stop.
  let abandoned = false;
  let dropped = false;
  /** A provider that retries, and then writes or gives up. */
  const retried = (prompt: string, gives: boolean) => {
    const name = prompt.replace(/\W/g, "_");
    const reply = { assistantMessageID: `msg_retry_${name}` };
    const error = { type: "provider.overloaded", message: "made-up overload" };
    emit("session.execution.started", {});
    emit(turn[0]![0], { ...turn[0]![1], ...reply });
    emit("session.retry.scheduled", { ...reply, attempt: 2, at: 1_700_000_000_000, error });
    setTimeout(() => {
      if (gives) return emit("session.execution.failed", { error });
      for (const [type, data] of turn.slice(1)) {
        emit(type, "assistantMessageID" in data ? { ...data, ...reply } : data);
      }
      return undefined;
    }, 1_500);
  };
  /** What the fixed session holds, kept for a comparison that cuts it. */
  const kept: Array<{ id: string; type: string; [field: string]: unknown }> = [];
  const keep = (id: string, type: string, text: string) => {
    const time = { created: 1_700_000_000_000 };
    kept.push(
      type === "assistant"
        ? {
            id,
            type,
            agent: "build",
            model: { providerID: "openai", id: "gpt-9" },
            content: [{ type: "text", text }],
            finish: "stop",
            time: { ...time, streamed: time.created, completed: time.created },
          }
        : { id, type, text, time },
    );
  };
  /** The history routes: listing, one message, cutting and forking. */
  const historyRoute = (
    route: string,
    method: string,
    query: URLSearchParams,
    input: Record<string, unknown>,
    send: (status: number, body: unknown) => void,
  ) => {
    if (route === "message") {
      const cursor = query.get("cursor");
      let listed = cursor === null ? [...kept] : kept.slice(Number(cursor.slice("after_".length)));
      const type = query.get("type");
      if (type !== null) listed = listed.filter((entry) => entry.type === type);
      if (cursor === null && query.get("order") !== "asc") listed.reverse();
      const data = listed.slice(0, Number(query.get("limit") ?? 50));
      const newest = cursor === null && query.get("limit") === "1" && kept.length > 0;
      return send(200, { data, cursor: newest ? { previous: `after_${kept.length}` } : {} });
    }
    if (route.startsWith("message/")) {
      const found = kept.find((entry) => entry.id === decodeURIComponent(route.slice(8)));
      return found === undefined
        ? send(404, {
            _tag: "MessageNotFoundError",
            sessionID: SESSION,
            messageID: route.slice(8),
            message: "no such message",
          })
        : send(200, { data: found });
    }
    if (route === "revert/stage") {
      record({ write: "revert", messageID: input.messageID });
      const at = kept.findIndex((entry) => entry.id === input.messageID);
      if (at >= 0) kept.length = at;
      return send(200, { data: { messageID: input.messageID } });
    }
    if (route === "revert/commit") {
      record({ write: "commit" });
      return send(204, "");
    }
    if (route === "revert" && method === "DELETE") return send(204, "");
    record({ write: "fork", before: input.before });
    forks += 1;
    return send(200, { data: forkedInfo(`ses_forked_${forks}`) });
  };
  let forks = 0;
  /** A session as OpenCode describes one, for a fork. */
  const forkedInfo = (id: string) => ({
    id,
    projectID: "p",
    title: "made up",
    cost: 0,
    tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
    time: { created: 1_700_000_000_000, updated: 1_700_000_000_000 },
    location: { directory: "C:\\fake" },
  });
  /** A forked session: it only has to take a turn. */
  const forkedRoute = (
    session: string,
    route: string | undefined,
    method: string,
    input: { id?: string; text?: string },
    send: (status: number, body: unknown) => void,
  ) => {
    if (route === undefined && method === "GET") return send(200, { data: forkedInfo(session) });
    if (route === "message") return send(200, { data: [], cursor: {} });
    if (route !== "prompt") return send(204, "");
    const { id = "msg_prompt", text = "" } = input;
    send(200, {
      data: {
        id,
        sessionID: session,
        time: { created: 1_700_000_000_000 },
        type: "user",
        payload: { text },
        delivery: "steer",
      },
    });
    return void setTimeout(() => {
      const reply = { assistantMessageID: `msg_reply_${session}` };
      for (const [type, data] of turn) {
        emit(type, "assistantMessageID" in data ? { ...data, ...reply } : data, session);
      }
    }, 500);
  };
  /**
   * A tool that starts work and returns: an image ("draw") or a Code Mode
   * script, which reports later unless the prompt says "to stop".
   */
  const launch = (prompt: string, text: string) => {
    const name = prompt.replace(/\W/g, "_");
    const reply = { assistantMessageID: `msg_launch_${name}` };
    const tool = { id: `call_launch_${name}` };
    const image = text.includes("draw");
    const stem = NodePath.join(state().folder ?? "", "made");
    const jobID = image ? "job_image" : text.includes("to stop") ? "job_stop" : "job_script";
    const run = (answer: string) => {
      for (const [type, data] of turn.slice(1)) {
        const said = type === "session.text.delta" ? { delta: answer } : { text: answer };
        const id = `msg_after_${name}`;
        emit(
          type,
          "assistantMessageID" in data
            ? {
                ...data,
                assistantMessageID: id,
                ...("text" in data || "delta" in data ? said : {}),
              }
            : data,
        );
      }
    };
    emit("session.execution.started", {});
    emit(turn[0]![0], { ...turn[0]![1], ...reply });
    const called = image ? "experimental_image_generate" : "execute";
    emit("session.tool.input.started", { ...reply, ...tool, name: called });
    emit("session.tool.called", { ...reply, ...tool, input: { code: "made up" }, executed: true });
    emit("session.tool.success", {
      ...reply,
      ...tool,
      content: [{ type: "text", text: "started" }],
      metadata: image ? { jobID, path: stem, model: "made-up-image" } : { jobID },
      executed: true,
    });
    emit(turn[4]![0], { ...turn[4]![1], ...reply });
    emit("session.execution.succeeded", {});
    if (jobID === "job_stop") return;
    setTimeout(() => {
      if (image) {
        NodeFS.writeFileSync(
          `${stem}.png`,
          Buffer.from(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
            "base64",
          ),
        );
      }
      const inboxID = `msg_report_${name}`;
      emit("session.inbox.enqueued", {
        inboxID,
        item: {
          type: "synthetic",
          delivery: "queue",
          payload: {
            text: image ? `Saved image: ${stem}.png (made-up-image).` : "made-up script result",
            metadata: {
              source: image ? "experimental_image_generate" : "codemode",
              jobID,
              state: "completed",
            },
          },
        },
      });
      if (image) return;
      emit("session.execution.started", {});
      emit("session.inbox.delivered", { inboxID });
      run("made-up script follow-up");
    }, 3_000);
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
    const fixed = {
      id: SESSION,
      projectID: "p",
      title: "made up",
      cost: 0,
      tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
      time: { created: 1_700_000_000_000, updated: 1_700_000_000_000 },
      location: { directory: location.directory },
    };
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
        if (action === "compact") {
          const admitted = { id: input.id ?? "msg_compact", sessionID: id };
          const time = { created: 1_700_000_000_000 };
          const item = { type: "compaction", payload: {}, delivery: "steer" };
          return send(200, { data: { ...admitted, time, ...item } });
        }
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
    const reply = new RegExp(`^/api/session/${SESSION}/permission/([^/]+)/reply$`).exec(
      url.pathname,
    );
    if (reply && unanswered.has(reply[1]!)) {
      const { id: requestID, finish } = unanswered.get(reply[1]!)!;
      unanswered.delete(requestID);
      send(204, "");
      emit("permission.replied", { requestID, reply: "once" });
      setTimeout(finish, 200);
      return undefined;
    }
    const added = /^\/api\/experimental\/mcp\/([^/]+)$/.exec(url.pathname)?.[1];
    if (added !== undefined && request.method === "PUT") {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () => {
        const name = decodeURIComponent(added);
        tools.set(name, JSON.parse(body).config);
        if (state().mcpFails && !mcpServers.has(name)) mcpServers.set(name, "failed");
        send(204, "");
      });
      return undefined;
    }
    const text = /^\/api\/session(?:\/ses_text(?:\/(.+))?)?$/.exec(url.pathname);
    if (text && request.method !== "GET" && request.method !== "PATCH") {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () => {
        const input = JSON.parse(body || "{}") as Record<string, unknown>;
        const creating =
          url.pathname === "/api/session" && String(input.title).startsWith("Ocean ");
        if (creating) {
          writing("create", input);
          return send(200, { data: { ...fixed, id: "ses_text" } });
        }
        if (url.pathname === "/api/session") return send(200, { data: fixed });
        if (request.method === "DELETE") {
          record({ write: "removed" });
          return send(204, "");
        }
        if (text[1] === "prompt") {
          writing("prompt", input);
          return send(200, {
            data: {
              id: "msg_text_prompt",
              sessionID: "ses_text",
              time: { created: 1_700_000_000_000 },
              type: "user",
              payload: { text: String(input.text) },
              delivery: "steer",
            },
          });
        }
        if (text[1] === "permission/per_text/reply") writing("reply", input);
        return send(204, "");
      });
      return undefined;
    }
    const shell = /^\/api\/shell\/([^/]+)$/.exec(url.pathname)?.[1];
    if (shell !== undefined && request.method === "DELETE") {
      send(204, "");
      return removed(decodeURIComponent(shell));
    }
    if (url.pathname === `/api/session/${SESSION}/interrupt`) {
      record({ write: "interrupt" });
      if (abandoned) {
        abandoned = false;
        return send(200, { interrupted: false });
      }
      send(200, { interrupted: true });
      return emit("session.execution.interrupted", { reason: "user" });
    }
    const cut = new RegExp(
      `^/api/session/${SESSION}/(message(?:/[^/]+)?|revert(?:/stage|/commit)?|fork)$`,
    ).exec(url.pathname)?.[1];
    if (state().history && cut !== undefined) {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () =>
        historyRoute(cut, request.method!, url.searchParams, JSON.parse(body || "{}"), send),
      );
      return undefined;
    }
    const [, forked, route] =
      /^\/api\/session\/(ses_forked_\d+)(?:\/(.+))?$/.exec(url.pathname) ?? [];
    if (forked !== undefined) {
      let body = "";
      request.on("data", (chunk) => (body += String(chunk)));
      request.on("end", () =>
        forkedRoute(forked, route, request.method!, JSON.parse(body || "{}"), send),
      );
      return undefined;
    }
    if (!agents && url.pathname === "/api/mcp") {
      const data = [...tools.keys()].map((name) => {
        const status = mcpServers.get(name) ?? "connected";
        return { name, status: status === "failed" ? { status, error: "made up" } : { status } };
      });
      return send(200, { location, data });
    }
    const asked = /^\/api\/experimental\/mcp\/([^/]+)\/connect$/.exec(url.pathname)?.[1];
    if (!agents && asked !== undefined && state().mcpFails) {
      mcpServers.set(decodeURIComponent(asked), "connected");
      record({ write: "mcp.connect" });
      return send(204, "");
    }
    const cancelled = /^\/api\/experimental\/job\/([^/]+)\/cancel$/.exec(url.pathname)?.[1];
    if (cancelled !== undefined) {
      record({ write: "cancel", jobID: decodeURIComponent(cancelled) });
      return send(204, "");
    }
    if (url.pathname === "/api/rpc/opencode.goal/get") return send(200, { output: goal });
    if (url.pathname === "/api/skill") {
      const data = [
        { id: "review", name: "review", path: "C:\\fake\\review\\SKILL.md", content: "made up" },
      ];
      return send(200, { location, data });
    }
    switch (url.pathname) {
      case "/api/command":
        return send(200, {
          location,
          data: ["slow", "quiet", "broken", "echo", "goal"].map((name) => ({ name })),
        });
      case `/api/session/${SESSION}/command`: {
        let body = "";
        request.on("data", (chunk) => (body += String(chunk)));
        request.on("end", () => {
          const { name, text = "" } = JSON.parse(body || "{}");
          if (state().history) {
            record({ write: "sent", id: `msg_command_${kept.length}`, text: `/${String(name)}` });
            keep(`msg_command_${kept.length}`, "user", `/${String(name)}`);
            keep(`msg_answer_${kept.length}`, "assistant", "made-up reply");
          }
          command(String(name), String(text), (status, body) =>
            send(status, status === 204 ? "" : (body ?? { name: "Broken" })),
          );
        });
        return undefined;
      }
      case "/api/session/active":
        return send(200, {
          data: Object.fromEntries([...active].map((session) => [session, { type: "running" }])),
        });
      case `/api/session/${SESSION}/message`:
        return send(200, { data: history.toReversed(), cursor: {} });
      case `/api/session/${SESSION}/permission`:
        return send(200, {
          data: [...unanswered.keys()].map((id) => ({
            id,
            sessionID: SESSION,
            action: "shell",
            resources: ["echo FIRST"],
          })),
        });
      case `/api/session/${SESSION}/form`:
        return send(200, { data: [] });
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
        if (request.method === "PATCH") return send(204, "");
        return send(200, { data: fixed });
      case `/api/session/${SESSION}/prompt`: {
        let body = "";
        request.on("data", (chunk) => (body += String(chunk)));
        request.on("end", () => {
          const {
            id = "msg_prompt",
            text = "",
            files,
            skills,
            delivery,
          } = JSON.parse(body || "{}");
          if (files !== undefined || skills !== undefined || delivery === "steer") {
            record({ write: "prompt", id, text, files, skills, delivery: delivery ?? undefined });
          }
          // OpenCode refuses the whole prompt over an image it cannot decode.
          if (files?.some((file: { name?: string }) => file.name === "broken.png")) {
            return send(400, {
              _tag: "InvalidRequestError",
              message: "Image could not be decoded: broken.png",
            });
          }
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
          // A report that reaches the turn ahead of its own prompt.
          const early = state().history && String(text).includes("early report");
          if (early) {
            record({ write: "sent", id: "msg_report_early", text: "the report" });
            keep("msg_report_early", "synthetic", "made-up report");
          }
          if (state().history) {
            record({ write: "sent", id, text });
            keep(String(id), "user", String(text));
            keep(`msg_answer_${kept.length}`, "assistant", "made-up reply");
          }
          setTimeout(() => {
            if (delivery === "steer" && held) return held(String(id), String(text));
            if (early) {
              const inboxID = "msg_report_early";
              const metadata = { source: "shell", shellID: "sh_early", state: "completed" };
              emit("session.execution.started", {});
              emit("session.inbox.enqueued", {
                inboxID,
                item: {
                  type: "synthetic",
                  delivery: "queue",
                  payload: { text: "made-up report", metadata },
                },
              });
              emit("session.inbox.delivered", { inboxID });
            }
            if (String(text).includes("hold")) return hold(String(id));
            if (String(text).includes("lose it")) {
              abandoned = true;
              dropped = true;
              emit("session.execution.started", {});
              return emit(turn[0]![0], { ...turn[0]![1], assistantMessageID: "msg_lost" });
            }
            if (/draw something|run a script/.test(String(text))) {
              return launch(String(id), String(text));
            }
            const spent = /spent (quota|plan)/.exec(String(text))?.[1];
            if (spent !== undefined) {
              const error =
                spent === "quota"
                  ? {
                      type: "provider.rate-limit",
                      message: "made-up limit",
                      response: { body: '{"error":{"resets_at":1800000000}}' },
                    }
                  : {
                      type: "provider.unknown",
                      message: "You've hit your session limit. Resets at 2027-01-15T05:00:00Z.",
                    };
              emit("session.execution.started", {});
              emit("session.execution.failed", { error });
              return undefined;
            }
            if (String(text).includes("retry")) {
              return retried(String(id), String(text).includes("gives up"));
            }
            if (String(text).includes("job")) {
              return job(String(id), String(text).includes("exits"));
            }
            if (String(text).includes("report during")) return background(String(id), true);
            if (String(text).includes("background")) return background(String(id), false);
            if (String(text).includes("code mode")) {
              const [returning, page] = ["returning", "page"].map((word) =>
                String(text).includes(word),
              );
              return void script(String(id), returning!, page!).catch((error) =>
                log(`script failed: ${error}`),
              );
            }
            if (!lost(String(id), String(text))) {
              // OpenCode says when a run begins, and after a run it lost Node
              // waits for that. Said only then: every thread here is one session.
              if (dropped) emit("session.execution.started", {});
              dropped = false;
              turn.forEach(([type, data]) => emit(type, data));
            }
          }, 500);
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
