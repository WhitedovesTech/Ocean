#!/usr/bin/env node
// Runs both servers on the same hand-written `settings.json` and the same saves,
// and compares the file byte for byte after the load and after each save, the
// secrets moved out of it, and the order a client is sent its instances in.
//
//   node scripts/rust-compare/compare-settings-file-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf, sleep } = openWorkspace("settings-file");

// Every agent stays off; a saved program path only fails.
const program = NodePath.join(run, "saved-agent.cmd");
NodeFS.writeFileSync(program, "@echo off\r\nexit /b 1\r\n");
const off = {
  codex: { driver: "codex", enabled: false },
  claudeAgent: { driver: "claudeAgent", enabled: false },
};

const folders = Object.fromEntries(
  ["live", "deleted", "cleanup", "removed"].map((name) => {
    const folder = NodePath.join(run, "projects", name);
    NodeFS.mkdirSync(folder, { recursive: true });
    return [name, folder];
  }),
);

/** Settings as a person might leave them: keys in any order, secrets written in. */
const written = {
  zzUnknownToThisBuild: { kept: false },
  usageLimitSources: {
    second: { url: "http://127.0.0.1:2", kind: "cliproxy", managementKey: "inline-usage-key" },
    first: { label: " Spaced ", kind: "cliproxy", url: "http://127.0.0.1:1", extra: 1 },
  },
  providerInstances: {
    zeta: {
      config: { homePath: "", binaryPath: program, extra: { z: 1, a: 2 }, "10": "ten", "2": "two" },
      enabled: false,
      driver: "codex",
      unknownHere: true,
      displayName: "  Zeta  ",
      environment: [
        { sensitive: true, value: "inline-env-value", name: "B_TOKEN" },
        { name: "A_PLAIN", value: "plain" },
      ],
    },
    antigravity: { driver: "antigravity", enabled: false, config: { apiKey: "inline-api-key" } },
    opencode: {
      driver: "opencode",
      enabled: false,
      config: { serverPassword: "inline-password", serverUrl: "http://127.0.0.1:9" },
    },
    beside: { driver: "codex", enabled: false, binaryPath: program },
    ...off,
  },
  observability: { otlpMetricsUrl: "", junk: 1, otlpTracesUrl: "" },
  sourceControlHosts: {
    github: { tokens: { " GitHub.Example ": "inline-github-token", "a.example": "other-token" } },
    gitcafe: { token: "inline-gitcafe-token" },
  },
  bitbucket: { email: "someone@example.invalid", apiToken: "\u2022\u2022\u2022\u2022\u2022\u2022" },
  cloudSpeechCredentials: { openai: "inline-voice-key", gemini: "" },
  projectSettingsOverrides: {
    "p-never": { defaultAutoPull: true },
    "p-deleted": { defaultAutoPull: true },
    "p-cleanup": { defaultAutoPull: true, worktreeCleanup: { mode: "off" } },
    "p-live": {
      unknownOverride: 1,
      defaultThreadEnvMode: "worktree",
      defaultModelSelection: {
        provider: "codex",
        model: " gpt-test ",
        options: { effort: "high" },
      },
    },
    "p-removed": { defaultAutoPull: false },
  },
  mcpServers: {
    zed: { args: ["-y"], command: "zed-server", env: { TOKEN: "as-written" } },
    abc: { url: "http://127.0.0.1:3/mcp", headers: { Authorization: "as-written-header" } },
    typed: {
      transport: {
        env: [{ name: "N", value: "typed-value", sensitive: true }],
        command: "c",
        type: "stdio",
      },
    },
    lost: {
      transport: {
        type: "stdio",
        command: "c",
        env: [{ name: "GONE", value: "", sensitive: true, valueRedacted: true }],
      },
    },
  },
  defaultThreadEnvMode: "worktree",
  storageCleanup: { logsAfterDays: 3, worktreeOnMerge: false },
  defaultModelSelection: { model: "gpt-test", instanceId: "zeta", provider: "ignored" },
  compactIdleThreads: true,
  responseStreamingMode: "token",
};

const SAVES: ReadonlyArray<readonly [name: string, payload: Json]> = [
  ["a plain switch", { patch: { defaultAutoPull: true } }],
  ["a switch back to its default", { patch: { defaultAutoPull: false } }],
  [
    "a new instance",
    {
      patch: {},
      providerInstanceMutation: {
        operation: "create",
        instanceId: "aardvark",
        instance: {
          driver: "codex",
          enabled: false,
          config: { homePath: "", enabled: false, binaryPath: program },
          displayName: " Aardvark ",
        },
      },
    },
  ],
  [
    "an instance saved again",
    {
      patch: {},
      providerInstanceMutation: {
        operation: "upsert",
        instanceId: "zeta",
        instance: {
          displayName: "Zeta",
          driver: "codex",
          enabled: false,
          config: { binaryPath: program, homePath: "" },
          environment: [{ name: "B_TOKEN", value: "", sensitive: true, valueRedacted: true }],
        },
      },
    },
  ],
  [
    "a new MCP server with a secret",
    {
      patch: {
        mcpServers: {
          made: {
            transport: {
              type: "stdio",
              command: "made",
              args: [],
              env: [{ name: "KEY", value: "patched-secret", sensitive: true }],
            },
          },
        },
      },
    },
  ],
  [
    "a price",
    {
      patch: {
        usagePriceOverrides: {
          "some-model": { inputCostPerMillionTokens: 0.000001, outputCostPerMillionTokens: 3 },
        },
      },
    },
  ],
  [
    "a project's override",
    { patch: { projectSettingsOverrides: { "p-live": { defaultAutoPull: true } } } },
  ],
  [
    "an instance removed",
    { patch: {}, providerInstanceMutation: { operation: "remove", instanceId: "aardvark" } },
  ],
];

const stateOf = (kind: Kind) =>
  kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");

/** Every secret in the store, by name. */
function secrets(state: string) {
  const folder = NodePath.join(state, "secrets");
  if (!NodeFS.existsSync(folder)) return {};
  return Object.fromEntries(
    NodeFS.readdirSync(folder)
      // A server also makes keys of its own, which no settings name.
      .filter((name) =>
        /^(provider-|source-control-|usage-|voice-cloud-|mcp-(env|project)-|bitbucket-)/.test(name),
      )
      .sort()
      .map((name) => [name, NodeFS.readFileSync(NodePath.join(folder, name), "utf8")]),
  );
}

async function see(kind: Kind) {
  const state = stateOf(kind);
  const file = NodePath.join(state, "settings.json");
  const read = () => NodeFS.readFileSync(file, "utf8");
  const seen: Array<readonly [string, unknown]> = [];
  let commands = 0;

  const mutate = (socket: Awaited<ReturnType<typeof connect>>, mutation: Json) =>
    socket.call("projects.mutate", { commandId: `c${++commands}`, ...mutation });

  // The first start makes the database the projects live in.
  const first = await start(kind, 0);
  {
    const socket = await connect(first);
    for (const [name, folder] of Object.entries(folders)) {
      await mutate(socket, {
        type: "project.create",
        projectId: `p-${name}`,
        title: name,
        workspaceRoot: folder,
        defaultModelSelection: null,
      });
    }
    for (const name of ["deleted", "cleanup"]) {
      await mutate(socket, { type: "project.delete", projectId: `p-${name}` });
    }
    socket.close();
  }
  await first.stop();

  // What an older build left: a secret under its old name.
  NodeFS.mkdirSync(NodePath.join(state, "secrets"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "secrets", "bitbucket-api-token.bin"), "old-token");
  const projectFolded = { ...written, projectSettingsFolded: true };
  NodeFS.writeFileSync(file, `// kept until something is saved\n${JSON.stringify(projectFolded)}`);

  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const sent = async () => {
      const reply = outcomeOf(await socket.call("server.getSettings", {}), (value) => value) as {
        success: Record<string, Record<string, unknown>>;
      };
      NodeAssert.ok(reply.success, `${kind} did not answer server.getSettings`);
      return {
        order: {
          instances: Object.keys(reply.success.providerInstances ?? {}),
          servers: Object.keys(reply.success.mcpServers ?? {}),
          sources: Object.keys(reply.success.usageLimitSources ?? {}),
        },
      };
    };
    seen.push(["load: order sent", await sent()]);
    // Node's startup sweep runs beside its first replies.
    await sleep(2_000);
    seen.push(["load: file", read()]);
    seen.push(["load: secrets", secrets(state)]);

    for (const [name, payload] of SAVES) {
      const answer = await socket.call("server.updateSettings", payload);
      const reply = outcomeOf(answer, () => "saved");
      if (process.env.DEBUG_RUST && (answer.exit as Json)._tag !== "Success") {
        console.log(JSON.stringify(answer).slice(0, 3000), server.output().slice(-3000));
      }
      NodeAssert.deepStrictEqual(reply, { success: "saved" }, `${kind} refused ${name}`);
      seen.push([`${name}: file`, read()]);
      seen.push([`${name}: secrets`, secrets(state)]);
      seen.push([`${name}: order sent`, await sent()]);
    }

    for (const name of ["removed", "live"]) {
      await mutate(socket, { type: "project.delete", projectId: `p-${name}` });
      await sleep(1_500);
      seen.push([`project ${name} deleted: file`, read()]);
    }

    // Written by hand while the server runs.
    const edited = JSON.parse(read()) as Record<string, Json>;
    edited.textGenerators = {
      mine: {
        apiKey: "typed-while-running",
        kind: "openaiCompatible",
        baseUrl: "http://127.0.0.1:4",
      },
    };
    const typed = JSON.stringify(edited);
    NodeFS.writeFileSync(file, typed);
    const deadline = Date.now() + 15_000;
    while (read() === typed && Date.now() < deadline) await sleep(100);
    await sleep(500);
    seen.push(["a secret typed into the running server's file: file", read()]);
    seen.push(["a secret typed into the running server's file: secrets", secrets(state)]);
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
for (const [index, [name, expected]] of node.entries()) {
  const actual = rust[index]?.[1];
  try {
    NodeAssert.deepStrictEqual(actual, expected);
    passed += 1;
    console.log(`SAME    ${name}`);
  } catch {
    failed += 1;
    // Only made-up values are in these files.
    console.log(`DIFFER  ${name}`);
    const text = (value: unknown) =>
      typeof value === "string" ? value.split("\n") : JSON.stringify(value, null, 1).split("\n");
    const [a, b] = [text(expected), text(actual)];
    const at = a.findIndex((line, i) => line !== b[i]);
    const from = Math.max(0, (at === -1 ? a.length : at) - 2);
    console.log(`  node: ${a.slice(from, from + 14).join("\n        ")}`);
    console.log(`  rust: ${b.slice(from, from + 14).join("\n        ")}`);
  }
}
NodeAssert.equal(rust.length, node.length);

// Node rewrites the entries of agents only it runs; this server keeps them as
// written, lists them as unavailable, and takes a client's change to one.
const others = {
  legacyCursor: { driver: "cursor", enabled: false, displayName: "Cursor", binaryPath: program },
  mine: {
    extraKey: { kept: true },
    displayName: "  Kiro  ",
    config: { z: 1, a: 2 },
    driver: "kiro",
    enabled: false,
  },
};
{
  const state = stateOf("rust");
  const file = NodePath.join(state, "settings.json");
  NodeFS.writeFileSync(
    file,
    JSON.stringify({ providerInstances: { ...off, ...others }, projectSettingsFolded: true }),
  );
  const server = await start("rust", 0);
  try {
    const socket = await connect(server);
    const rows = async () => {
      const reply = outcomeOf(await socket.call("server.getConfig", {}), (value) => value) as {
        success: { providers: Array<Json> };
      };
      return reply.success.providers;
    };
    const entries = () =>
      JSON.stringify(
        Object.fromEntries(
          Object.keys(others).map((id) => [
            id,
            (JSON.parse(NodeFS.readFileSync(file, "utf8")) as Record<string, Json>)
              .providerInstances![id],
          ]),
        ),
      );
    const save = (payload: Json) => socket.call("server.updateSettings", payload);
    const check = (name: string, run: () => void) => {
      try {
        run();
        passed += 1;
        console.log(`PASS    ${name}`);
      } catch (error) {
        failed += 1;
        console.log(`FAIL    ${name}\n  ${String(error).slice(0, 800)}`);
      }
    };
    await save({ patch: { defaultAutoPull: true } });
    check("other agents stay as written after a save", () =>
      NodeAssert.equal(entries(), JSON.stringify(others)),
    );
    const listed = await rows();
    check("other agents are listed as unavailable", () =>
      NodeAssert.deepStrictEqual(
        listed
          .filter((row) => row.availability === "unavailable")
          .map((row) => [row.instanceId, row.driver, row.displayName, row.status]),
        [
          ["legacyCursor", "cursor", "Cursor", "disabled"],
          ["mine", "kiro", "Kiro", "disabled"],
        ],
      ),
    );
    const changed = { ...others.mine, enabled: true };
    await save({
      patch: {},
      providerInstanceMutation: { operation: "upsert", instanceId: "mine", instance: changed },
    });
    check("a change to one of them is saved, the rest stay", () => {
      const now = JSON.parse(entries()) as Record<string, Json>;
      NodeAssert.equal(now.mine!.enabled, true);
      NodeAssert.equal(JSON.stringify(now.legacyCursor), JSON.stringify(others.legacyCursor));
    });
    socket.close();
  } finally {
    await server.stop();
  }
}
console.log(`Settings file socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
