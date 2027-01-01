#!/usr/bin/env node
// `/compact` typed after a turn reaches the agent as a compaction, not as a
// prompt, on both servers. Claude takes the text itself, so it is not here.
//
//   node scripts/rust-compare/compare-compact-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> [--agent <name>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace("compact");

const here = import.meta.dirname;
const wrapper = (name: string, script: string) => {
  const path = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(path, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);
  return path;
};
const environment = (values: Record<string, string>) =>
  Object.entries(values).map(([name, value]) => ({ name, value, sensitive: false }));
const logOf = (agent: string) => NodePath.join(run, `${agent}.log`);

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
const AGENTS: Record<string, { instance: Json; model: string; log?: string }> = {
  codex: {
    instance: {
      driver: "codex",
      config: { binaryPath: wrapper("codex", NodePath.join(here, "fake-codex.mjs")) },
      environment: environment({ FAKE_AGENT_LOG: logOf("codex"), FAKE_UNIQUE_IDS: "1" }),
    },
    model: "gpt-6-luna",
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

/** What the agent was asked to do, of the lines it logged. */
const asked: Record<string, (line: string) => string | undefined> = {
  codex: (line) => {
    const { method } = JSON.parse(line) as { method?: string };
    return method !== undefined && /^turn\/start|compact/.test(method) ? method : undefined;
  },
  opencode: (line) =>
    /\/(prompt|compact)$/.test(line) ? line.replace(/ses_\w+/, "ses") : undefined,
  antigravity: (line) => {
    const { method } = JSON.parse(line) as { method?: string };
    return method === "session/prompt" ? method : undefined;
  },
};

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
        Object.entries(AGENTS).map(([name, agent]) => [name, { enabled: true, ...agent.instance }]),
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
    });
    for (const [name, agent] of Object.entries(AGENTS)) {
      const log = name === "opencode" ? NodePath.join(run, "opencode-requests.log") : logOf(name);
      NodeFS.writeFileSync(log, "");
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
      let seen = 0;
      for (const [ordinal, text] of ["hello", "/compact"].entries()) {
        await call("orchestration.dispatchCommand", {
          type: "message.dispatch",
          commandId: `send-${name}-${ordinal}`,
          threadId: name,
          messageId: `message-${name}-${ordinal}`,
          text,
          attachments: [],
          dispatchMode: { type: "start_immediately" },
          createdBy: "user",
          creationSource: "web",
        });
        // A stand-in need not finish a compaction, so the second waits a fixed time.
        let status: string | undefined;
        for (let tries = 0; tries < (ordinal === 0 ? 450 : 30); tries += 1) {
          await sleep(200);
          const thread = (await call("orchestration.getThreadProjection", { threadId: name })) as {
            runs: ReadonlyArray<{ ordinal: number; status: string }>;
          };
          status = thread.runs.find((entry) => entry.ordinal === ordinal + 1)?.status;
          if (status === "completed" || status === "failed") break;
        }
        const lines = NodeFS.readFileSync(log, "utf8").split("\n").filter(Boolean);
        steps.push([
          `${name}: ${text}`,
          {
            status,
            asked: lines
              .slice(seen)
              .map((line) => asked[name]!(line))
              .filter((entry) => entry !== undefined),
          },
        ]);
        seen = lines.length;
      }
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
process.exitCode = compareSteps("compact", node, rust, args.includes("--show")) ? 1 : 0;
