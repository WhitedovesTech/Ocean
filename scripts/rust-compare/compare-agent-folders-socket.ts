#!/usr/bin/env node
// A project that tracks a folder outside its own gives each of the four agents
// that folder: what the agent program is told and allowed, on both servers.
//
//   node scripts/rust-compare/compare-agent-folders-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> [--agent <name>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("agent-folders");

const here = import.meta.dirname;
const wrapper = (name: string, script: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  return path;
};
const environment = (values: Record<string, string>) =>
  Object.entries(values).map(([name, value]) => ({ name, value, sensitive: false }));
const logOf = (agent: string) => NodePath.join(run, `${agent}.log`);

const outside = NodePath.join(run, "outside-repo");
NodeFS.mkdirSync(outside);
NodeChildProcess.execFileSync("git", ["init", "-q"], { cwd: outside });

const openCodeState = NodePath.join(run, "opencode-state.json");
NodeFS.writeFileSync(
  openCodeState,
  JSON.stringify({
    models: ["gpt-9"].map((id) => ({
      id,
      modelID: id,
      providerID: "openai",
      name: id,
      capabilities: { tools: true, input: ["text"], output: ["text"] },
      variants: [],
      time: { released: 1_700_000_000_000 },
      cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
      status: "active",
      enabled: true,
      limit: { context: 200_000, output: 8_000 },
    })),
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
    agents: [
      { id: "build", permissions: [] },
      { id: "plan", permissions: [{ action: "edit", resource: "*", effect: "deny" }] },
    ],
  }),
);
const openCodeProgram = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  openCodeProgram,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(here, "fake-opencode.ts")}" "${openCodeState}" %*\r\n`,
);
// Claude is given its folders as arguments and in its first request, so the
// stand-in records both, then answers each message with a short reply.
const claude = NodePath.join(run, "claude.mjs");
NodeFS.writeFileSync(
  claude,
  `import * as fs from "node:fs";
import * as readline from "node:readline";
const write = (entry) => fs.appendFileSync(process.env.FAKE_AGENT_LOG, JSON.stringify(entry) + "\\n");
const argv = process.argv.slice(2);
if (argv.includes("--version")) { console.log("2.1.355 (Claude Code)"); process.exit(0); }
if (!argv.includes("stream-json")) process.exit(1);
write({ addDir: argv.filter((_, at) => argv[at - 1] === "--add-dir") });
const session = argv[argv.indexOf("--session-id") + 1];
const send = (frame) => process.stdout.write(JSON.stringify({ ...frame, session_id: session }) + "\\n");
const usage = { input_tokens: 1, output_tokens: 1 };
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (frame.type === "control_request") {
    if (frame.request.subtype === "initialize") write(frame);
    send({ type: "control_response", response: { subtype: "success", request_id: frame.request_id,
      response: { commands: [], agents: [], models: [], account: {}, output_style: "default",
        available_output_styles: ["default"], added: [], removed: [], errors: {}, mcpServers: [] } } });
    return;
  }
  if (frame.type !== "user") return;
  send({ type: "system", subtype: "init", cwd: process.cwd(), tools: [], mcp_servers: [],
    model: "claude-sonnet-4-6", permissionMode: "default", slash_commands: [], agents: [],
    apiKeySource: "none", claude_code_version: "2.1.355", uuid: "init" });
  send({ type: "assistant", parent_tool_use_id: null, uuid: "assistant", message: {
    model: "claude-sonnet-4-6", id: "msg", type: "message", role: "assistant",
    content: [{ type: "text", text: "made-up reply" }], stop_reason: null, stop_sequence: null, usage } });
  send({ type: "result", subtype: "success", is_error: false, duration_ms: 1, duration_api_ms: 1,
    num_turns: 1, result: "made-up reply", stop_reason: "end_turn", total_cost_usd: 0, usage,
    modelUsage: {}, permission_denials: [], uuid: "result" });
});
process.stdin.on("end", () => process.exit(0));
`,
);

const AGENTS: Record<string, { instance: Json; model: string; log?: string }> = {
  codex: {
    instance: {
      driver: "codex",
      config: { binaryPath: wrapper("codex", NodePath.join(here, "fake-codex.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("codex"), FAKE_UNIQUE_IDS: "1" }),
    },
    model: "gpt-6-luna",
  },
  claudeAgent: {
    instance: {
      driver: "claudeAgent",
      // Node's SDK can only run the script itself, the Rust server only a program.
      config: { binaryPath: wrapper("claude", claude) },
      environment: environment({ FAKE_AGENT_LOG: logOf("claudeAgent") }),
    },
    model: "claude-sonnet-4-6",
  },
  opencode: {
    instance: { driver: "opencode", config: { serverUrl: "", binaryPath: openCodeProgram } },
    model: "openai/gpt-9",
    log: NodePath.join(run, "opencode-writes.log"),
  },
  antigravity: {
    instance: {
      driver: "antigravity",
      config: {
        binaryPath: wrapper(
          "agy",
          NodePath.join(here, "../../apps/server/scripts/acp-mock-agent.ts"),
        ),
      },
      environment: environment({
        OCEAN_ACP_ANTIGRAVITY: "1",
        OCEAN_ACP_AGENT_VERSION: "1.5.30",
        OCEAN_ACP_REQUEST_LOG_PATH: logOf("antigravity"),
      }),
    },
    model: "gemini-test-low",
  },
};

/** Every folder list and every mention of the outside folder, by the field it sits in. */
function told(value: unknown, field: string, found: Array<string>): Array<string> {
  if (typeof value === "string") {
    const lists = value.match(/<workspace_folders>[\s\S]*?<\/workspace_folders>/g) ?? [];
    for (const list of lists) found.push(`${field}: ${list}`);
    if (lists.length === 0 && value.includes("outside-repo")) found.push(`${field}: ${value}`);
    // The whole block where Antigravity and OpenCode get their instructions.
    if (/prompt|^\.value$/.test(field) && value.includes("<runtime_info>")) found.push(value);
  } else if (Array.isArray(value)) {
    for (const entry of value) told(entry, field, found);
  } else if (value !== null && typeof value === "object") {
    for (const [key, entry] of Object.entries(value)) told(entry, `${field}.${key}`, found);
  }
  return found;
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
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
      trackedFolders: [{ path: outside, name: "outside-repo" }],
    });
    for (const [name, agent] of chosen) {
      const log = agent.log ?? logOf(name);
      NodeFS.writeFileSync(log, "");
      await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create-${name}`,
        threadId: name,
        projectId: "p1",
        title: "made up",
        modelSelection: { instanceId: name, model: agent.model },
        runtimeMode: "auto-accept-edits",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
      await call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: `send-${name}`,
        threadId: name,
        messageId: `message-${name}`,
        text: "hello",
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let status: string | undefined;
      for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(200)) {
        const thread = (await call("orchestration.getThreadProjection", { threadId: name })) as {
          runs: ReadonlyArray<{ status: string }>;
        };
        status = thread.runs[0]?.status;
        if (status === "completed" || status === "failed") break;
      }
      await sleep(1_500);
      steps.push([`${name}: turn`, status]);
      steps.push([
        `${name}: folders`,
        NodeFS.readFileSync(log, "utf8")
          .split("\n")
          .filter(Boolean)
          .flatMap((line) => told(JSON.parse(line), "", [])),
      ]);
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
process.exitCode = compareSteps("agent folders", node, rust, args.includes("--show")) ? 1 : 0;
