#!/usr/bin/env node
// `tools.list`, which Settings shows: the MCP servers and skills a chat's
// sessions get, asked of the Node server and the Rust server over the same
// settings and skill folders.
//
//   node scripts/rust-compare/compare-tools-list-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("tools-list");
const { run, args, project } = workspace;

function skill(folder: string, name: string, description: string) {
  const target = NodePath.join(folder, ".claude", "skills", name);
  NodeFS.mkdirSync(target, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(target, "SKILL.md"),
    `---\nname: ${name}\ndescription: ${description}\n---\nDo it.\n`,
  );
}
skill(project, "review", "Review the change");
skill(project, "Zeta-notes", "Write notes");
skill(NodePath.join(run, "home"), "global_helper", "Helps everywhere");
const agySkill = NodePath.join(project, ".agents", "skills", "agy_helper");
NodeFS.mkdirSync(agySkill, { recursive: true });
NodeFS.writeFileSync(
  NodePath.join(agySkill, "SKILL.md"),
  "---\nname: agy_helper\ndescription: Folder skill for Antigravity\n---\nHelp.\n",
);

const stdio = (command: string, ...values: Array<string>) => ({
  type: "stdio",
  command,
  args: values,
});
const settings = {
  mcpServers: {
    zed: { enabled: true, transport: stdio("zed-server", "--port", "1") },
    "a-web": { enabled: true, transport: { type: "http", url: "https://example.invalid/mcp" } },
    a_web: { enabled: false, transport: stdio("other") },
  },
  disabledSkills: ["REVIEW"],
};
const projectOverrides = {
  p1: {
    mcpServers: {
      zed: { enabled: false },
      own: { enabled: true, transport: stdio("own-server") },
    },
    disabledSkills: { review: false, "zeta-notes": true },
  },
};

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  // Claude is on for its skills, with a program that is not there.
  const agent = await openAgent(workspace, kind, {
    threads: ["main"],
    settings: {
      ...settings,
      providers: {
        codex: { binaryPath: NodePath.join(run, `${kind}-codex.cmd`) },
        claudeAgent: { enabled: true, binaryPath: NodePath.join(run, "no-claude.exe") },
        antigravity: { enabled: true, binaryPath: NodePath.join(run, "no-agy.exe") },
      },
    },
  });
  const step = async (name: string, payload: Json, socket = agent.socket) => {
    const reply = await socket.call("tools.list", payload);
    steps.push([name, workspace.outcomeOf(reply, (value) => agent.normalise(value))]);
  };
  try {
    // Set once the project exists: a server drops an override for none.
    const saved = await agent.call("server.updateSettings", {
      patch: { projectSettingsOverrides: projectOverrides },
    });
    steps.push(["the project's own settings saved", "success" in saved]);
    await step("for no project", {});
    await step("for the project", { projectId: "p1" });
    await step("for an unknown project", { projectId: "nope" });
    await step("for a chat", { threadId: "main" });
    const switched = await agent.call("orchestration.dispatchCommand", {
      type: "thread.tool-overrides.set",
      commandId: "switch",
      threadId: "main",
      toolOverrides: {
        mcpServers: { zed: true, a_web: true, missing: true },
        skills: { review: false, global_helper: false },
      },
    });
    steps.push(["the chat's own switches set", "success" in switched]);
    await step("for a chat with switches", { threadId: "main" });
    await step("for an unknown chat", { threadId: "nope" });
    await step("with a wrong type", { threadId: 4 });
    const narrow = await workspace.restrictedCookie(agent.server, ["access:read"]);
    await step("without permission", {}, await workspace.connect(agent.server, narrow));
  } finally {
    await agent.close();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("Tools list", node, rust, args.includes("--show")) ? 1 : 0;
