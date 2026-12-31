#!/usr/bin/env node
// Lists the configured MCP servers through both servers. Only servers that run
// as commands, or that the gateway never asks (plain http elsewhere), are
// configured: the Rust server has no sign-in of its own to check the others.
//
//   node scripts/rust-compare/compare-mcp-gateway-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf } = openWorkspace("mcp-gateway");

const command = (name: string, ...args: string[]) => ({
  enabled: true,
  transport: { type: "stdio", command: name, args },
});
const plain = (url: string) => ({ enabled: true, transport: { type: "http", url } });

const settings = {
  enableProviderUpdateChecks: false,
  mcpServers: {
    zeta: command("made-up-server", "--flag"),
    alpha: { ...command("made-up-other"), enabled: false },
    beta: plain("http://example.invalid/mcp"),
    credentials: plain("https://user:pass@example.invalid/mcp"),
  },
  projectSettingsOverrides: {
    "project-1": {
      mcpServers: {
        mine: command("made-up-server"),
        zeta: { enabled: false },
      },
    },
  },
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

async function see(kind: Kind): Promise<Record<string, unknown>> {
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const seen: Record<string, unknown> = {};
    const call = async (name: string, method: string, payload: Json) => {
      seen[name] = outcomeOf(await socket.call(method, payload), (value) => value);
    };
    await call("the environment's servers", "mcpGateway.servers", {});
    await call("a project's servers", "mcpGateway.servers", { projectId: "project-1" });
    await call("a project without any", "mcpGateway.servers", { projectId: "project-2" });
    await call("their icons", "mcpGateway.serverIcons", {});
    socket.close();
    return seen;
  } finally {
    await server.stop();
  }
}

const node = await see("node");
const rust = await see("rust");
let passed = 0;
let failed = 0;
for (const name of Object.keys(node)) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])}\n  rust=${JSON.stringify(rust[name])}`,
    );
  }
}
console.log(`MCP gateway list socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
