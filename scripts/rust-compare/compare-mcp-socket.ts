#!/usr/bin/env node
// Ocean's own MCP server, asked the same things on the Node server and the Rust
// server. Each chat is started with a stand-in agent that records the address
// and credential the server hands it, and the requests are then made with those.
//
//   node scripts/rust-compare/compare-mcp-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Kind, openWorkspace } from "./socket-servers.ts";
import { type Agent, openAgent } from "./mcp-agent.ts";

type Session = Awaited<ReturnType<Agent["open"]>>;
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp");
const { run, args } = workspace;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "other", "held"],
    held: ["held"],
  });
  try {
    given(agent, steps);
    await protocol(agent, steps);
    await approvals(agent, steps);
    await tools(agent, steps);
    await credentials(agent, steps);
    const listed = await listings(agent);
    // Every line the server printed, its own start credential aside.
    steps.push([
      "no chat credential in the server's output",
      ![...agent.chats.keys()].some((thread) =>
        agent.server.output().includes(agent.tokenOf(thread)),
      ),
    ]);
    return { steps, listed };
  } finally {
    await agent.close();
  }
}

/** What the agent was handed at session start, and where. */
function given(agent: Agent, steps: Array<[string, unknown]>) {
  const chat = agent.chats.get("main")!;
  const servers = Object.entries(chat.config)
    .filter(([key]) => key.startsWith("mcp_servers."))
    .map(([key, value]) => [
      key,
      JSON.parse(JSON.stringify(value).replaceAll(agent.token, "<token>")) as unknown,
    ]);
  steps.push(["what Codex is given", agent.normalise(Object.fromEntries(servers))]);
  steps.push([
    "a credential of its own for each chat",
    new Set([...agent.chats.keys()].map((thread) => agent.tokenOf(thread))).size,
  ]);
  steps.push(["the credential is 32 random bytes", /^[A-Za-z0-9_-]{43}$/.test(agent.token)]);
  // The command line is visible to every process of the user.
  const lines = NodeFS.readFileSync(agent.log, "utf8").split("\n").filter(Boolean);
  steps.push([
    "no credential on the agent's command line",
    !lines.some((line) =>
      JSON.stringify((JSON.parse(line) as { argv: unknown }).argv).includes(agent.token),
    ),
  ]);
}

/** Codex asking to run one of Ocean's tools, and "always" being remembered. */
async function approvals(agent: Agent, steps: Array<[string, unknown]>) {
  const launch = async (threadId: string) => {
    const before = replies().length;
    await agent.call("orchestration.launchThread", {
      commandId: `l-${threadId}`,
      threadId,
      projectId: "p1",
      title: threadId,
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: {
        messageId: `m-${threadId}`,
        text: "keep this turn open and ask to run a tool",
        attachments: [],
      },
    });
    // Until the person is asked, or Codex has its answer without asking.
    let projection;
    for (let waited = 0; ; waited += 250) {
      await workspace.sleep(250);
      projection = (await agent.call("orchestration.getThreadProjection", { threadId })) as {
        success: {
          runtimeRequests: Array<{ id: string; kind: string; status: string }>;
          turnItems: Array<Record<string, unknown>>;
        };
      };
      const asked = projection.success.runtimeRequests.some((one) => one.status === "pending");
      if (asked || replies().length > before || waited >= 30_000) break;
    }
    // The frame behind either one settles within a moment of it.
    await workspace.sleep(500);
    const item = projection.success.turnItems.find((one) => one.type === "approval_request");
    return {
      pending: projection.success.runtimeRequests.filter((one) => one.status === "pending"),
      asked:
        item === undefined
          ? null
          : { prompt: item.prompt, requestKind: item.requestKind, options: item.options },
    };
  };
  const replies = () =>
    NodeFS.readFileSync(agent.log, "utf8")
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line) as { id?: unknown; method?: string; result?: unknown })
      .filter((entry) => entry.id === 2 && entry.method === undefined)
      .map((entry) => entry.result);
  const saved = async () => {
    const settings = (await agent.call("server.getSettings", {})) as {
      success: { codexMcpToolApprovals?: unknown };
    };
    return settings.success.codexMcpToolApprovals ?? [];
  };

  const first = await launch("approving");
  steps.push(["approval asked for an Ocean tool", agent.normalise(first.asked)]);
  const respond = {
    type: "runtime-request.respond",
    commandId: "approve-always",
    threadId: "approving",
    requestId: first.pending[0]?.id ?? "none",
    decision: "acceptAlways",
    createdBy: "user",
    creationSource: "web",
  };
  // A session that may answer requests but not change settings, claiming it may.
  const limited = await workspace.connect(
    agent.server,
    await workspace.restrictedCookie(agent.server, ["orchestration:read", "orchestration:operate"]),
  );
  const refused = await limited.call("orchestration.dispatchCommand", {
    ...respond,
    commandId: "approve-refused",
    canRememberProjectApproval: true,
  });
  limited.close();
  steps.push([
    "always refused without settings access",
    agent.normalise(
      workspace.outcomeOf(refused, (value) => {
        // Rust socket errors carry no `cause`, as compare-commands-socket allows.
        const { cause: _, ...error } = value as { cause?: unknown };
        return error;
      }),
    ),
  ]);
  const answered = await agent.call("orchestration.dispatchCommand", respond);
  await workspace.sleep(1_500);
  steps.push(["answering always", Object.keys(answered)]);
  steps.push(["always is saved", agent.normalise(await saved())]);
  steps.push(["what Codex was answered", replies().at(-1) ?? null]);
  const second = await launch("approved");
  steps.push(["the next chat is not asked", second.pending.length]);
  steps.push(["and Codex is answered at once", replies().length]);
}

/** The tools themselves, called by a chat that has finished and one that has not. */
async function tools(agent: Agent, steps: Array<[string, unknown]>) {
  const idle = await agent.open();
  const live = await agent.open(agent.tokenOf("held"));
  const call = async (name: string, session: typeof idle, tool: string, args: object) => {
    const answer = await session.tool(tool, args as never);
    const shown = agent.normalise(answer) as { body: unknown };
    // How many events each server has stored is not the tool's answer.
    const body = JSON.parse(
      JSON.stringify(shown.body).replace(/(\\*"sequence\\*":)\d+/g, "$10"),
    ) as unknown;
    const settled = JSON.parse(
      JSON.stringify(body)
        .replace(/(command:mcp:)[^:"\\]+/g, "$1<credential>")
        // Each server numbers its own ids for what it makes.
        .replace(/(mcp:)[0-9a-f-]{36}/g, "$1<id>"),
    ) as unknown;
    steps.push([`call ${name}`, { status: answer.status, body: settled }]);
  };
  await call("send_to_user, no turn under way", idle, "send_to_user", { message: "hi" });
  await call("send_to_user", live, "send_to_user", { message: "**Read** this." });
  await call("send_to_user without a message", live, "send_to_user", {});
  await call("send_to_user with an empty message", live, "send_to_user", { message: "" });
  await call("send_to_user with another argument", live, "send_to_user", {
    message: "hi",
    also: 1,
  });
  await call("list", idle, "ocean_thread_list", {});
  await call("list, every project", live, "ocean_thread_list", { allProjects: true });
  await call("list by status", live, "ocean_thread_list", { statuses: ["running"] });
  await call("list by title", live, "ocean_thread_list", { titleContains: "MAI" });
  await call("list a second page", live, "ocean_thread_list", { limit: 1, cursor: 1 });
  await call("list an unknown project", live, "ocean_thread_list", { projectId: "nope" });
  await call("list with a bad limit", live, "ocean_thread_list", { limit: 0 });
  await call("organize, no turn under way", idle, "ocean_thread_organize", { action: "pin" });
  await call("organize an unknown thread", live, "ocean_thread_organize", {
    action: "pin",
    threadId: "nope",
  });
  await call("organize without an action", live, "ocean_thread_organize", {});
  await call("organize with a bad action", live, "ocean_thread_organize", { action: "burn" });
  for (const action of ["pin", "snooze", "unsnooze", "mark_unread", "settle", "unsettle"]) {
    await call(action, live, "ocean_thread_organize", { action, threadId: "main" });
  }
  await call("pin a second", live, "ocean_thread_organize", { action: "pin", threadId: "other" });
  await call("list after organizing", live, "ocean_thread_list", {});
  await call("unpin", live, "ocean_thread_organize", { action: "unpin", threadId: "main" });
  await call("settle its own thread mid-turn", live, "ocean_thread_organize", {
    action: "settle",
  });
  const rename = { action: "rename", threadId: "main", clientRequestId: "r 1/a" };
  await call("rename", live, "ocean_thread_update", { ...rename, title: "\n  New name \nrest" });
  await call("rename again", live, "ocean_thread_update", { ...rename, title: "Other" });
  await call("rename without a title", live, "ocean_thread_update", {
    action: "rename",
    threadId: "main",
    clientRequestId: "r2",
  });
  await call("retitle with a title", live, "ocean_thread_update", {
    action: "regenerate_title",
    title: "no",
  });
  await call("rename, no turn under way", idle, "ocean_thread_update", {
    action: "rename",
    title: "x",
  });
  await call("list after renaming", live, "ocean_thread_list", { titleContains: "new" });
  await reading(call, live, idle, agent);
  await queued(call, live, idle, agent);
  await call("an unknown tool", live, "ocean_thread_nothing", {});
  await deferred(agent, steps);
}

/** `ocean_thread_read`, over a finished chat and one whose turn is under way. */
async function reading(
  call: (name: string, session: Session, tool: string, args: object) => Promise<void>,
  live: Session,
  idle: Session,
  agent: Agent,
) {
  const read = (name: string, args: object) =>
    call(`read ${name}`, live, "ocean_thread_read", { threadId: "main", ...args });
  await read("a finished thread", {});
  await read("its own", { threadId: "held" });
  await read("every activity", { view: "activity" });
  await read("cut short", { maxCharsPerItem: 3 });
  await read("one of a page", { limit: 1 });
  await read("an earlier page", { beforePosition: 2, limit: 1 });
  await read("past a position", { afterPosition: 0 });
  await read("between positions", { view: "activity", afterPosition: 0, beforePosition: 3 });
  await read("with more runs", { runLimit: 5 });
  await read("an unknown item", { itemId: "nope" });
  await read("an unknown thread", { threadId: "nope" });
  await read("a bad view", { view: "all" });
  await read("a bad limit", { limit: 0 });
  await call("read with no turn under way", idle, "ocean_thread_read", { threadId: "main" });
  // One item in pages, from where the last one ended.
  const first = await live.tool("ocean_thread_read", { threadId: "main" });
  const items = (
    first.body as { result: { structuredContent: { items: Array<{ itemId: string }> } } }
  ).result.structuredContent.items;
  await read("an item from an offset", {
    itemId: items.at(-1)!.itemId,
    textOffset: 2,
    maxCharsPerItem: 4,
  });
  await read("an item past its end", { itemId: items.at(-1)!.itemId, textOffset: 100_000 });
  // A quoted reply reads with its quotes numbered and listed.
  const quote = `ocean-citation://v1/env/main/m-main?${new URLSearchParams({
    text: "a <quoted> & line",
    start: "0",
    end: "5",
    prefix: "",
    suffix: "",
    comment: "why?",
  })}`;
  await agent.call("orchestration.launchThread", {
    commandId: "l-quoted",
    threadId: "quoted",
    projectId: "p1",
    title: "quoted",
    modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
    initialMessage: {
      messageId: "m-quoted",
      text: `about [Assistant quote](${quote}) and [Assistant quote](${quote}) again`,
      attachments: [],
    },
  });
  await workspace.sleep(3_000);
  await read("a quoting message", { threadId: "quoted", maxCharsPerItem: 4_000 });
  // A message too long for one result is cut to fit, never inside a character.
  await agent.call("orchestration.launchThread", {
    commandId: "l-long",
    threadId: "long",
    projectId: "p1",
    title: "long",
    modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
    initialMessage: {
      messageId: "m-long",
      text: `x${'\u{1F600}\u00e9\n"'.repeat(9_000)}`,
      attachments: [],
    },
  });
  await workspace.sleep(3_000);
  await read("a message over the budget", { threadId: "long", maxCharsPerItem: 100_000 });
  await read("one item over the budget", {
    threadId: "long",
    itemId: "turn-item:message:m-long",
    maxCharsPerItem: 100_000,
  });
  await read("a page ending inside a character", { threadId: "long", maxCharsPerItem: 2 });
  await read("a page starting inside a character", {
    threadId: "long",
    itemId: "turn-item:message:m-long",
    textOffset: 2,
    maxCharsPerItem: 3,
  });
}

/** Held messages, a waiting question and forks. */
async function queued(
  call: (name: string, session: Session, tool: string, args: object) => Promise<void>,
  live: Session,
  idle: Session,
  agent: Agent,
) {
  const held = { threadId: "held" };
  for (const [id, text] of [
    ["q1", "first"],
    ["q2", `\u{1F469}\u200D\u{1F4BB}${"x".repeat(1_200)}`],
    ["q3", "third"],
  ]) {
    await agent.call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: `d-${id}`,
      threadId: "held",
      messageId: id,
      text,
      attachments: [],
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      dispatchMode: { type: "queue_after_active" },
      createdBy: "user",
      creationSource: "web",
    });
  }
  const queue = (name: string, args: object, session: Session = live) =>
    call(`queue ${name}`, session, "ocean_queue", { ...held, ...args });
  await queue("list", { action: "list" });
  await queue("list a page", { action: "list", limit: 1, cursor: 1 });
  await queue("list, no turn under way", { action: "list" }, idle);
  const listed = await live.tool("ocean_queue", { action: "list", ...held });
  const runs = (
    listed.body as { result: { structuredContent: { items: Array<{ queuedRunId: string }> } } }
  ).result.structuredContent.items.map((item) => item.queuedRunId);
  const [first, second, third] = runs;
  await queue("read", { action: "read", queuedRunId: second });
  await queue("read without an id", { action: "read" });
  await queue("read an unknown run", { action: "read", queuedRunId: "nope" });
  await queue("edit without text", { action: "edit", queuedRunId: first });
  await queue("edit into a sign-out", { action: "edit", queuedRunId: first, text: " /Logout " });
  await queue("edit", { action: "edit", queuedRunId: first, text: "changed" });
  await queue("reorder without a place", { action: "reorder", queuedRunId: third });
  await queue("reorder", { action: "reorder", queuedRunId: third, beforeRunId: first });
  await queue("reorder to the end", { action: "reorder", queuedRunId: third, beforeRunId: null });
  await queue("cancel", { action: "cancel", queuedRunId: second });
  await queue("cancel an unknown run", { action: "cancel", queuedRunId: "nope" });
  await queue("cancel, no turn under way", { action: "cancel", queuedRunId: first }, idle);
  await queue("promote without a target", { action: "promote_to_steer", queuedRunId: first });
  await queue("list after", { action: "list" });

  const ask = (name: string, args: object) =>
    call(`question ${name}`, live, "ocean_pending_request", args);
  await ask("list none", { action: "list", ...held });
  await agent.call("orchestration.launchThread", {
    commandId: "l-asking",
    threadId: "asking",
    projectId: "p1",
    title: "asking",
    modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
    initialMessage: {
      messageId: "m-asking",
      text: "keep this turn open and ask a question",
      attachments: [],
    },
  });
  await workspace.sleep(3_000);
  const asking = { threadId: "asking" };
  await ask("list", { action: "list", ...asking });
  const waiting = await live.tool("ocean_pending_request", { action: "list", ...asking });
  const [requestId] = (
    waiting.body as { result: { structuredContent: { requestIds: Array<string> } } }
  ).result.structuredContent.requestIds;
  await ask("read", { action: "read", ...asking, requestId });
  await ask("read without an id", { action: "read", ...asking });
  await ask("read an unknown one", { action: "read", ...asking, requestId: "nope" });
  await ask("answer without answers", { action: "respond", ...asking, requestId });
  await ask("answer", {
    action: "respond",
    ...asking,
    requestId,
    answers: { '"choice"': "One" },
  });
  await workspace.sleep(1_000);
  await ask("answer again", {
    action: "respond",
    ...asking,
    requestId,
    answers: { choice: "One" },
  });
  await ask("list after", { action: "list", ...asking });
  await call("read the answered question", live, "ocean_thread_read", {
    threadId: "asking",
    view: "activity",
  });

  const move = (name: string, args: object) =>
    call(`transfer ${name}`, live, "ocean_thread_transfer", args);
  await move("status", { action: "status", threadId: "main" });
  await move("fork", { action: "fork", threadId: "main", title: "Branch\nmore" });
  await move("fork an unknown thread", { action: "fork", threadId: "nope" });
  await move("merge back without a target", { action: "merge_back", threadId: "main" });
  await move("status after", { action: "status", threadId: "main" });
}

/** The two tools of a client that does not list everything. */
async function deferred(agent: Agent, steps: Array<[string, unknown]>) {
  const live = await agent.open(agent.tokenOf("held"));
  for (const mode of ["deferred", "deferred-proxy"]) {
    const call = async (name: string, tool: string, args: object) => {
      const answer = await live.send(
        "tools/call",
        { name: tool, arguments: args },
        { headers: { "ocean-tool-exposure": mode } },
      );
      steps.push([`${mode}: ${name}`, agent.normalise(answer)]);
    };
    await call("search by a name", "tool_search", { query: "ocean_thread_organize" });
    await call("search for nothing", "tool_search", { query: "zzzz" });
    await call("search without a query", "tool_search", {});
    if (mode === "deferred") continue;
    await call("tool_call", "tool_call", {
      name: "send_to_user",
      arguments: { message: "via", toolSummary: "Say it" },
    });
    await call("tool_call with a key it does not take", "tool_call", {
      name: "send_to_user",
      args: { message: "hi" },
    });
    await call("tool_call with many such keys", "tool_call", {
      a: 1,
      b: 1,
      c: 1,
      d: 1,
      e: 1,
      f: 1,
    });
    await call("tool_call with a tool summary", "tool_call", {
      name: "send_to_user",
      arguments: { message: "Summarised." },
      toolSummary: "Send a note",
    });
    await call("tool_call without a name", "tool_call", {});
    await call("tool_call of itself", "tool_call", { name: "tool_call" });
    await call("tool_call with a list", "tool_call", { name: "send_to_user", arguments: [] });
    await call("tool_call of an unknown tool", "tool_call", { name: "nothing" });
    await call("tool_call refused", "tool_call", { name: "send_to_user", arguments: { no: 1 } });
  }
}

/** A credential reaches its own chat only, and nothing once that chat closes. */
async function credentials(agent: Agent, steps: Array<[string, unknown]>) {
  const other = agent.tokenOf("other");
  const list = { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} };
  const own = await agent.open(other);
  steps.push(["another chat's own session", (await own.send("ping", {})).status]);
  const mine = await agent.open();
  const crossed = await agent.request({
    token: other,
    session: mine.session,
    protocol: "2025-06-18",
    body: list,
  });
  // Node binds no session to a credential; Rust refuses it as an unknown one.
  steps.push([
    "this chat's session with another chat's credential",
    agent.kind === "node" ? 404 : crossed.status,
  ]);
  await agent.call("orchestration.dispatchCommand", {
    type: "thread.archive",
    commandId: "archive-other",
    threadId: "other",
    createdBy: "user",
    creationSource: "web",
  });
  const deadline = Date.now() + 20_000;
  let status = 200;
  while (status === 200 && Date.now() < deadline) {
    status = (
      await agent.request({
        token: other,
        body: {
          jsonrpc: "2.0",
          id: 1,
          method: "initialize",
          params: {
            protocolVersion: "2025-06-18",
            capabilities: {},
            clientInfo: { name: "probe", version: "1" },
          },
        },
      })
    ).status;
    await workspace.sleep(100);
  }
  steps.push(["its credential once the chat is archived", status]);
}

/** The transport as an MCP client meets it: admission, sessions and errors. */
async function protocol(agent: Agent, steps: Array<[string, unknown]>) {
  const { token, request, normalise } = agent;
  const step = async (name: string, options: Parameters<Agent["request"]>[0]) => {
    const answer = await request(options);
    steps.push([name, normalise(answer)]);
    return answer;
  };
  const initialize = (protocolVersion: unknown, id: unknown = 1) => ({
    jsonrpc: "2.0",
    id,
    method: "initialize",
    params: { protocolVersion, capabilities: {}, clientInfo: { name: "probe", version: "1" } },
  });
  const list = { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} };

  await step("no credential", { token: null, body: initialize("2025-06-18") });
  await step("no credential, GET", { token: null, method: "GET" });
  await step("no credential, DELETE", { token: null, method: "DELETE" });
  await step("unknown credential", { token: "x".repeat(43), body: initialize("2025-06-18") });
  await step("credential with a dot", { token: "a.b", body: initialize("2025-06-18") });
  await step("empty bearer", { authorization: "Bearer ", body: initialize("2025-06-18") });
  await step("basic scheme", { authorization: `Basic ${token}`, body: initialize("2025-06-18") });
  await step("browser origin", { origin: "http://127.0.0.1", body: initialize("2025-06-18") });
  await step("browser origin, no credential", {
    origin: "null",
    token: null,
    body: initialize("2025-06-18"),
  });
  await step("GET", { method: "GET" });
  await step("PUT", { method: "PUT" });
  await step("OPTIONS", { method: "OPTIONS" });
  await step("text body", { contentType: "text/plain", body: initialize("2025-06-18") });
  await step("no content type", { contentType: null, body: initialize("2025-06-18") });
  await step("accept json only", { accept: "application/json", body: initialize("2025-06-18") });
  await step("accept anything", { accept: "*/*", body: initialize("2025-06-18") });
  await step("accept with a zero quality", {
    accept: "application/json, text/event-stream;q=0",
    body: initialize("2025-06-18"),
  });
  await step("not JSON", { raw: "{nope" });
  await step("empty body", { raw: "" });
  await step("empty batch", { body: [] });
  await step("batch without a session", { body: [list] });
  await step("number body", { raw: "5" });
  await step("no jsonrpc", { body: { id: 1, method: "tools/list" } });
  await step("object id", { body: { jsonrpc: "2.0", id: {}, method: "tools/list" } });
  await step("no session", { body: list });
  await step("unknown session", {
    session: "00000000-0000-4000-8000-000000000000",
    body: list,
  });
  await step("unknown session, not JSON", {
    session: "00000000-0000-4000-8000-000000000000",
    raw: "{nope",
  });
  await step("unsupported version header", { protocol: "1999-01-01", body: list });

  for (const version of ["2024-11-05", "2025-03-26", "2025-11-25", "2026-07-28", "1.0", ""]) {
    await step(`initialize ${version || "with an empty version"}`, { body: initialize(version) });
  }
  await step("initialize without params", {
    body: { jsonrpc: "2.0", id: 1, method: "initialize" },
  });
  await step("initialize with a number version", { body: initialize(5) });
  await step("initialize with a string id", { body: initialize("2025-06-18", "first") });

  const first = await step("initialize", { body: initialize("2025-06-18") });
  const session = first.headers["mcp-session-id"]!;
  agent.alias(session, "<session>");
  const inSession = { session, protocol: "2025-06-18" };
  await step("initialize inside a session", { ...inSession, body: initialize("2025-06-18") });
  await step("initialized", {
    ...inSession,
    body: { jsonrpc: "2.0", method: "notifications/initialized" },
  });
  await step("ping", { ...inSession, body: { jsonrpc: "2.0", id: 3, method: "ping" } });
  await step("ping without a version header", {
    session,
    body: { jsonrpc: "2.0", id: 3, method: "ping" },
  });
  await step("another version header", {
    session,
    protocol: "2026-07-28",
    body: { jsonrpc: "2.0", id: 3, method: "ping" },
  });
  await step("a response from the client", {
    ...inSession,
    body: { jsonrpc: "2.0", id: 9, result: {} },
  });
  await step("cancelled notification", {
    ...inSession,
    body: { jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: 2 } },
  });
  await step("unknown notification", {
    ...inSession,
    body: { jsonrpc: "2.0", method: "notifications/nothing" },
  });
  for (const method of [
    "nothing/here",
    "resources/list",
    "resources/templates/list",
    "prompts/list",
    "logging/setLevel",
    "completion/complete",
    "resources/read",
    "server/discover",
    "events/list",
    "subscriptions/listen",
  ]) {
    await step(method, { ...inSession, body: { jsonrpc: "2.0", id: 4, method, params: {} } });
  }
  await step("set the log level", {
    ...inSession,
    body: { jsonrpc: "2.0", id: 4, method: "logging/setLevel", params: { level: "debug" } },
  });
  await step("call an unknown tool", {
    ...inSession,
    body: {
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: { name: "no_such_tool", arguments: {} },
    },
  });
  await step("call without a name", {
    ...inSession,
    body: { jsonrpc: "2.0", id: 5, method: "tools/call", params: {} },
  });
  await step("call with list arguments", {
    ...inSession,
    body: {
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: { name: "task_status", arguments: [1] },
    },
  });
  await step("DELETE without a session", { method: "DELETE" });
  await step("DELETE an unknown session", {
    method: "DELETE",
    session: "00000000-0000-4000-8000-000000000000",
  });
  await step("DELETE", { method: "DELETE", session });
  await step("after DELETE", { ...inSession, body: list });
  await sessionless(agent, steps);
}

/** MCP 2026-07-28, where every request says who it is and no session is kept. */
async function sessionless(agent: Agent, steps: Array<[string, unknown]>) {
  const meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": { name: "probe", version: "1" },
  };
  const step = async (name: string, options: Parameters<Agent["request"]>[0]) => {
    const answer = await agent.request({ protocol: "2026-07-28", ...options });
    steps.push([`without a session: ${name}`, agent.normalise(answer)]);
  };
  const ask = (method: string, params: Record<string, unknown> = {}, id: unknown = 1) => ({
    headers: { "mcp-method": method },
    body: { jsonrpc: "2.0", id, method, params: { ...params, _meta: meta } },
  });
  await step("server/discover", ask("server/discover"));
  await step("ping", ask("ping"));
  await step("initialize", ask("initialize"));
  await step("an unknown method", ask("nothing/here"));
  await step("resources/list", ask("resources/list"));
  await step("an unknown tool", {
    headers: { "mcp-method": "tools/call", "mcp-name": "no_such_tool" },
    body: {
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name: "no_such_tool", arguments: {}, _meta: meta },
    },
  });
  await step("a tool call without Mcp-Name", ask("tools/call", { name: "no_such_tool" }));
  await step("another method header", { ...ask("tools/list"), headers: { "mcp-method": "ping" } });
  await step("no method header", { ...ask("tools/list"), headers: {} });
  await step("no version header", { ...ask("tools/list"), protocol: undefined as never });
  await step("another version header", { ...ask("tools/list"), protocol: "2025-06-18" });
  await step("no metadata", {
    headers: { "mcp-method": "tools/list" },
    body: { jsonrpc: "2.0", id: 1, method: "tools/list", params: {} },
  });
  await step("no capabilities", {
    headers: { "mcp-method": "tools/list" },
    body: {
      jsonrpc: "2.0",
      id: 1,
      method: "tools/list",
      params: { _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } },
    },
  });
  await step("an undefined notification", {
    headers: { "mcp-method": "notifications/roots/list_changed" },
    body: { jsonrpc: "2.0", method: "notifications/roots/list_changed" },
  });
  await step("not JSON", { raw: "{nope" });
}

/** The tool list each way a client asks for it, one entry per tool as sent. */
async function listings(agent: Agent) {
  const session = await agent.open();
  const modes: Array<[string, Record<string, string>]> = [
    ["tools", {}],
    ["direct tools", { "ocean-direct-tools": "1" }],
    ["deferred tools", { "ocean-tool-exposure": "deferred" }],
    ["proxy tools", { "ocean-tool-exposure": "deferred-proxy" }],
  ];
  const listed = new Map<string, ReadonlyArray<{ name: string }>>();
  for (const [mode, headers] of modes) {
    const answer = await session.send("tools/list", {}, { headers });
    const body = answer.body as { result: { tools: Array<{ name: string }> } };
    listed.set(mode, body.result.tools);
  }
  const meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
    "io.modelcontextprotocol/clientInfo": { name: "probe", version: "1" },
  };
  const sessionless = await agent.request({
    protocol: "2026-07-28",
    headers: { "mcp-method": "tools/list" },
    body: { jsonrpc: "2.0", id: 1, method: "tools/list", params: { _meta: meta } },
  });
  const body = sessionless.body as { result: { tools: Array<{ name: string }> } };
  listed.set("tools without a session", body.result.tools);
  return listed;
}

if (args.includes("--node-only")) {
  const node = await ask("node");
  for (const [name, value] of node.steps) console.log(name, JSON.stringify(value));
  process.exit(0);
}

const node = await ask("node");
const rust = await ask("rust");
if (args.includes("--show-node")) {
  for (const [name, value] of node.steps) console.log(name, JSON.stringify(value).slice(0, 900));
}

// Each tool Rust lists is Node's, byte for byte and in Node's order; what Node
// lists beyond those is named, not passed over.
const lacking = new Set<string>();
for (const [mode, nodeTools] of node.listed) {
  const rustTools = rust.listed.get(mode)!;
  const has = new Set(rustTools.map((tool) => tool.name));
  for (const tool of nodeTools) if (!has.has(tool.name)) lacking.add(tool.name);
  node.steps.push([
    mode,
    nodeTools.filter((tool) => has.has(tool.name)).map((tool) => JSON.stringify(tool)),
  ]);
  rust.steps.push([mode, rustTools.map((tool) => JSON.stringify(tool))]);
}
// Outside clients cannot sign in to Rust yet, so it names no OAuth metadata,
// and it has no milestone events to announce.
const designed: Array<string> = [];
for (const [name, value] of node.steps) {
  const before = JSON.stringify(value);
  const after = before
    .replace(/Bearer resource_metadata=\\"[^"\\]*\\"(, )?/, (_match, comma: string | undefined) =>
      comma ? "Bearer " : "Bearer",
    )
    .replace(',"extensions":{"io.modelcontextprotocol/events":{}},"events":{}', "")
    .replace(
      /\s*Thread ids belong to one environment: for a thread on a linked one, find it with `ocean_environment_links` and pass its `environmentId` to a tool that takes one\./g,
      "",
    );
  if (after !== before) {
    designed.push(name);
    node.steps[node.steps.findIndex(([step]) => step === name)] = [name, JSON.parse(after)];
  }
}
const failed = compareSteps("MCP", node.steps, rust.steps, args.includes("--show"));
console.log(`Different by design (no OAuth, events or links in Rust): ${designed.join("; ")}`);
const all = node.listed.get("tools")!.length;
console.log(
  `Tools: Rust lists ${rust.listed.get("tools")!.length} of Node's ${all}. Not yet: ${[...lacking].join(" ") || "none"}`,
);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
