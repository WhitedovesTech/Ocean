#!/usr/bin/env node
// Lists the MCP servers made-up agent config files name, through both servers,
// and compares the answers field by field, order included.
//
//   node scripts/rust-compare/compare-agent-mcp-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf } = openWorkspace("agent-mcp");
// The home both servers are started with.
const home = NodePath.join(run, "home");

// Favicons come from loopback only.
const asked: string[] = [];
const png = Buffer.from("89504e470d0a1a0a0000000d49484452", "hex");
const site = (answer: (response: NodeHttp.ServerResponse, path: string) => void) =>
  new Promise<{ url: string; server: NodeHttp.Server }>((resolve) => {
    const server = NodeHttp.createServer((request, response) => {
      asked.push(request.url ?? "");
      answer(response, request.url ?? "");
    });
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      resolve({ url: `http://127.0.0.1:${port}`, server });
    });
  });
const reply = (
  response: NodeHttp.ServerResponse,
  status: number,
  headers: Record<string, string>,
  body: Buffer = Buffer.alloc(0),
) => {
  response.writeHead(status, headers);
  response.end(body);
};
const sites = {
  image: await site((response) => reply(response, 200, { "content-type": "Image/PNG" }, png)),
  untyped: await site((response) => reply(response, 200, {}, png)),
  moved: await site((response, path) =>
    path === "/favicon.ico"
      ? reply(response, 302, { location: "/other.ico" })
      : reply(response, 200, { "content-type": "image/x-icon" }, png),
  ),
  elsewhere: await site((response) =>
    reply(response, 302, { location: "http://127.0.0.1:9/favicon.ico" }),
  ),
  huge: await site((response) =>
    reply(response, 200, { "content-type": "image/png" }, Buffer.alloc(30 * 1024, 1)),
  ),
  page: await site((response) =>
    reply(response, 200, { "content-type": "text/html" }, Buffer.from("<html>")),
  ),
  missing: await site((response) => reply(response, 404, {})),
};

const write = (file: string, text: string) => {
  const path = NodePath.join(home, file);
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, text);
};

const shared = {
  command: " npx ",
  args: ["-y", "made-up-server", 3, "--x"],
  env: { ZED: "literal-value", ALPHA: "${ALPHA}", EMPTY: "", " ": "x", PREFIXED: "${env:HOME}" },
};
write(
  ".claude.json",
  `// Claude's file may carry comments and trailing commas.
${JSON.stringify({
  mcpServers: {
    zulu: { ...shared, cwd: "somewhere", timeout: 5 },
    alpha: {
      type: "http",
      url: `${sites.image.url}/mcp`,
      headers: { Authorization: "Bearer ${TOKEN}", "X-Key": "made-up", "x-key": "second" },
    },
    "old stream": { type: "sse", url: "http://127.0.0.1:9/sse", note: 1 },
    socket: { type: "ws", url: "ws://127.0.0.1:9" },
    off: { command: "tool", disabled: true },
    "off but enabled": { command: "tool2", disabled: true, enabled: true },
    fallback: { command: "tool3", env: { KEY: "${KEY:-secret}", BASIC: "Basic ${B}" } },
    blank: { command: "   " },
    nothing: {},
  },
  projects: {
    [NodePath.join(home, "work")]: {
      mcpServers: { zulu: shared, local: { url: `${sites.untyped.url}/x?y=1` } },
    },
    "/elsewhere/project": { mcpServers: { local: { url: `${sites.untyped.url}/x?y=1` } } },
    empty: {},
  },
}).slice(0, -1)},}
`,
);
write(
  ".codex/config.toml",
  `model = "made-up"

[mcp_servers.zulu]
command = "npx"
args = ["-y", "made-up-server", "--x"]
env_vars = ["PASSED", { name = "NAMED", source = "local" }, "ALPHA"]
startup_timeout_sec = 3
[mcp_servers.zulu.env]
ZED = "literal-value"
ALPHA = "\${ALPHA}"

[mcp_servers.remote]
url = "${sites.moved.url}/mcp"
bearer_token_env_var = "REMOTE_TOKEN"
http_headers = { "X-Literal" = "made-up", "authorization" = "plain" }
env_http_headers = { "X-From" = "FROM_ENV", " " = "IGNORED" }

[mcp_servers.disabled]
url = "${sites.elsewhere.url}"
enabled = false
`,
);
write(
  ".cursor/mcp.json",
  JSON.stringify({
    mcpServers: {
      huge: { serverUrl: `${sites.huge.url}/mcp` },
      page: { httpUrl: `${sites.page.url}/mcp` },
      missing: { url: `${sites.missing.url}/mcp` },
      "not a url": { url: "not a url" },
      zulu: shared,
    },
  }),
);
write(".kiro/settings/mcp.json", JSON.stringify({ mcpServers: { kiro: { command: "k" } } }));
write(".gemini/antigravity/mcp_config.json", JSON.stringify({ other: true }));
write(".fx/mcp.json", JSON.stringify({ mcpServers: { fx: { command: "f", type: "stdio" } } }));
// Another Claude home, another Codex home, and one that is switched off.
write("work-claude/.claude.json", JSON.stringify({ mcpServers: { work: { command: "w" } } }));
write("env-codex/config.toml", `[mcp_servers.env]\ncommand = "e"\n`);
write("off-claude/.claude.json", JSON.stringify({ mcpServers: { unseen: { command: "u" } } }));
write("project-claude/.claude.json", JSON.stringify({ mcpServers: { wanted: { command: "p" } } }));

const settings = {
  enableProviderUpdateChecks: false,
  // Neither server then moves project columns into the file, which would rewrite it.
  projectSettingsFolded: true,
  projectSettingsOverrides: {
    "project-1": { providerInstances: { claude_project: { enabled: true } } },
  },
  providerInstances: {
    claudeAgent: { driver: "claudeAgent", config: { binaryPath: NodePath.join(run, "no.exe") } },
    claude_work: {
      driver: "claudeAgent",
      config: { homePath: "~/work-claude", binaryPath: NodePath.join(run, "no.exe") },
    },
    claude_off: {
      driver: "claudeAgent",
      enabled: false,
      environment: [{ name: "CLAUDE_CONFIG_DIR", value: "~/off-claude", sensitive: false }],
    },
    claude_project: {
      driver: "claudeAgent",
      enabled: false,
      environment: [{ name: "CLAUDE_CONFIG_DIR", value: "~/project-claude", sensitive: false }],
    },
    codex: { driver: "codex", config: { binaryPath: NodePath.join(run, "no.exe") } },
    codex_env: {
      driver: "codex",
      environment: [{ name: "CODEX_HOME", value: "~/env-codex", sensitive: false }],
      config: { binaryPath: NodePath.join(run, "no.exe") },
    },
  },
};

async function see(kind: Kind): Promise<unknown> {
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  // A project of its own first, or Node drops the override naming it.
  const first = await start(kind, 0);
  try {
    const socket = await connect(first);
    const made = await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "seed-project-1",
      projectId: "project-1",
      title: "project-1",
      workspaceRoot: NodePath.join(run, `${kind}-project`),
      defaultModelSelection: null,
      createWorkspaceRootIfMissing: true,
    });
    NodeAssert.equal((made.exit as { _tag?: string } | undefined)?._tag, "Success");
    socket.close();
  } finally {
    await first.stop();
  }
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const answer = outcomeOf(await socket.call("tools.agentMcpServers", {}), (value) => value);
    socket.close();
    return answer;
  } finally {
    await server.stop();
  }
}

const node = (await see("node")) as { success?: { servers: Array<Json> } };
const nodeAsked = asked.splice(0).toSorted();
const rust = (await see("rust")) as { success?: { servers: Array<Json> } };
const rustAsked = asked.splice(0).toSorted();
for (const { server } of Object.values(sites)) server.close();

let passed = 0;
let failed = 0;
const check = (name: string, left: unknown, right: unknown) => {
  try {
    NodeAssert.deepStrictEqual(right, left);
    passed += 1;
  } catch {
    failed += 1;
    console.log(`DIFFER  ${name}\n  node=${JSON.stringify(left)}\n  rust=${JSON.stringify(right)}`);
  }
};
const servers = (value: typeof node) => value.success?.servers ?? [];
NodeAssert.ok(servers(node).length > 10, `Node listed too little: ${JSON.stringify(node)}`);
const names = (value: typeof node) => servers(value).map((entry) => entry.name);
check("names in order", names(node), names(rust));
servers(node).forEach((entry, index) => {
  const other = servers(rust)[index] ?? {};
  for (const field of new Set([...Object.keys(entry), ...Object.keys(other)])) {
    check(`${String(entry.name)} [${index}] ${field}`, entry[field], other[field]);
  }
});
check("icon addresses asked", nodeAsked, rustAsked);
console.log(`Agent MCP servers socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
