#!/usr/bin/env node
// Stands in for `agy acp`, which speaks ACP version 1 shapes on plain JSON
// lines (`apps/server/scripts/acp-mock-agent.ts` speaks version 2, which agy
// does not). Each word in square brackets in a prompt picks what the turn does.
// Every line it reads is appended to FAKE_AGY_LOG.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-timers -- Standalone fake program.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeSqlite from "node:sqlite";
import * as NodeURL from "node:url";

import * as DateTime from "effect/DateTime";

type Json = Record<string, unknown>;

const argv = process.argv.slice(2);
const version = process.env.FAKE_AGY_VERSION ?? "1.5.30";
if (argv[0] === "--version") {
  console.log(version);
  process.exit(0);
}
if (argv.includes("--help")) {
  console.log("agy acp");
  process.exit(0);
}

const log = process.env.FAKE_AGY_LOG;
const slowMs = Number(process.env.FAKE_AGY_SLOW_MS ?? "0");

const write = (message: Json) =>
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

let promptNumber = 0;
let model = "gemini-test-low";
let nextRequestId = 0;
let level = "high";
const replies = new Map<number, (result: Json) => void>();
const cancels = new Map<string, () => void>();
/** A turn waiting for a message sent while it runs. */
const steers = new Map<string, { text: (text: string | null) => void; answered: Promise<void> }>();

const configOptions = () => [
  {
    id: "model",
    name: "Model",
    category: "model",
    type: "select",
    currentValue: model,
    options: [
      { value: "gemini-test-low", name: "Gemini Test Low" },
      { value: "gemini-test-high", name: "Gemini Test High" },
    ],
  },
  ...(process.env.FAKE_AGY_THINKING
    ? [
        {
          id: "thought_level",
          name: "Thinking",
          category: "thought_level",
          type: "select",
          currentValue: level,
          options: [
            { value: "low", name: "Low" },
            { value: "high", name: "High" },
          ],
        },
      ]
    : []),
];
const setup = () => ({
  modes: {
    currentModeId: "default",
    availableModes: [
      { id: "default", name: "Default" },
      { id: "auto_edit", name: "Auto edit" },
      { id: "yolo", name: "YOLO" },
    ],
  },
  configOptions: configOptions(),
});

const update = (sessionId: string, value: Json) =>
  write({ method: "session/update", params: { sessionId, update: value } });
const say = (sessionId: string, text: string, reply = "") =>
  update(sessionId, {
    sessionUpdate: "agent_message_chunk",
    messageId: `agy-message-${promptNumber}${reply}`,
    content: { type: "text", text },
  });
const request = (method: string, params: Json) =>
  new Promise<Json>((resolve) => {
    nextRequestId += 1;
    replies.set(nextRequestId, resolve);
    write({ id: nextRequestId, method, params });
  });

/** A command the turn runs, so Stop and approvals have something to act on. */
const command = (sessionId: string, status: string, extra: Json = {}) =>
  update(sessionId, {
    sessionUpdate: status === "pending" ? "tool_call" : "tool_call_update",
    toolCallId: `agy-tool-${promptNumber}`,
    title: "Run command",
    kind: "execute",
    status,
    rawInput: { CommandLine: "echo made-up" },
    ...extra,
  });

// The protobuf fields of `agy`'s session steps, as Node's test kit writes them.
const varint = (value: number): number[] =>
  value >= 0x80 ? [(value & 0x7f) | 0x80, ...varint(Math.floor(value / 0x80))] : [value];
const field = (number: number, value: string | number[]): number[] => {
  const bytes = typeof value === "string" ? [...new TextEncoder().encode(value)] : value;
  return [...varint(number * 8 + 2), ...varint(bytes.length), ...bytes];
};

const LAUNCH = { Role: "Readme Reader", Prompt: "Read README.md and report the marker" };

/**
 * A subagent of `agy` 1.5: it outlives the call that launched it and the prompt, and its
 * records say when it is done. It reports 4s after the prompt ended.
 */
function detachedSubagent(sessionId: string): () => void {
  const data = NodePath.join(argv[argv.indexOf("--gemini-dir") + 1]!, "antigravity-acp");
  const child = NodeCrypto.randomUUID();
  const generated = (conversation: string, ...parts: string[]) => {
    const folder = NodePath.join(data, "brain", conversation, ".system_generated", ...parts);
    NodeFS.mkdirSync(folder, { recursive: true });
    return folder;
  };
  const write = (folder: string, name: string, value: Json) =>
    NodeFS.writeFileSync(NodePath.join(folder, name), JSON.stringify(value));
  const logs = generated(child, "logs");
  const transcript = (steps: Json[]) =>
    NodeFS.writeFileSync(
      NodePath.join(logs, "transcript.jsonl"),
      steps.map((step) => `${JSON.stringify(step)}\n`).join(""),
    );
  const opening = { step_index: 0, type: "SYSTEM_MESSAGE", content: LAUNCH.Prompt };
  transcript([opening]);
  write(generated(sessionId, "subagents"), `${child}.json`, {
    conversationId: child,
    state: "SUBAGENT_STATE_ALIVE",
  });
  write(generated(child, "messages"), "launch.json", {
    sender: sessionId,
    timestamp: DateTime.formatIso(DateTime.nowUnsafe()),
    content: LAUNCH.Prompt,
    sourceMetadata: {
      tool: {
        conversationId: sessionId,
        toolCall: {
          id: "call-detached",
          name: "invoke_subagent",
          argumentsJson: JSON.stringify({ Subagents: [LAUNCH] }),
        },
      },
    },
  });
  return () => {
    transcript([
      opening,
      { step_index: 1, type: "PLANNER_RESPONSE", status: "DONE", content: "marker 4242 found" },
    ]);
    write(generated(sessionId, "messages"), "report.json", {
      sender: child,
      timestamp: DateTime.formatIso(DateTime.nowUnsafe()),
      content: "marker 4242 found",
    });
  };
}

/** The finished planner step `agy` records for a reply that asks for no tool. */
function finalReplyStep(sessionId: string): void {
  const folder = NodePath.join(
    argv[argv.indexOf("--gemini-dir") + 1]!,
    "antigravity-acp",
    "conversations",
  );
  NodeFS.mkdirSync(folder, { recursive: true });
  const database = new NodeSqlite.DatabaseSync(NodePath.join(folder, `${sessionId}.db`));
  database.exec(
    "CREATE TABLE IF NOT EXISTS steps (idx integer PRIMARY KEY, step_type integer NOT NULL DEFAULT 0, status integer, step_format integer NOT NULL DEFAULT 0, step_payload blob)",
  );
  database
    .prepare("INSERT INTO steps (idx, step_type, status, step_payload) VALUES (0, 15, 3, ?)")
    .run(Uint8Array.from(field(20, field(1, "all done"))));
  database.close();
}

/** What `agy` keeps on disk about one subagent: the parent's step and the child's transcript. */
function subagentFiles(sessionId: string): (lines: number) => void {
  const profile = argv[argv.indexOf("--gemini-dir") + 1]!;
  const data = NodePath.join(profile, "antigravity-acp");
  const child = NodeCrypto.randomUUID();
  const logs = NodePath.join(data, "brain", child, ".system_generated", "logs");
  NodeFS.mkdirSync(logs, { recursive: true });
  NodeFS.mkdirSync(NodePath.join(data, "conversations"), { recursive: true });
  const transcript = NodePath.join(logs, "transcript.jsonl");
  const steps: Json[] = [
    {
      step_index: 0,
      type: "SYSTEM_MESSAGE",
      status: "DONE",
      content: `<USER_REQUEST>\n${LAUNCH.Prompt}\n</USER_REQUEST>`,
    },
    {
      step_index: 1,
      type: "PLANNER_RESPONSE",
      status: "DONE",
      model: "gemini-test-low",
      thinking: "I should read the file.",
      tool_calls: [{ name: "view_file", args: { AbsolutePath: '"/project/README.md"' } }],
    },
    { step_index: 2, type: "VIEW_FILE", status: "DONE", content: "2: the marker is 4242" },
    {
      step_index: 3,
      type: "PLANNER_RESPONSE",
      status: "DONE",
      model: "gemini-test-low",
      tool_calls: [{ name: "run_command", args: { CommandLine: '"echo 4242"' } }],
    },
    { step_index: 4, type: "RUN_COMMAND", status: "DONE", content: "4242" },
    {
      step_index: 5,
      type: "PLANNER_RESPONSE",
      status: "DONE",
      tool_calls: [
        {
          name: "replace_file_content",
          args: {
            TargetFile: '"/project/notes.md"',
            TargetContent: JSON.stringify("marker: unknown\n"),
            ReplacementContent: JSON.stringify("marker: 4242\n"),
          },
        },
        { name: "grep_search", args: { SearchPath: '"/project"', Query: '"marker"' } },
        { name: "search_web", args: { query: '"marker meaning"' } },
      ],
    },
    { step_index: 6, type: "CODE_ACTION", status: "DONE", content: "Edited notes.md" },
    { step_index: 7, type: "GREP_SEARCH", status: "ERROR", error: "no matches" },
    {
      step_index: 8,
      type: "SEARCH_WEB",
      status: "DONE",
      content: "Created At: today\nSee https://example.com/marker.",
    },
    { step_index: 9, type: "ERROR_MESSAGE", status: "DONE", error: "the model stumbled" },
    { step_index: 10, type: "PLANNER_RESPONSE", status: "DONE", content: "marker 4242 found" },
  ];
  const call = field(4, [...field(1, "call-a"), ...field(2, "invoke_subagent")]);
  const planner = field(20, field(7, [...field(1, "call-a"), ...field(2, "invoke_subagent")]));
  const invoke = [
    ...field(5, call),
    ...field(143, [
      ...field(9, [...field(2, LAUNCH.Role), ...field(3, LAUNCH.Prompt)]),
      ...field(10, [...field(1, child), ...field(2, NodeURL.pathToFileURL(transcript).href)]),
    ]),
  ];
  const database = new NodeSqlite.DatabaseSync(
    NodePath.join(data, "conversations", `${sessionId}.db`),
  );
  database.exec(
    "CREATE TABLE IF NOT EXISTS steps (idx integer PRIMARY KEY, step_type integer NOT NULL DEFAULT 0, step_format integer NOT NULL DEFAULT 0, step_payload blob)",
  );
  const insert = database.prepare(
    "INSERT INTO steps (idx, step_type, step_payload) VALUES (?, ?, ?)",
  );
  insert.run(1, 15, Uint8Array.from(planner));
  insert.run(2, 127, Uint8Array.from(invoke));
  database.close();
  return (lines) =>
    NodeFS.writeFileSync(
      transcript,
      `${steps
        .slice(0, lines)
        .map((step) => JSON.stringify(step))
        .join("\n")}\n`,
    );
}

async function prompt(sessionId: string, text: string): Promise<string> {
  const running = steers.get(sessionId);
  if (running) {
    steers.delete(sessionId);
    running.text(text);
    // `agy` answers the steer in a reply of its own, then ends both prompts.
    await running.answered;
    return "end_turn";
  }
  promptNumber += 1;
  if (text.includes("[steer]")) {
    command(sessionId, "pending");
    command(sessionId, "in_progress");
    let done = () => {};
    const answered = new Promise<void>((resolve) => (done = resolve));
    const steered = await new Promise<string | null>((resolve) => {
      steers.set(sessionId, { text: resolve, answered });
      cancels.set(sessionId, () => resolve(null));
    });
    if (steered === null) {
      steers.delete(sessionId);
      return "cancelled";
    }
    command(sessionId, "completed");
    say(sessionId, "the first answer");
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    say(sessionId, `then: ${steered.trim()}`, "-steered");
    update(sessionId, { sessionUpdate: "usage_update", used: 200, size: 200_000 });
    done();
    return "end_turn";
  }
  if (text.includes("[refuse]")) {
    throw Object.assign(new Error("The model is overloaded."), { code: -32603 });
  }
  if (text.includes("[crash]")) process.exit(1);
  if (text.includes("[full-disk]")) {
    // `agy` writes why it aborts to the log it was given.
    const logFile = argv[argv.indexOf("--log-file") + 1];
    if (argv.includes("--log-file") && logFile) {
      NodeFS.mkdirSync(NodePath.dirname(logFile), { recursive: true });
      NodeFS.appendFileSync(
        logFile,
        "E0101 00:00:00.000000 1 storage.go:1] write: no space left on device\n",
      );
    }
    process.exit(2);
  }
  if (text.includes("[unsettled]")) {
    // The model has answered, but the prompt is never answered.
    say(sessionId, "all done");
    finalReplyStep(sessionId);
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    return new Promise<string>(() => {});
  }
  if (text.includes("[detached]")) {
    const report = detachedSubagent(sessionId);
    const launch = (status: string) =>
      update(sessionId, {
        sessionUpdate: status === "pending" ? "tool_call" : "tool_call_update",
        toolCallId: "call-detached",
        title: "Run invoke_subagent",
        kind: "other",
        status,
        rawInput: { Subagents: [LAUNCH] },
      });
    launch("pending");
    launch("in_progress");
    launch("completed");
    say(sessionId, "started it");
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    setTimeout(() => {
      report();
      // The report wakes the parent, which answers with no prompt open.
      setTimeout(() => {
        say(sessionId, "the subagent reported back", "-woken");
        update(sessionId, { sessionUpdate: "usage_update", used: 200, size: 200_000 });
      }, 500);
    }, 4_000);
    return "end_turn";
  }
  if (text.includes("[subagent]")) {
    const transcribe = subagentFiles(sessionId);
    transcribe(3);
    const launch = (status: string, extra: Json = {}) =>
      update(sessionId, {
        sessionUpdate: status === "pending" ? "tool_call" : "tool_call_update",
        toolCallId: `${sessionId}:1`,
        title: "Run invoke_subagent",
        kind: "other",
        status,
        rawInput: { Subagents: [LAUNCH] },
        ...extra,
      });
    launch("pending");
    launch("in_progress");
    // Long enough for the transcript to be read while the subagent runs.
    await sleep(2_500);
    // The closing reply reaches the transcript after the turn has ended.
    transcribe(10);
    setTimeout(() => transcribe(11), 1_200);
    launch("completed", {
      content: [{ type: "content", content: { type: "text", text: "Subagent finished." } }],
    });
    say(sessionId, "the subagent found the marker");
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    return "end_turn";
  }
  if (text.includes("[wake-ask]")) {
    say(sessionId, "started it");
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    // Asks to run something with no prompt open.
    setTimeout(async () => {
      command(sessionId, "pending");
      const reply = await request("session/request_permission", {
        sessionId,
        toolCall: {
          toolCallId: `agy-tool-${promptNumber}`,
          title: "Run command",
          kind: "execute",
          status: "pending",
          rawInput: { CommandLine: "echo made-up" },
        },
        options: [
          { optionId: "allow-once", name: "Allow once", kind: "allow_once" },
          { optionId: "reject-once", name: "Reject", kind: "reject_once" },
        ],
      });
      const outcome = reply.outcome as { outcome?: string; optionId?: string } | undefined;
      command(sessionId, outcome?.optionId === "allow-once" ? "completed" : "failed");
      say(sessionId, `answered ${outcome?.optionId ?? outcome?.outcome}`, "-later");
      update(sessionId, { sessionUpdate: "usage_update", used: 200, size: 200_000 });
    }, 2_000);
    return "end_turn";
  }
  if (text.includes("[background]") || text.includes("[timer]")) {
    const background = text.includes("[background]");
    if (background) {
      command(sessionId, "pending");
      command(sessionId, "in_progress");
    }
    say(sessionId, "started it");
    update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
    // What `agy` does when the work ends, with no prompt open.
    setTimeout(() => {
      if (background) command(sessionId, "completed");
      say(sessionId, "the job finished", "-later");
      update(sessionId, { sessionUpdate: "usage_update", used: 200, size: 200_000 });
    }, 2_000);
    return "end_turn";
  }
  if (text.includes("[hang]")) {
    command(sessionId, "pending");
    command(sessionId, "in_progress");
    await new Promise<void>((resolve) => cancels.set(sessionId, resolve));
    command(sessionId, "failed", {
      content: [{ type: "content", content: { type: "text", text: "Cancelled." } }],
    });
    return "cancelled";
  }
  if (text.includes("[cards]")) {
    // What the approval card shows for calls that name their target in different places.
    const asks: Json[] = [
      { title: "Edit file", kind: "edit", rawInput: { TargetFile: "/project/a.md" } },
      { title: "Edit b.md?", kind: "edit", locations: [{ path: "/project/b.md" }] },
      { title: "Read file", kind: "read", rawInput: { AbsolutePath: "/project/c.md" } },
      { title: "Run client_view_file?", kind: "read", locations: [{ path: "/project/d.md" }] },
      { title: "Run search_web?", kind: "fetch", rawInput: { query: "marker" } },
      { title: "Run manage_task", kind: "other", rawInput: {} },
      { title: "Run command", kind: "execute", rawInput: { command_line: "echo two\r" } },
      { title: "Delete old.md", kind: "delete" },
    ];
    for (const [index, toolCall] of asks.entries()) {
      await request("session/request_permission", {
        sessionId,
        toolCall: { toolCallId: `card-${index}`, status: "pending", ...toolCall },
        options: [{ optionId: "allow-once", name: "Allow once", kind: "allow_once" }],
      });
    }
    say(sessionId, "asked");
  } else if (text.includes("[permission]")) {
    command(sessionId, "pending");
    const reply = await request("session/request_permission", {
      sessionId,
      toolCall: {
        toolCallId: `agy-tool-${promptNumber}`,
        title: "Run command",
        kind: "execute",
        status: "pending",
        rawInput: { CommandLine: "echo made-up" },
      },
      options: [
        { optionId: "allow-once", name: "Allow once", kind: "allow_once" },
        { optionId: "allow-always", name: "Allow always", kind: "allow_always" },
        { optionId: "reject-once", name: "Reject", kind: "reject_once" },
      ],
    });
    const outcome = reply.outcome as { outcome?: string; optionId?: string } | undefined;
    const allowed = outcome?.outcome === "selected" && outcome.optionId?.startsWith("allow");
    command(sessionId, allowed ? "completed" : "failed");
    say(sessionId, allowed ? "it ran" : "it did not run");
  } else if (text.includes("[repair]")) {
    // `agy` fails every open call with the next step error, even a read Ocean served.
    for (const [toolCallId, name] of [
      ["read-served", "read-me.txt"],
      ["read-missing", "not-there.txt"],
    ] as const) {
      const path = NodePath.join(process.cwd(), name);
      update(sessionId, {
        sessionUpdate: "tool_call",
        toolCallId,
        title: "Running client_view_file",
        kind: "read",
        status: "in_progress",
        locations: [{ path }],
      });
      await request("fs/read_text_file", { sessionId, path }).catch(() => undefined);
      update(sessionId, {
        sessionUpdate: "tool_call_update",
        toolCallId,
        status: "failed",
        rawOutput: { error: "step failed" },
      });
    }
    // Searches, a web search, a fetch and an image read, as their rows are drawn.
    const text = (value: string) => [{ type: "content", content: { type: "text", text: value } }];
    const call = (toolCallId: string, fields: Json) =>
      update(sessionId, {
        sessionUpdate: "tool_call",
        toolCallId,
        status: "completed",
        ...fields,
      });
    call("grep", {
      title: "Running grep_search",
      kind: "search",
      rawInput: { pattern: "line", path: process.cwd() },
      content: text("Found 1 match\nread-me.txt:1:a line\n(results are capped)"),
    });
    call("grep-file", {
      title: "Running grep_search",
      kind: "search",
      locations: [{ path: NodePath.join(process.cwd(), "read-me.txt") }],
      content: text("1:a line"),
    });
    call("grep-prose", {
      title: "Running grep_search",
      kind: "search",
      rawInput: { query: "nothing here", include: "*.ts" },
      content: text("the search found nothing worth a row"),
    });
    call("web", {
      title: "Running search_web",
      kind: "search",
      rawInput: { query: "ocean" },
      content: text("see https://example.com/a(b)). and https://example.com/c."),
    });
    call("fetch", {
      title: "Fetching a page",
      kind: "fetch",
      rawInput: { url: "https://example.com/page" },
      content: text("a page"),
    });
    call("picture", {
      title: "Viewing a picture",
      kind: "read",
      locations: [{ path: NodePath.join(process.cwd(), "shot.png") }],
    });
    // No exit code, and output that says it failed.
    call("missing-command", {
      title: "Running run_command",
      kind: "execute",
      rawInput: { command: "no-such-tool" },
      content: text("bash: no-such-tool: command not found"),
    });
    say(sessionId, "looked");
  } else if (text.includes("[read]")) {
    // Reads the second line of the attached notes through the client.
    const path = /"notes\.txt" is saved at: (.*?)\]/.exec(text)?.[1];
    const read = await request("fs/read_text_file", { sessionId, path, line: 2, limit: 1 });
    say(sessionId, `read ${JSON.stringify(read.content)}`);
  } else if (text.includes("Return only the requested JSON object.")) {
    // Ocean asks for a title; prose around the object is allowed.
    say(sessionId, 'Here it is: {"title":"Made-up title","needsRefinement":false}');
  } else {
    if (text.includes("[slow]")) await sleep(slowMs);
    say(sessionId, "hello from agy");
  }
  update(sessionId, { sessionUpdate: "usage_update", used: 100, size: 200_000 });
  return "end_turn";
}

async function handle(method: string, params: Json): Promise<Json> {
  const sessionId = String(params.sessionId ?? "");
  switch (method) {
    case "initialize":
      return {
        protocolVersion: 2,
        agentInfo: { name: "antigravity-acp", title: "Google Antigravity", version },
        agentCapabilities: {
          loadSession: true,
          promptCapabilities: { image: true, audio: true, embeddedContext: true },
          sessionCapabilities: { resume: {}, close: {} },
          ...(process.env.FAKE_AGY_MCP_HTTP === "1" ? { mcpCapabilities: { http: true } } : {}),
          _meta: { antigravity: { systemPrompt: { append: true } } },
        },
        authMethods: [{ id: "oauth-personal", name: "Log in with Google" }],
      };
    case "authenticate":
      return {};
    case "session/new": {
      // `agy` names its sessions with version 4 UUIDs.
      const id = NodeCrypto.randomUUID();
      update(id, {
        sessionUpdate: "available_commands_update",
        availableCommands: [
          { name: "plan", description: "Plan a task", input: { hint: "task" } },
          ...(process.env.FAKE_AGY_COMPACT ? [{ name: "compact", description: "Compact" }] : []),
        ],
      });
      return { sessionId: id, ...setup() };
    }
    case "session/resume":
    case "session/load":
      return setup();
    case "session/set_config_option":
      if (params.configId === "model") model = String(params.value);
      // The level belongs to the session, and stays when only the model changes.
      if (params.configId === "thought_level") level = String(params.value);
      return { configOptions: configOptions() };
    case "session/set_mode":
    case "session/close":
      return {};
    case "session/prompt": {
      const blocks = (params.prompt ?? []) as Array<{ type: string; text?: string }>;
      const text = blocks.find((block) => block.type === "text")?.text ?? "";
      const stopReason = await prompt(sessionId, text);
      return {
        stopReason,
        usage: {
          totalTokens: 190,
          inputTokens: 100,
          outputTokens: 40,
          thoughtTokens: 30,
          cachedReadTokens: 20,
        },
      };
    }
    default:
      throw new Error(`Method not found: ${method}`);
  }
}

/**
 * A profile with an MCP server of its own, and the language server that says when
 * it has loaded: on the third time it is asked.
 */
async function serveProfileMcp(): Promise<void> {
  const data = argv[argv.indexOf("--gemini-dir") + 1]!;
  const config = NodePath.join(data, "config");
  NodeFS.mkdirSync(config, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(config, "mcp_config.json"),
    JSON.stringify({ mcpServers: { mine: { command: "mine" }, off: { disabled: true } } }),
  );
  let asked = 0;
  const server = NodeHttp.createServer((_request, response) => {
    asked += 1;
    const status = asked < 3 ? "MCP_SERVER_STATUS_PENDING" : "MCP_SERVER_STATUS_READY";
    if (asked === 3 && log) NodeFS.appendFileSync(log, '{"method":"mine has loaded"}\n');
    response.setHeader("content-type", "application/json");
    response.end(JSON.stringify({ states: [{ spec: { serverName: "mine" }, status }] }));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  server.unref();
  const logFile = argv[argv.indexOf("--log-file") + 1]!;
  NodeFS.mkdirSync(NodePath.dirname(logFile), { recursive: true });
  const port = (server.address() as { port: number }).port;
  NodeFS.appendFileSync(
    logFile,
    `I0101 00:00:00.000000 1 server.go:10] Language server listening on random port at ${port} for HTTP\n`,
  );
}

if (process.env.FAKE_AGY_PROFILE_MCP && argv.includes("--log-file")) await serveProfileMcp();

if (argv.includes("--gemini-dir")) {
  const data = NodePath.join(argv[argv.indexOf("--gemini-dir") + 1]!, "antigravity-acp");
  NodeFS.mkdirSync(NodePath.join(data, "conversations"), { recursive: true });
}

const lines = NodeReadline.createInterface({ input: process.stdin, crlfDelay: Infinity });
lines.on("line", (line) => {
  if (!line.trim()) return;
  if (log) NodeFS.appendFileSync(log, `${line}\n`);
  const message = JSON.parse(line) as {
    id?: number;
    method?: string;
    params?: Json;
    result?: Json;
  };
  if (message.method === undefined) {
    replies.get(message.id!)?.(message.result ?? {});
    return;
  }
  if (message.method === "session/cancel") {
    cancels.get(String(message.params?.sessionId))?.();
    return;
  }
  if (message.id === undefined) return;
  handle(message.method, message.params ?? {}).then(
    (result) => write({ id: message.id, result }),
    (error: Error & { code?: number }) =>
      write({ id: message.id, error: { code: error.code ?? -32601, message: error.message } }),
  );
});
// Exits with its parent, so no run leaves one behind.
lines.on("close", () => process.exit(0));
