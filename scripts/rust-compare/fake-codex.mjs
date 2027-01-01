// A stand-in for `codex app-server`: answers each request with the frames of
// one recorded turn, whatever the prompt is, and what a server asks before it
// offers the agent. No account and no network.
//
//   node fake-codex.mjs app-server
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeReadline from "node:readline";

// An update comparison reads the version from the stand-in's package file.
const packageFile = process.env.FAKE_CODEX_PACKAGE;
const installed = packageFile
  ? JSON.parse(NodeFS.readFileSync(packageFile, "utf8")).version
  : undefined;
if (installed === "broken") {
  process.stderr.write("stand-in: this release does not start\n");
  process.exit(1);
}

if (process.argv.includes("--version")) {
  process.stdout.write(`codex-cli ${installed ?? "0.156.1"}\n`);
  process.exit(0);
}

const recording = new URL(
  "../../apps/server/testkit/fixtures/simple/codex_transcript.ndjson",
  import.meta.url,
);
const results = new Map();
const after = new Map();
let method;
for (const line of NodeFS.readFileSync(recording, "utf8").split("\n").filter(Boolean)) {
  const entry = JSON.parse(line);
  if (entry.type === "expect_outbound" && entry.frame.method) method = entry.frame.method;
  if (entry.type !== "emit_inbound") continue;
  if (entry.frame.id !== undefined && entry.frame.result !== undefined) {
    results.set(method, entry.frame.result);
  } else {
    after.set(method, [...(after.get(method) ?? []), entry.frame]);
  }
}

// A resumed thread is answered as a started one is.
results.set("thread/resume", results.get("thread/start"));
// Hook runs as Codex reports them: two warnings from one handler, then a stop.
function hookFrames(turnId) {
  const run = (id, status, entries, more = {}) => ({
    method: "hook/completed",
    params: {
      threadId: thread,
      turnId,
      run: {
        id,
        status,
        entries,
        eventName: "postToolUse",
        displayOrder: 0,
        executionMode: "sync",
        handlerType: "command",
        scope: "turn",
        sourcePath: "C:/made-up/hooks.json",
        startedAt: 1,
        ...more,
      },
    },
  });
  const said = (kind, text) => ({ kind, text });
  const warned = [
    said("warning", "\u001b[33m mind the step \u001b[0m"),
    said("context", "not shown"),
    said("warning", "and the next"),
  ];
  return [
    run("h1", "completed", warned, { source: "project" }),
    run("h1", "completed", [said("warning", "mind it again")]),
    run("h2", "stopped", [said("stop", "that is enough")], { source: "user" }),
  ];
}
const model = (id, index) => ({
  id,
  model: id,
  displayName: id,
  description: "",
  hidden: false,
  isDefault: index === 0,
  defaultReasoningEffort: "low",
  supportedReasoningEfforts: [{ reasoningEffort: "low", description: "" }],
  availableAccessPrograms: { cyber: ["daybreakBlue", "standard"] },
});
for (const [name, result] of [
  ["account/read", { account: { type: "apiKey" }, requiresOpenaiAuth: false }],
  ["skills/list", { data: [] }],
  ["model/list", { data: ["gpt-6.3-astra", "gpt-6-luna"].map(model), nextCursor: null }],
  ["config/read", { config: {}, origins: {} }],
  ["configRequirements/read", { requirements: null }],
  ["feedback/upload", { threadId: "fb-123" }],
]) {
  results.set(name, result);
}
if (installed) {
  results.set("initialize", {
    ...results.get("initialize"),
    userAgent: `Ocean/${installed} (Windows 11; x86_64)`,
  });
}

const nativeThread = results.get("thread/start").thread.id;
const nativeTurn = results.get("turn/start").turn.id;
// Each thread and turn gets ids of its own, as the real program's do, also
// when one process holds several threads.
let thread = nativeThread;
let threads = 0;
let turns = 0;
// The turns of each thread, newest first, for a rewind.
const history = new Map();
// The end of a turn that waits to be stopped, by thread.
const stoppable = new Map();
// The recorded reply has one id. A test that keeps several replies asks for
// ids of their own, which the real program always gives.
const unique = process.env.FAKE_UNIQUE_IDS === "1" ? `${process.pid}` : undefined;
const own = (value) => {
  const text = JSON.stringify(value)
    .replaceAll(nativeThread, thread)
    .replaceAll(nativeTurn, `${thread}-turn-${turns}`);
  return JSON.parse(
    unique === undefined
      ? text
      : text.replaceAll(/msg_[0-9a-f]{20,}/g, `msg_${thread}_${turns}_${unique}`),
  );
};
const send = (frame) => process.stdout.write(`${JSON.stringify(frame)}\n`);

/** The notifications of one turn's tools, ids told apart by the turn. */
function toolFrames(turnId, unfinished) {
  const at = 1_800_000_000_000;
  const params = (item) => ({ threadId: thread, turnId, item });
  const id = (kind) => `${kind}-${thread}-${turns}`;
  const started = (item) => ({
    method: "item/started",
    params: { ...params(item), startedAtMs: at },
  });
  const completed = (item) => ({
    method: "item/completed",
    params: { ...params(item), completedAtMs: at + 1 },
  });
  const both = (item, end) => [
    started({ ...item, ...end.at(0) }),
    completed({ ...item, ...end.at(1) }),
  ];
  const usage = (totalTokens) => ({
    method: "thread/tokenUsage/updated",
    params: {
      threadId: thread,
      turnId,
      tokenUsage: Object.fromEntries(
        ["total", "last"].map((key) => [
          key,
          {
            totalTokens,
            inputTokens: totalTokens - 1,
            cachedInputTokens: 0,
            outputTokens: 1,
            reasoningOutputTokens: 0,
          },
        ]),
      ),
    },
  });
  const run = (status) => [{ status: "inProgress" }, { status }];
  const mcp = {
    type: "mcpToolCall",
    server: "docs_server",
    tool: "look_up",
    arguments: { q: "a" },
  };
  const dynamic = { type: "dynamicToolCall", tool: "js", arguments: { code: "sky.click()" } };
  const picture = { type: "imageGeneration", result: "", revisedPrompt: "a made-up cat" };
  if (unfinished) {
    return [
      started({ ...mcp, id: id("mcp"), status: "inProgress" }),
      started({ ...dynamic, id: id("dyn"), status: "inProgress" }),
      started({ ...picture, id: id("img"), status: "inProgress" }),
      started({ type: "contextCompaction", id: id("compact") }),
    ];
  }
  return [
    ...both({ ...mcp, id: id("mcp") }, [
      { status: "inProgress" },
      {
        status: "completed",
        result: {
          content: [{ type: "text", text: "found" }],
          structuredContent: { hits: 1 },
        },
      },
    ]),
    ...both({ ...mcp, id: id("mcp-failed") }, [
      { status: "inProgress" },
      { status: "failed", error: { message: "no such thing" } },
    ]),
    ...both({ ...mcp, id: id("mcp-app"), server: "browser", tool: "open" }, [
      { status: "inProgress" },
      {
        status: "completed",
        result: {
          content: [],
          _meta: {
            "codex/toolSurface": {
              kind: "browserUse",
              browserFamily: "chrome",
              openTabs: [{ url: "https://example.invalid/page" }],
            },
          },
        },
      },
    ]),
    ...both({ ...mcp, id: id("mcp-desktop"), server: "computer", tool: "click" }, [
      { status: "inProgress" },
      {
        status: "completed",
        result: {
          content: [],
          _meta: {
            "codex/toolSurface": {
              kind: "computerUse",
              app: { kind: "appId", appId: "com.apple.finder" },
            },
          },
        },
      },
    ]),
    ...both({ ...mcp, id: id("mcp-ocean"), server: "ocean", tool: "send_to_user" }, [
      { status: "inProgress" },
      { status: "completed", result: { content: [{ type: "text", text: "sent" }] } },
    ]),
    ...both({ ...dynamic, id: id("dyn") }, [
      { status: "inProgress" },
      {
        status: "completed",
        success: true,
        contentItems: [
          { type: "inputText", text: "done" },
          { type: "inputImage", imageUrl: "data:image/png;base64,aGVsbG8=" },
        ],
      },
    ]),
    ...both(
      {
        type: "dynamicToolCall",
        id: id("named"),
        namespace: "tools",
        tool: "Skill",
        arguments: {},
      },
      run("declined"),
    ),
    ...both({ type: "imageView", id: id("view"), path: "C:\\made up\\seen.png" }, [{}, {}]),
    ...both({ ...picture, id: id("img") }, [
      { status: "inProgress" },
      { status: "completed", savedPath: "C:\\made up\\cat #1.png" },
    ]),
    ...both({ ...picture, id: id("img-failed") }, run("failed")),
    ...both({ type: "sleep", id: id("sleep"), durationMs: 5 }, [{}, {}]),
    usage(100),
    started({ type: "contextCompaction", id: id("compact") }),
    usage(40),
    completed({ type: "contextCompaction", id: id("compact") }),
    ...both({ type: "webSearch", id: id("search"), query: "made up" }, [{}, {}]),
    ...subagentFrames(turnId, id),
  ];
}

/** A subagent that uses tools of its own, then finishes. */
function subagentFrames(turnId, id) {
  const at = 1_800_000_000_000;
  const child = `0b${thread.slice(2)}`;
  const childTurn = `${child}-turn-${turns}`;
  const activity = (kind) => ({
    type: "subAgentActivity",
    id: id(`activity-${kind}`),
    kind,
    agentThreadId: child,
    agentPath: "/root/helper",
  });
  const note = (method, threadId, turn, item) => ({
    method,
    params: {
      threadId,
      turnId: turn,
      item,
      ...(method === "item/started" ? { startedAtMs: at } : { completedAtMs: at + 1 }),
    },
  });
  const root = (item) => [
    note("item/started", thread, turnId, item),
    note("item/completed", thread, turnId, item),
  ];
  const inChild = (item, done = item) => [
    note("item/started", child, childTurn, item),
    note("item/completed", child, childTurn, done),
  ];
  const turn = (method, status) => ({
    method,
    params: {
      threadId: child,
      turn: {
        id: childTurn,
        items: [],
        status,
        error: null,
        startedAt: 1_800_000_000,
        completedAt: status === "inProgress" ? null : 1_800_000_001,
      },
    },
  });
  const change = {
    type: "fileChange",
    id: id("child-change"),
    changes: [{ path: "made-up.txt", kind: { type: "add" }, diff: "one\ntwo\n" }],
  };
  const search = { type: "webSearch", id: id("child-search"), query: "made up" };
  const tool = {
    type: "mcpToolCall",
    id: id("child-mcp"),
    server: "docs_server",
    tool: "look_up",
    arguments: { q: "b" },
  };
  return [
    ...root(activity("started")),
    turn("turn/started", "inProgress"),
    ...inChild({ ...change, status: "inProgress" }, { ...change, status: "completed" }),
    ...inChild(search),
    ...inChild(
      { ...tool, status: "inProgress" },
      { ...tool, status: "completed", result: { content: [{ type: "text", text: "found" }] } },
    ),
    ...inChild({ type: "imageView", id: id("child-view"), path: "C:\\made up\\child.png" }),
    turn("turn/completed", "completed"),
    ...root(activity("completed")),
  ];
}

/** A command that finishes after its turn. */
function lateCommand(turnId) {
  const item = {
    type: "commandExecution",
    id: `late-${thread}-${turns}`,
    command: "sleep 5 && echo done",
    cwd: process.cwd(),
    processId: "42",
    source: "unifiedExecStartup",
    status: "inProgress",
    commandActions: [],
    aggregatedOutput: null,
    exitCode: null,
    durationMs: null,
  };
  const note = (method, fields) => ({
    method,
    params: {
      threadId: thread,
      turnId,
      item: { ...item, ...fields },
      startedAtMs: 1,
      completedAtMs: 2,
    },
  });
  return {
    before: [note("item/started", {})],
    after: [
      note("item/completed", { status: "completed", aggregatedOutput: "done\n", exitCode: 0 }),
    ],
  };
}

/** A subagent that answers after the turn that started it. */
function lateHelper(turnId) {
  const child = `0c${thread.slice(2)}`;
  const childTurn = `${child}-turn-${turns}`;
  const frames = subagentFrames(turnId, (kind) => `${kind}-${thread}-${turns}`).filter(
    (frame) => frame.params.item === undefined || frame.params.item.type === "subAgentActivity",
  );
  const named = JSON.parse(JSON.stringify(frames).replaceAll(`0b${thread.slice(2)}`, child));
  const message = {
    type: "agentMessage",
    id: `answer-${thread}-${turns}`,
    text: "made-up answer",
    phase: "final_answer",
  };
  const note = (method) => ({
    method,
    params: { threadId: child, turnId: childTurn, item: message, startedAtMs: 1, completedAtMs: 2 },
  });
  // Started inside the turn; its end and answer come later.
  const [activity, activityDone, began, ended] = named;
  return {
    before: [activity, activityDone, began],
    after: [note("item/started"), note("item/completed"), ended],
  };
}

// A test that must see what a server told the agent names a file for it.
const log = process.env.FAKE_AGENT_LOG;

NodeReadline.createInterface({ input: process.stdin }).on("line", (line) => {
  const request = JSON.parse(line);
  if (log) {
    NodeFS.appendFileSync(log, `${JSON.stringify({ argv: process.argv.slice(2), ...request })}\n`);
  }
  if (request.id === undefined || request.method === undefined) return;
  if (request.method === "thread/start") {
    threads += 1;
    const own = String(process.pid % 1_000_000).padStart(6, "0");
    thread = `${nativeThread.slice(0, -8)}${own}${String(threads % 100).padStart(2, "0")}`;
  } else if (request.params?.threadId) {
    thread = request.params.threadId;
  }
  if (request.method === "turn/start") {
    turns += 1;
    const { turn } = results.get("turn/start");
    const done = { ...turn, id: `${thread}-turn-${turns}`, items: [], status: "completed" };
    history.set(thread, [done, ...(history.get(thread) ?? [])]);
  }
  // A rewind reads the thread and its turns, then drops the newer ones.
  if (request.method === "thread/backgroundTerminals/list") {
    const more = request.params?.cursor === undefined;
    const result = { data: [{ processId: more ? "7" : "42" }], nextCursor: more ? "2" : null };
    send({ id: request.id, result });
    return;
  }
  if (request.method === "thread/turns/list") {
    send({ id: request.id, result: { data: history.get(thread) ?? [], nextCursor: null } });
    return;
  }
  if (request.method === "thread/read" || request.method === "thread/revert") {
    const dropped = (history.get(thread) ?? []).findIndex(
      (turn) => turn.id === request.params.beforeTurnId,
    );
    if (dropped >= 0) history.set(thread, history.get(thread).slice(dropped + 1));
    const { thread: started } = results.get("thread/start");
    const stored = { ...started, historyMode: "paginated", status: { type: "idle" } };
    const reply = { id: request.id, result: own({ thread: stored }) };
    // A test that must act while the provider rewinds holds the answer back.
    const hold = process.env.FAKE_REWIND_HOLD;
    if (!hold || !NodeFS.existsSync(hold)) {
      send(reply);
      return;
    }
    NodeFS.writeFileSync(`${hold}.reached`, "");
    const waiting = setInterval(() => {
      if (NodeFS.existsSync(hold)) return;
      clearInterval(waiting);
      send(reply);
    }, 20);
    return;
  }
  if (process.env.FAKE_MCP_SIGN_IN && request.method === "mcpServerStatus/list") {
    send({ id: request.id, result: { data: [], nextCursor: null } });
    return;
  }
  // Its own page takes the browser back, then the sign-in is reported done.
  if (process.env.FAKE_MCP_SIGN_IN && request.method === "mcpServer/oauth/login") {
    const page = NodeHttp.createServer((_, response) => {
      response.end();
      page.close();
      const params = { name: request.params.name, success: true };
      send({ method: "mcpServer/oauthLogin/completed", params });
    });
    page.listen(0, "127.0.0.1", () => {
      const callback = `http://127.0.0.1:${page.address().port}/callback`;
      const query = new URLSearchParams({ redirect_uri: callback, state: "abc" });
      send({ id: request.id, result: { authorizationUrl: `https://auth.test/a?${query}` } });
    });
    return;
  }
  send({ id: request.id, result: own(results.get(request.method) ?? {}) });
  // A test that needs a turn still under way asks for it in the prompt.
  const held = JSON.stringify(request.params ?? null).includes("keep this turn open");
  // The agent process ends on its own while the turn is held.
  if (held && JSON.stringify(request.params ?? null).includes("then exit")) {
    setTimeout(() => process.exit(1), 25_000);
  }
  // Codex reports the end of a turn it was told to stop. A test that needs
  // that asks for a turn open "until stopped".
  if (held && JSON.stringify(request.params ?? null).includes("until stopped")) {
    const completed = after.get("turn/start").find((frame) => frame.method === "turn/completed");
    const end = own(completed);
    end.params.turn.status = "interrupted";
    stoppable.set(thread, end);
  }
  if (request.method === "turn/interrupt" && stoppable.has(thread)) {
    const end = stoppable.get(thread);
    stoppable.delete(thread);
    setTimeout(() => send(end), 40);
  }
  const frames = (after.get(request.method) ?? []).filter(
    (frame) => !(held && frame.method === "turn/completed"),
  );
  // A test of the resume at a limit's reset names how soon this one resets.
  const resets = process.env.FAKE_LIMIT_RESETS_IN;
  if (resets && JSON.stringify(request.params ?? null).includes("run into the limit")) {
    const resetsAt = Math.ceil(Date.now() / 1000) + Number(resets);
    const rateLimits = { limitId: "codex", primary: { usedPercent: 100, resetsAt } };
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    const end = own(frames[completed]);
    end.params.turn = {
      ...end.params.turn,
      status: "failed",
      error: { message: "Usage limit reached", codexErrorInfo: "usageLimitExceeded" },
    };
    send({ method: "account/rateLimits/updated", params: { rateLimits } });
    setTimeout(() => send(end), 40);
    return;
  }
  // And one that needs a turn to end after it has had time to make its calls.
  const late = JSON.stringify(request.params ?? null).includes("finish this turn later");
  // A comparison of chat rows asks for one item of every kind, or for tools
  // that are still running when the turn fails.
  const asked = JSON.stringify(request.params ?? null);
  const every = asked.includes("use every tool");
  const unfinished = asked.includes("leave the tools running");
  if (request.method === "turn/start" && (every || unfinished)) {
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    const [end] = frames.splice(completed, 1);
    const items = toolFrames(`${thread}-turn-${turns}`, unfinished);
    if (unfinished) {
      end.params.turn = { ...end.params.turn, status: "failed", error: { message: "made up" } };
    }
    frames.push(...items, end);
  }
  // Hooks that warn while the turn runs, and one that ends it.
  if (request.method === "turn/start" && asked.includes("run the hooks")) {
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    frames.splice(completed, 0, ...hookFrames(`${thread}-turn-${turns}`));
  }
  // Questions in a message Codex sends while it goes on working.
  if (request.method === "turn/start" && asked.includes("ask in a message")) {
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    const turnId = `${thread}-turn-${turns}`;
    const item = {
      type: "agentMessage",
      id: `question-${thread}-${turns}`,
      text: "Which way?",
      delivery: "async",
      questions: [{ title: "Which way?", options: ["Left", "Right"] }, { title: "How far?" }],
    };
    frames.splice(completed, 0, {
      method: "item/completed",
      params: { threadId: thread, turnId, item, completedAtMs: 1_800_000_000_000 },
    });
  }
  // A comparison of wakes asks for work that ends after its turn does.
  const command = asked.includes("leave a command running");
  const helper = asked.includes("leave a helper working");
  // One command goes on and one process is gone without a word.
  if (request.method === "turn/start" && asked.includes("lose a command")) {
    const turnId = `${thread}-turn-${turns}`;
    const [started] = lateCommand(turnId).before;
    const lost = (kind, processId) => ({
      ...started,
      params: {
        ...started.params,
        item: { ...started.params.item, id: `${kind}-${thread}-${turns}`, processId },
      },
    });
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    frames.splice(completed, 0, lost("gone", "43"), lost("alive", "42"));
  }
  if (request.method === "turn/start" && (command || helper)) {
    const turnId = `${thread}-turn-${turns}`;
    const { before, after: later } = command ? lateCommand(turnId) : lateHelper(turnId);
    const completed = frames.findIndex((frame) => frame.method === "turn/completed");
    frames.splice(completed, 0, ...before);
    for (const [index, frame] of later.entries()) {
      setTimeout(() => send(frame), 3_000 + 40 * index);
    }
  }
  for (const [index, frame] of frames.entries()) {
    const sent = own(frame);
    const wait = late && frame.method === "turn/completed" ? 8_000 : 0;
    setTimeout(() => send(sent), 40 * (index + 1) + wait);
  }
  // A test that needs Codex to ask before it runs one of Ocean's tools.
  if (JSON.stringify(request.params ?? null).includes("ask to run a tool")) {
    const approval = {
      id: 2,
      method: "mcpServer/elicitation/request",
      params: {
        serverName: "ocean",
        threadId: thread,
        turnId: `${thread}-turn-${turns}`,
        mode: "form",
        message: "Allow ocean to run send_to_user?",
        requestedSchema: { type: "object", properties: {} },
        _meta: {
          codex_approval_kind: "mcp_tool_call",
          tool_name: "send_to_user",
          persist: ["session", "always"],
        },
      },
    };
    setTimeout(() => send(approval), 40 * (frames.length + 1));
  }
  // A test whose tool asks its caller has Codex pass the question on, once the
  // test says what it was.
  if (JSON.stringify(request.params ?? null).includes("ask when told")) {
    const asked = `${process.env.FAKE_AGENT_LOG}.ask`;
    const [at, turn] = [thread, turns];
    let count = 0;
    setInterval(() => {
      if (!NodeFS.existsSync(asked)) return;
      const message = NodeFS.readFileSync(asked, "utf8");
      NodeFS.unlinkSync(asked);
      count += 1;
      send({
        id: 9100 + count,
        method: "mcpServer/elicitation/request",
        params: {
          serverName: "ocean",
          threadId: at,
          turnId: `${at}-turn-${turn}`,
          mode: "form",
          message,
          requestedSchema: { type: "object", properties: {} },
        },
      });
    }, 100).unref();
  }
  // A test that needs a question waiting for an answer asks for one too.
  if (JSON.stringify(request.params ?? null).includes("ask a question")) {
    const question = {
      id: 1,
      method: "item/tool/requestUserInput",
      params: {
        threadId: thread,
        turnId: `${thread}-turn-${turns}`,
        itemId: "call_question",
        questions: [
          {
            id: "choice",
            header: "Fixture",
            question: "Which one?",
            isOther: true,
            isSecret: false,
            options: [{ label: "One", description: "The first." }],
          },
        ],
        isBlocking: true,
        autoResolutionMs: null,
      },
    };
    setTimeout(() => send(question), 40 * (frames.length + 1));
  }
});
