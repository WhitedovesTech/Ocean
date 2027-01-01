#!/usr/bin/env node
// Signing in to an MCP server the agent itself configures, from a chat: what the
// client is answered and what the agent program is asked, on both servers.
//
//   node scripts/rust-compare/compare-mcp-signin-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("mcp-signin");

const here = import.meta.dirname;
const wrapper = (name: string, script: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  return path;
};
const environment = (values: Record<string, string>) =>
  Object.entries(values).map(([name, value]) => ({ name, value, sensitive: false }));
const logOf = (agent: string) => NodePath.join(run, `${agent}.log`);

// Claude signs a server in over control requests; `docs` needs the user's browser.
const claude = NodePath.join(run, "claude.mjs");
NodeFS.writeFileSync(
  claude,
  `import * as fs from "node:fs";
import * as readline from "node:readline";
const argv = process.argv.slice(2);
if (argv.includes("--version")) { console.log("2.1.355 (Claude Code)"); process.exit(0); }
if (!argv.includes("stream-json")) process.exit(1);
// The Node SDK passes the id as its own argument, the Rust server as \`--session-id=\`.
const session = argv.find((arg) => arg.startsWith("--session-id="))?.slice(13)
  ?? argv[argv.indexOf("--session-id") + 1];
const send = (frame) => process.stdout.write(JSON.stringify({ ...frame, session_id: session }) + "\\n");
const usage = { input_tokens: 1, output_tokens: 1 };
const answers = {
  initialize: { commands: [], agents: [], models: [], account: {}, output_style: "default",
    available_output_styles: ["default"] },
  mcp_set_servers: { added: [], removed: [], errors: {} },
  mcp_status: { mcpServers: [{ name: "docs", status: "needs-auth" }] },
  mcp_authenticate: { requiresUserAction: true, authUrl: "https://auth.test/claude" },
};
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (frame.type === "control_request") {
    if (frame.request.subtype.startsWith("mcp_") && frame.request.subtype !== "mcp_set_servers") {
      fs.appendFileSync(process.env.FAKE_AGENT_LOG, JSON.stringify(frame.request) + "\\n");
    }
    send({ type: "control_response", response: { subtype: "success", request_id: frame.request_id,
      response: answers[frame.request.subtype] ?? {} } });
    return;
  }
  if (frame.type !== "user") return;
  send({ type: "system", subtype: "init", cwd: process.cwd(), tools: [], mcp_servers: [],
    model: "claude-sonnet-4-6", permissionMode: "default", slash_commands: [], agents: [],
    apiKeySource: "none", claude_code_version: "2.1.355", uuid: "init" });
  send({ type: "result", subtype: "success", is_error: false, duration_ms: 1, duration_api_ms: 1,
    num_turns: 1, result: "made-up reply", stop_reason: "end_turn", total_cost_usd: 0, usage,
    modelUsage: {}, permission_denials: [], uuid: "result" });
});
process.stdin.on("end", () => process.exit(0));
`,
);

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
    agents: [{ id: "build", permissions: [] }],
  }),
);
const openCodeProgram = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  openCodeProgram,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(here, "fake-opencode.ts")}" "${openCodeState}" %*\r\n`,
);

const AGENTS: Record<string, { instance: Json; model: string }> = {
  codex: {
    instance: {
      driver: "codex",
      config: { binaryPath: wrapper("codex", NodePath.join(here, "fake-codex.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("codex"), FAKE_MCP_SIGN_IN: "1" }),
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
  },
};

/** The MCP requests the agent program got, without the ids each run makes up. */
const asked = (name: string) =>
  NodeFS.existsSync(logOf(name))
    ? NodeFS.readFileSync(logOf(name), "utf8")
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line) as Json)
        .filter((request) => String(request.method ?? request.subtype).startsWith("mcp"))
        .map((request) => {
          const params = (request.params ?? request) as Json;
          return { ...params, method: request.method, argv: undefined, threadId: undefined };
        })
    : [];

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
    /** The answer, with what differs between two runs blanked. */
    const answer = async (tag: string, payload: Json) =>
      JSON.parse(
        JSON.stringify(await reply(tag, payload))
          .replace(/127\.0\.0\.1%3A\d+/g, "127.0.0.1%3APORT")
          .replace(/"signedInAt":"[^"]+"/g, '"signedInAt":"TIME"'),
      );
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    for (const [name, agent] of Object.entries(AGENTS)) {
      NodeFS.rmSync(logOf(name), { force: true });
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
      let thread: { runs: ReadonlyArray<{ status: string; providerThreadId: string }> } | undefined;
      for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(200)) {
        thread = (await call("orchestration.getThreadProjection", {
          threadId: name,
        })) as typeof thread;
        const status = thread?.runs[0]?.status;
        if (status === "completed" || status === "failed") break;
      }
      steps.push([`${name}: turn`, thread?.runs[0]?.status]);
      const server_ = { threadId: name, server: "docs" };
      const chat = { ...server_, providerThreadId: thread?.runs[0]?.providerThreadId };
      const pasted = "127.0.0.1:9/callback?code=x&state=abc";
      steps.push([
        `${name}: finish before start`,
        await answer("provider.mcpSignIn.complete", { ...chat, callbackUrl: pasted }),
      ]);
      steps.push([
        `${name}: no such session`,
        await answer("provider.mcpSignIn.start", { ...server_, providerThreadId: "gone" }),
      ]);
      const started = (await reply("provider.mcpSignIn.start", chat)) as {
        value?: { authorizationUrl?: string | null };
      };
      steps.push([`${name}: start`, await answer("provider.mcpSignIn.start", chat)]);
      const page = (await reply("provider.mcpSignIn.start", chat)) as typeof started;
      const url = page.value?.authorizationUrl;
      const redirect = url ? new URL(url).searchParams.get("redirect_uri") : null;
      if (redirect !== null) {
        steps.push([
          `${name}: another sign-in's address`,
          await answer("provider.mcpSignIn.complete", {
            ...chat,
            callbackUrl: `${redirect}?code=x&state=other`,
          }),
        ]);
      }
      steps.push([
        `${name}: finish`,
        await answer("provider.mcpSignIn.complete", {
          ...chat,
          callbackUrl: redirect === null ? pasted : `${redirect}?code=x&state=abc`,
        }),
      ]);
      steps.push([`${name}: asked`, asked(name)]);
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
process.exitCode = compareSteps("mcp sign-in", node, rust, args.includes("--show")) ? 1 : 0;
