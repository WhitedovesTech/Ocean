// A stand-in for Claude Code's streaming mode: answers every message with a
// short reply, and records how it was started and each control request. A
// message that says "background" leaves a task running. No account or network.
//
//   FAKE_AGENT_LOG=<file> node fake-claude.mjs <claude's own arguments>
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";

const argv = process.argv.slice(2);
if (argv.includes("--version")) {
  process.stdout.write("2.1.355 (Claude Code)\n");
  process.exit(0);
}
if (!argv.includes("stream-json")) process.exit(1);

/** The value of a flag, written as `--flag=value` or as two arguments. */
const after = (flag) =>
  argv.find((arg) => arg.startsWith(`${flag}=`))?.slice(flag.length + 1) ??
  (argv.includes(flag) ? argv[argv.indexOf(flag) + 1] : undefined);
let session = after("--session-id") ?? after("--resume") ?? "11111111-1111-4111-8111-111111111111";
const log = process.env.FAKE_AGENT_LOG;
const write = (entry) => log && NodeFS.appendFileSync(log, `${JSON.stringify(entry)}\n`);
const send = (frame) =>
  process.stdout.write(`${JSON.stringify({ ...frame, session_id: session })}\n`);
/** A process nobody talks to, such as a capability check, is not recorded. */
let held = [];
let replies = 0;
/** A message that says "hold on" leaves its turn running until the next one. */
let waiting = false;

/** The transcript Claude Code leaves, without which a conversation cannot be resumed. */
const remember = (message) => {
  const home = process.env.CLAUDE_CONFIG_DIR ?? NodePath.join(NodeOS.homedir(), ".claude");
  const folder = NodePath.join(home, "projects", process.cwd().replaceAll(/[^a-zA-Z0-9]/g, "-"));
  NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.appendFileSync(
    NodePath.join(folder, `${session}.jsonl`),
    `${JSON.stringify({
      type: "user",
      message,
      uuid: `${process.pid}-${replies}`,
      parentUuid: null,
      sessionId: session,
      cwd: process.cwd(),
      timestamp: new Date().toISOString(),
    })}\n`,
  );
};

NodeReadline.createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (frame.type === "control_request") {
    const { subtype, ...request } = frame.request;
    if (subtype !== "initialize") {
      if (held) held.push({ control: subtype, ...request });
      else write({ control: subtype, ...request });
    }
    send({
      type: "control_response",
      response: {
        subtype: "success",
        request_id: frame.request_id,
        response: {
          added: [],
          removed: [],
          errors: {},
          commands: [],
          agents: [],
          models: [],
          account: {},
          output_style: "default",
          available_output_styles: ["default"],
        },
      },
    });
    return;
  }
  if (frame.type !== "user") return;
  if (held) {
    write({ spawn: argv });
    held.forEach(write);
    held = undefined;
  }
  replies += 1;
  const text = JSON.stringify(frame.message.content);
  const id = (kind) => `${kind}-${process.pid}-${replies}`;
  // `/clear` starts another conversation, under an id of its own.
  if (text.includes("/clear")) {
    send({ type: "conversation_reset", uuid: id("reset") });
    session = "99999999-9999-4999-8999-999999999999";
  }
  remember(frame.message);
  send({
    type: "system",
    subtype: "init",
    cwd: process.cwd(),
    tools: [],
    mcp_servers: [],
    model: after("--model") ?? "claude-sonnet-4-6",
    permissionMode: after("--permission-mode") ?? "default",
    slash_commands: [],
    agents: [],
    apiKeySource: "none",
    claude_code_version: "2.1.355",
    uuid: id("init"),
  });
  if (text.includes("background")) {
    const task = { task_id: "bg1", task_type: "local_bash", description: "a long job" };
    send({ type: "system", subtype: "task_started", ...task, uuid: id("task") });
    send({ type: "system", subtype: "background_tasks_changed", tasks: [task], uuid: id("tasks") });
  }
  send({
    type: "assistant",
    message: {
      model: "claude-sonnet-4-6",
      id: id("msg"),
      type: "message",
      role: "assistant",
      content: [{ type: "text", text: "made-up reply" }],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 1, output_tokens: 1 },
    },
    parent_tool_use_id: null,
    uuid: id("assistant"),
  });
  // What a comparison of notices and failed turns asks for.
  if (text.includes("warn me")) {
    const note = { type: "system", subtype: "informational" };
    send({ ...note, level: "warning", content: "A hook blocked the turn", uuid: id("warning") });
    send({ ...note, level: "notice", content: "Stop says: done", uuid: id("passive") });
    send({ ...note, level: "info", content: "only for the log", uuid: id("info") });
  }
  // Claude Code switches to another model by itself.
  if (text.includes("refused by the model")) {
    send({
      type: "system",
      subtype: "model_refusal_fallback",
      original_model: "claude-sonnet-4-6",
      fallback_model: "claude-opus-4-6",
      content: "Switched to another model",
      uuid: id("fallback"),
    });
  }
  // A plan's limit, said before the reply that it stops.
  if (text.includes("hit the")) {
    const window = (rateLimitType, status, resetsAt) =>
      send({
        type: "rate_limit_event",
        rate_limit_info: { status, rateLimitType, resetsAt },
        uuid: id(`limit-${rateLimitType}`),
      });
    window("five_hour", "rejected", 4_000_000_000);
    if (text.includes("weekly")) window("seven_day_opus", "rejected", 4_100_000_000);
    if (text.includes("lifted")) window("five_hour", "allowed", 4_000_000_000);
  }
  if (!waiting && text.includes("hold on")) {
    waiting = true;
    return;
  }
  waiting = false;
  const failed = text.includes("hit the") ? "429" : /fail with ([a-z_0-9]+)/.exec(text)?.[1];
  send({
    ...(failed
      ? {
          terminal_reason: /^\d/.test(failed) ? "api_error" : failed,
          ...(/^\d/.test(failed) ? { api_error_status: Number(failed), is_error: true } : {}),
        }
      : {}),
    type: "result",
    subtype: "success",
    is_error: false,
    duration_ms: 1,
    duration_api_ms: 1,
    num_turns: 1,
    result: "made-up reply",
    stop_reason: "end_turn",
    total_cost_usd: 0,
    usage: { input_tokens: 1, output_tokens: 1 },
    modelUsage: {},
    permission_denials: [],
    uuid: id("result"),
  });
});
process.stdin.on("end", () => process.exit(0));
