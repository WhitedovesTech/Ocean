#!/usr/bin/env node
// Stands in for `agy acp`, which speaks ACP version 1 shapes on plain JSON
// lines (`apps/server/scripts/acp-mock-agent.ts` speaks version 2, which agy
// does not). Each word in square brackets in a prompt picks what the turn does.
// Every line it reads is appended to FAKE_AGY_LOG.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-timers -- Standalone fake program.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeReadline from "node:readline";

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
  if (text.includes("[permission]")) {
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
        availableCommands: [{ name: "plan", description: "Plan a task", input: { hint: "task" } }],
      });
      return { sessionId: id, ...setup() };
    }
    case "session/resume":
    case "session/load":
      return setup();
    case "session/set_config_option":
      if (params.configId === "model") model = String(params.value);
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
    (error: Error) => write({ id: message.id, error: { code: -32601, message: error.message } }),
  );
});
// Exits with its parent, so no run leaves one behind.
lines.on("close", () => process.exit(0));
