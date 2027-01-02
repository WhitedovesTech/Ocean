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
let asking;

/** The transcript Claude Code leaves, without which a conversation cannot be resumed. */
const remember = (message) => {
  const home = process.env.CLAUDE_CONFIG_DIR ?? NodePath.join(NodeOS.homedir(), ".claude");
  const folder = NodePath.join(home, "projects", process.cwd().replaceAll(/[^a-zA-Z0-9]/g, "-"));
  NodeFS.mkdirSync(folder, { recursive: true });
  const file = NodePath.join(folder, `${session}.jsonl`);
  // Notes are undone by walking the parents, so a turn that writes one is chained.
  const chained = /take note/.test(JSON.stringify(message.content)) && NodeFS.existsSync(file);
  const tail = chained ? NodeFS.readFileSync(file, "utf8").trim().split("\n").at(-1) : undefined;
  NodeFS.appendFileSync(
    NodePath.join(folder, `${session}.jsonl`),
    `${JSON.stringify({
      type: "user",
      message,
      uuid: `${process.pid}-${replies}`,
      parentUuid: tail === undefined ? null : JSON.parse(tail).uuid,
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
  // The answer to a question it asked ends the turn that waited for it.
  if (frame.type === "control_response" && asking) {
    write({ answered: frame.response.response?.updatedInput?.answers });
    const finish = asking;
    asking = undefined;
    finish();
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
  // A question only the user can answer.
  if (text.includes("ask me the way")) {
    const input = {
      questions: [
        {
          question: "Which way?",
          header: "Way",
          options: [
            { label: "Left", description: "Turn left" },
            { label: "Right", description: "Turn right" },
          ],
        },
      ],
    };
    const tool = `toolu-${id("ask")}`;
    send({
      type: "assistant",
      message: {
        model: "claude-sonnet-4-6",
        id: id("ask-msg"),
        type: "message",
        role: "assistant",
        content: [{ type: "tool_use", id: tool, name: "AskUserQuestion", input }],
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 1, output_tokens: 1 },
      },
      parent_tool_use_id: null,
      uuid: id("ask-assistant"),
    });
    const result = id("ask-result");
    asking = () =>
      send({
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
        uuid: result,
      });
    send({
      type: "control_request",
      request_id: id("ask-request"),
      request: {
        subtype: "can_use_tool",
        tool_name: "AskUserQuestion",
        input,
        tool_use_id: tool,
      },
    });
    return;
  }
  // A monitor that goes on past its turn and reports an event later.
  if (text.includes("watch the log")) {
    const tool = `toolu-${id("monitor")}`;
    const said = (content, more = {}) =>
      send({
        type: "assistant",
        message: {
          model: "claude-sonnet-4-6",
          id: id("watch"),
          type: "message",
          role: "assistant",
          content,
          stop_reason: null,
          stop_sequence: null,
          usage: { input_tokens: 1, output_tokens: 1 },
        },
        parent_tool_use_id: null,
        uuid: id(`watch-${content[0].type}`),
        ...more,
      });
    said([{ type: "tool_use", id: tool, name: "Monitor", input: { description: "the log" } }]);
    const task = { task_id: "mon1", task_type: "local_bash", description: "the log" };
    send({
      type: "system",
      subtype: "task_started",
      ...task,
      tool_use_id: tool,
      uuid: id("watching"),
    });
    send({
      type: "system",
      subtype: "background_tasks_changed",
      tasks: [task],
      uuid: id("watched"),
    });
    const result = (uuid, more = {}) =>
      send({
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
        uuid,
        ...more,
      });
    result(id("result"));
    setTimeout(() => {
      send({
        type: "system",
        subtype: "init",
        cwd: process.cwd(),
        tools: [],
        mcp_servers: [],
        model: "claude-sonnet-4-6",
        permissionMode: "default",
        slash_commands: [],
        agents: [],
        apiKeySource: "none",
        claude_code_version: "2.1.355",
        uuid: id("event-init"),
      });
      said([{ type: "text", text: "the log moved" }]);
      result(id("event-result"), { origin: { kind: "task-notification" } });
    }, 3_000);
    return;
  }
  // A plan for the user to accept, as plan mode ends with.
  if (text.includes("propose a plan")) {
    send({
      type: "assistant",
      message: {
        model: "claude-sonnet-4-6",
        id: id("plan-msg"),
        type: "message",
        role: "assistant",
        content: [
          {
            type: "tool_use",
            id: `toolu-${id("plan")}`,
            name: "ExitPlanMode",
            input: { plan: "# Tidy\n\n1. Sweep" },
          },
        ],
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 1, output_tokens: 1 },
      },
      parent_tool_use_id: null,
      uuid: id("plan-assistant"),
    });
    send({
      type: "control_request",
      request_id: id("plan-ask"),
      request: {
        subtype: "can_use_tool",
        tool_name: "ExitPlanMode",
        input: { plan: "# Tidy\n\n1. Sweep" },
        tool_use_id: `toolu-${id("plan")}`,
      },
    });
  }
  // Memory notes written as Claude Code does, and recorded in the transcript.
  const notes = [...text.matchAll(/take note ([a-z]+) ([a-z]+)/g)];
  if (notes.length > 0) {
    const home = process.env.CLAUDE_CONFIG_DIR ?? NodePath.join(NodeOS.homedir(), ".claude");
    const project = NodePath.join(home, "projects", process.cwd().replaceAll(/[^a-zA-Z0-9]/g, "-"));
    NodeFS.mkdirSync(NodePath.join(project, "memory"), { recursive: true });
    let parent = `${process.pid}-${replies}`;
    const record = (entry) => {
      NodeFS.appendFileSync(
        NodePath.join(project, `${session}.jsonl`),
        `${JSON.stringify({ ...entry, parentUuid: parent, sessionId: session })}\n`,
      );
      parent = entry.uuid;
    };
    for (const [index, [, name, word]] of notes.entries()) {
      const filePath = NodePath.join(project, "memory", `${name}.md`);
      const originalFile = NodeFS.existsSync(filePath)
        ? NodeFS.readFileSync(filePath, "utf8")
        : null;
      const content = `---\nname: ${name}\nmodified: never\n---\n${word}\n`;
      // The file is stamped after what the transcript records.
      NodeFS.writeFileSync(filePath, content.replace("never", "today"));
      record({
        type: "user",
        uuid: id(`note-${index}`),
        message: { role: "user", content: [] },
        toolUseResult: { filePath, content, originalFile },
      });
    }
    record({ type: "assistant", uuid: id("assistant"), message: { content: [] } });
  }
  // `/goal`, as the CLI answers it and as its Stop hook goes on about it.
  const said = (content) =>
    send({
      type: "assistant",
      message: {
        model: "<synthetic>",
        id: id("goal"),
        type: "message",
        role: "assistant",
        content: [{ type: "text", text: content }],
        stop_reason: "end_turn",
        stop_sequence: null,
        usage: { input_tokens: 0, output_tokens: 0 },
      },
      parent_tool_use_id: null,
      uuid: id("goal-reply"),
    });
  const goal = /\/goal set ([a-z ]+)/.exec(text)?.[1];
  if (goal) said(`Goal set: ${goal}`);
  if (text.includes("/goal show")) said("Goal active: tidy the attic (3 turns)");
  if (text.includes("/goal clear")) said("Goal cleared: tidy the attic");
  if (text.includes("stop hook")) {
    const objective = /about ([a-z ]+)/.exec(text)?.[1] ?? "nothing";
    send({
      type: "user",
      isSynthetic: true,
      parent_tool_use_id: null,
      message: {
        role: "user",
        content: [{ type: "text", text: `Stop hook feedback:\n[${objective}]: not yet ` }],
      },
      uuid: id("feedback"),
    });
  }
  // The CLI ends a turn its Stop hook kept blocking, without judging the goal.
  if (text.includes("give up")) {
    send({
      type: "system",
      subtype: "notification",
      key: "stop-hook-block-cap",
      text: "Stop hook blocked too often",
      priority: "high",
      uuid: id("cap"),
    });
  }
  if (text.includes("lose the goal")) {
    send({
      type: "system",
      subtype: "informational",
      level: "warning",
      content: "Goal cleared after an unrecoverable error (made up)",
      uuid: id("lost"),
    });
  }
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
  // A turn that is still running when the next message is sent.
  if (text.includes("take your time")) {
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 4_000);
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
