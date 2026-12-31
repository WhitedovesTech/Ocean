#!/usr/bin/env node
// The user's MCP servers in an OpenCode chat, on both servers: what OpenCode is
// given at a turn, what goes when settings drop one, and what goes at the end.
//
//   node scripts/rust-compare/compare-opencode-mcp-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("opencode-mcp");

const state = NodePath.join(run, "opencode-state.json");
NodeFS.writeFileSync(
  state,
  JSON.stringify({
    models: [
      {
        id: "gpt-9",
        modelID: "gpt-9",
        providerID: "openai",
        name: "gpt-9",
        capabilities: { tools: true, input: ["text"], output: ["text"] },
        variants: [],
        time: { released: 1_700_000_000_000 },
        cost: [{ input: 1, output: 2, cache: { read: 0, write: 0 } }],
        status: "active",
        enabled: true,
        limit: { context: 200_000, output: 8_000 },
      },
    ],
    providers: [{ id: "openai", name: "OpenAI", activation: "auto", package: "" }],
    agents: [
      { id: "build", permissions: [] },
      { id: "plan", permissions: [] },
    ],
  }),
);
const program = NodePath.join(run, "opencode.cmd");
NodeFS.writeFileSync(
  program,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-opencode.ts")}" "${state}" %*\r\n`,
);
const writes = NodePath.join(run, "opencode-writes.log");

const docs = {
  transport: {
    type: "stdio",
    command: "node",
    args: ["docs.js"],
    env: [{ name: "DOCS_HOME", value: "made-up", sensitive: false }],
  },
};
const wiki = {
  transport: {
    type: "http",
    url: "http://mcp.invalid/wiki",
    headers: [{ name: "X-Key", value: "made-up", sensitive: false }],
  },
};

/** The MCP writes and the MCP rules, without each server's own address and token. */
function told(lines: ReadonlyArray<string>) {
  const calls: Array<string> = [];
  const rules: Array<unknown> = [];
  for (const line of lines) {
    const entry = JSON.parse(line) as {
      write: string;
      permissions?: ReadonlyArray<{ action: string }>;
    };
    if (entry.write.startsWith("mcp.")) {
      calls.push(
        line
          .replace(/Bearer [^"]+/g, "Bearer <token>")
          .replace(/http:\/\/(127\.0\.0\.1|localhost):\d+/g, "http://<ocean>"),
      );
    } else if (entry.permissions !== undefined) {
      rules.push(entry.permissions.filter((rule) => rule.action.startsWith("ocean")));
    }
  }
  // The servers of one turn start side by side.
  return { calls: calls.toSorted(), rules };
}

async function see(kind: Kind) {
  const folder = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(folder, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providerInstances: {
        opencode: {
          driver: "opencode",
          enabled: true,
          config: { serverUrl: "", binaryPath: program },
        },
      },
      mcpServers: { docs, wiki },
    }),
  );
  NodeFS.writeFileSync(writes, "");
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
    const dispatch = (command: Json) => call("orchestration.dispatchCommand", command);
    let seen = 0;
    const step = async (label: string) => {
      await sleep(2_000);
      const lines = NodeFS.readFileSync(writes, "utf8").split("\n").filter(Boolean);
      steps.push([label, told(lines.slice(seen))]);
      seen = lines.length;
    };
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await dispatch({
      type: "thread.create",
      commandId: "create",
      threadId: "chat",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "opencode", model: "openai/gpt-9" },
      runtimeMode: "auto-accept-edits",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    let ordinal = 0;
    const turn = async (label: string) => {
      ordinal += 1;
      await dispatch({
        type: "message.dispatch",
        commandId: `send${ordinal}`,
        threadId: "chat",
        messageId: `message${ordinal}`,
        text: "hello",
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let status: string | undefined;
      for (const deadline = Date.now() + 60_000; Date.now() < deadline; await sleep(200)) {
        const thread = (await call("orchestration.getThreadProjection", {
          threadId: "chat",
        })) as { runs: ReadonlyArray<{ ordinal: number; status: string }> };
        status = thread.runs.find((entry) => entry.ordinal === ordinal)?.status;
        if (status === "completed" || status === "failed") break;
      }
      steps.push([`${label}: turn`, status]);
      await step(label);
    };
    await turn("both servers on");
    await call("server.updateSettings", { patch: { mcpServers: { docs } } });
    await turn("one server removed");
    await dispatch({
      type: "thread.tool-overrides.set",
      commandId: "override",
      threadId: "chat",
      toolOverrides: { mcpServers: { docs: false } },
    });
    await step("one server switched off for the chat");
    await turn("the next turn");
    await dispatch({ type: "thread.archive", commandId: "archive", threadId: "chat" });
    await step("thread archived");
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("opencode MCP", node, rust, args.includes("--show")) ? 1 : 0;
