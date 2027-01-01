#!/usr/bin/env node
// "Resume" on a turn that was stopped: what the agent is sent and what the chat
// shows, on both servers.
//
//   node scripts/rust-compare/compare-resume-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> [--agent <name>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("resume");

const here = import.meta.dirname;
const wrapper = (name: string, script: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  return path;
};
const environment = (values: Record<string, string>) =>
  Object.entries(values).map(([name, value]) => ({ name, value, sensitive: false }));
const logOf = (agent: string) => NodePath.join(run, `${agent}.log`);

// Claude answers nothing to a prompt until it is told to stop.
const claude = NodePath.join(run, "claude.mjs");
NodeFS.writeFileSync(
  claude,
  `import * as fs from "node:fs";
import * as readline from "node:readline";
const argv = process.argv.slice(2);
if (argv.includes("--version")) { console.log("2.1.355 (Claude Code)"); process.exit(0); }
if (!argv.includes("stream-json")) process.exit(1);
// The Node SDK passes the id as its own argument, the Rust server as \`--session-id=\`.
const flag = (name) => argv.find((arg) => arg.startsWith(name + "="))?.slice(name.length + 1)
  ?? (argv.includes(name) ? argv[argv.indexOf(name) + 1] : undefined);
const session = flag("--session-id") ?? flag("--resume");
const write = (entry) => fs.appendFileSync(process.env.FAKE_AGENT_LOG, JSON.stringify(entry) + "\\n");
write({ resumes: flag("--resume") !== undefined });
const send = (frame) => process.stdout.write(JSON.stringify({ ...frame, session_id: session }) + "\\n");
const usage = { input_tokens: 1, output_tokens: 1 };
let turns = 0;
const result = (more) => send({ type: "result", subtype: "success", is_error: false, duration_ms: 1,
  duration_api_ms: 1, num_turns: 1, result: "made-up reply", stop_reason: "end_turn",
  total_cost_usd: 0, usage, modelUsage: {}, permission_denials: [], uuid: "result" + turns, ...more });
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (frame.type === "control_request") {
    send({ type: "control_response", response: { subtype: "success", request_id: frame.request_id,
      response: { commands: [], agents: [], models: [], account: {}, output_style: "default",
        available_output_styles: ["default"], added: [], removed: [], errors: {}, mcpServers: [],
        still_queued: [] } } });
    if (frame.request.subtype === "interrupt") result({ subtype: "error_during_execution", is_error: true });
    return;
  }
  if (frame.type !== "user") return;
  turns += 1;
  write({ said: frame.message.content });
  send({ type: "system", subtype: "init", cwd: process.cwd(), tools: [], mcp_servers: [],
    model: "claude-sonnet-4-6", permissionMode: "default", slash_commands: [], agents: [],
    apiKeySource: "none", claude_code_version: "2.1.355", uuid: "init" + turns });
  if (JSON.stringify(frame.message.content).includes("keep going")) return;
  send({ type: "assistant", parent_tool_use_id: null, uuid: "reply" + turns, message: {
    model: "claude-sonnet-4-6", id: "msg" + turns, type: "message", role: "assistant",
    content: [{ type: "text", text: "made-up reply" }], stop_reason: null, stop_sequence: null, usage } });
  result({});
});
process.stdin.on("end", () => process.exit(0));
`,
);

const antigravity = (name: string, values: Record<string, string>) => ({
  driver: "antigravity",
  config: {
    binaryPath: wrapper(name, NodePath.join(here, "../../apps/server/scripts/acp-mock-agent.ts")),
  },
  environment: environment({
    OCEAN_ACP_ANTIGRAVITY: "1",
    OCEAN_ACP_AGENT_VERSION: "1.5.30",
    OCEAN_ACP_REQUEST_LOG_PATH: logOf(name),
    ...values,
  }),
});

const AGENTS: Record<string, { instance: Json; model: string; text: string }> = {
  codex: {
    instance: {
      driver: "codex",
      config: { binaryPath: wrapper("codex", NodePath.join(here, "fake-codex.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("codex"), FAKE_UNIQUE_IDS: "1" }),
    },
    model: "gpt-6-luna",
    text: "keep this turn open until stopped",
  },
  claudeAgent: {
    instance: {
      driver: "claudeAgent",
      // Node's SDK can only run the script itself, the Rust server only a program.
      config: { binaryPath: wrapper("claude", claude) },
      environment: environment({ FAKE_AGENT_LOG: logOf("claudeAgent") }),
    },
    model: "claude-sonnet-4-6",
    text: "keep going",
  },
  // Takes the prompt and never answers, and has no way to resume without one.
  antigravity: {
    instance: antigravity("antigravity", { OCEAN_ACP_HANG_PROMPT_FOREVER: "1" }),
    model: "gemini-test-low",
    text: "keep going",
  },
  // Stopped before it took the prompt, which "Resume" then sends.
  antigravitySlow: {
    instance: antigravity("antigravitySlow", { OCEAN_ACP_INITIALIZE_DELAY_MS: "8000" }),
    model: "gemini-test-low",
    text: "keep going",
  },
};

/** What the agent was given to work on, of the lines it logged. */
const given = (name: string) =>
  NodeFS.existsSync(logOf(name))
    ? NodeFS.readFileSync(logOf(name), "utf8")
        .split("\n")
        .filter(Boolean)
        .flatMap((line) => {
          const entry = JSON.parse(line) as Json & { params?: Json };
          if ("said" in entry || "resumes" in entry) return [entry];
          if (entry.method === "turn/start") return [{ turn: entry.params?.input }];
          if (entry.method === "session/prompt") return [{ prompt: entry.params?.prompt }];
          return [];
        })
    : [];

interface Thread {
  readonly runs: ReadonlyArray<Json & { id: string; status: string }>;
  readonly messages: ReadonlyArray<Json>;
  readonly turnItems: ReadonlyArray<Json>;
}

const only = args.includes("--agent") ? args[args.indexOf("--agent") + 1] : undefined;
const chosen = Object.entries(AGENTS).filter(([name]) => only === undefined || name === only);

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providerInstances: Object.fromEntries(
        Object.entries(AGENTS).map(([name, agent]) => [
          name,
          {
            enabled: true,
            ...agent.instance,
            ...(name === "claudeAgent" && kind === "node"
              ? { config: { binaryPath: claude } }
              : {}),
          },
        ]),
      ),
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const reply = async (tag: string, payload: Json) =>
      ((await socket.call(tag, payload)) as { exit: { _tag: string; value?: unknown } }).exit;
    const call = async (tag: string, payload: Json) => {
      const exit = await reply(tag, payload);
      if (exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(exit).slice(0, 600)}`);
      }
      return exit.value;
    };
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    for (const [name, agent] of chosen) {
      NodeFS.rmSync(logOf(name), { force: true });
      const thread = async () =>
        (await call("orchestration.getThreadProjection", { threadId: name })) as Thread;
      const until = async (done: (now: Thread) => boolean) => {
        for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
          const now = await thread();
          if (done(now)) break;
        }
        await sleep(1_500);
        return thread();
      };
      const dispatch = (commandId: string, command: Json) =>
        reply("orchestration.dispatchCommand", { commandId: `${name}-${commandId}`, ...command });
      const message = (messageId: string, text: string, more: Json = {}) => ({
        type: "message.dispatch",
        threadId: name,
        messageId: `${name}-${messageId}`,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
        ...more,
      });
      /** What the chat shows of its runs, without the ids and times of one run. */
      const shown = (now: Thread) => ({
        runs: now.runs.map((one) => ({
          status: one.status,
          resumes: one.manualContinuationOfRunId ?? null,
        })),
        messages: now.messages.map((one) => ({
          role: one.role,
          text: one.text,
          notification: one.notification ?? null,
        })),
        rows: now.turnItems
          .filter((one) => ["user_message", "notification", "error"].includes(String(one.type)))
          .map((one) => ({
            type: one.type,
            text: one.text ?? null,
            summary: one.summary ?? null,
            outcome: one.outcome ?? null,
            title: one.title,
            failure: (one.failure as Json | undefined)?.message ?? null,
          })),
      });

      await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create-${name}`,
        threadId: name,
        projectId: "p1",
        title: "made up",
        modelSelection: { instanceId: name, model: agent.model },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
      await dispatch("send", message("first", agent.text));
      const working = await until((now) => now.runs[0]?.status === "running");
      const first = working.runs[0]!.id;
      await dispatch("stop", { type: "run.interrupt", threadId: name, runId: first });
      await until((now) => now.runs[0]?.status === "interrupted");
      steps.push([
        `${name}: resume`,
        (await dispatch("resume", message("resume", "", { manualContinuationOfRunId: first })))
          ._tag,
      ]);
      const after = await until(
        (now) => !["preparing", "starting", "running"].includes(now.runs[1]?.status ?? "running"),
      );
      steps.push([`${name}: the chat`, shown(after)]);
      steps.push([`${name}: the agent`, given(name)]);
      const late = (await dispatch(
        "again",
        message("again", "", { manualContinuationOfRunId: first }),
      )) as { cause?: Array<{ error?: Json }> };
      steps.push([`${name}: an older run`, late.cause?.[0]?.error?.message ?? late]);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("resume", node, rust, args.includes("--show")) ? 1 : 0;
