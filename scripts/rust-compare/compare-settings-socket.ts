#!/usr/bin/env node
// Gives the Node server and the Rust server the same settings file and compares
// what a client decodes from what each sends, secrets hidden. The contract fills
// the defaults Node writes out and Rust leaves off.
//
//   node scripts/rust-compare/compare-settings-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { ServerSettings } from "@ocean/contracts";
import * as Schema from "effect/Schema";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args } = openWorkspace("settings");
const decode = Schema.decodeUnknownSync(ServerSettings);
const encode = Schema.encodeSync(ServerSettings);

const settings: Json = {
  projectSettingsFolded: true,
  defaultTheme: "ocean",
  environmentName: "compare",
  defaultModelSelection: { instanceId: "codex", model: "a-model" },
  cloudSpeechCredentials: {
    openai: "secret-speech",
    elevenlabs: { provider: "op", reference: "op://vault/item/field" },
  },
  secretProviders: {
    op: { kind: "one_password", label: "Passwords", config: { account: "my-team" } },
    later: { kind: "later_kind", label: "Later", config: { token: "secret-later-kind" } },
  },
  usageLimitSources: {
    proxy: {
      kind: "cliproxy",
      url: "http://127.0.0.1:1",
      managementKey: "secret-proxy",
    },
    web: { kind: "http", url: "http://127.0.0.1:2/usage" },
  },
  providerInstances: {
    future: {
      driver: "futureDriver",
      config: { region: "a-region", nested: { apiKey: "secret-future" } },
      environment: [{ name: "TOKEN", value: "secret-future-variable", sensitive: true }],
    },
    codex: { driver: "codex", enabled: true, config: { homePath: "codex-home" } },
    open: {
      driver: "opencode",
      config: { serverUrl: "http://127.0.0.1:1", serverPassword: "secret-password" },
      environment: [
        { name: "PUBLIC_FLAG", value: "visible", sensitive: false },
        { name: "TOKEN", value: "secret-variable", sensitive: true },
      ],
    },
  },
  mcpServers: {
    files: {
      transport: {
        type: "stdio",
        command: "a-command",
        args: ["one"],
        env: [{ name: "KEY", value: "secret-env", sensitive: true }],
      },
    },
  },
  projectSettingsOverrides: {
    "project-1": {
      branchNamePrefix: "prefix",
      providerInstances: { codex: { enabled: false } },
      mcpServers: {
        web: {
          transport: {
            type: "http",
            url: "https://mcp.example.invalid/mcp",
            headers: [{ name: "Authorization", value: "secret-header", sensitive: true }],
          },
        },
      },
    },
  },
  sourceControlHosts: {
    github: { tokens: { "example.invalid": "secret-github" } },
    bitbucket: { email: "someone@example.invalid", apiToken: "secret-bitbucket" },
  },
  observability: { otlpTracesUrl: "http://user:secret-otlp@127.0.0.1:1/v1/traces" },
};

/** Clients that did and did not negotiate the newer setting shapes. */
const CLIENTS = {
  old: "",
  new: "&clientCapabilities=settingsSecretReferences,httpUsageLimitSources",
};
type Client = keyof typeof CLIENTS;
type Replies = Record<Client, { get: Json; config: Json }>;

async function read(kind: Kind, port: number, folder: string, extra: string[]): Promise<Replies> {
  NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(folder, "settings.json"), JSON.stringify(settings));
  const server = await start(kind, port, extra);
  try {
    const replies = {} as Replies;
    for (const [client, query] of Object.entries(CLIENTS)) {
      const socket = await connect(server, server.cookie, query);
      const value = async (tag: string) => {
        const reply = await socket.call(tag, {});
        const exit = reply.exit as { _tag: string; value?: Json };
        if (exit._tag !== "Success" || !exit.value) throw new Error(JSON.stringify(reply));
        return exit.value;
      };
      replies[client as Client] = {
        get: await value("server.getSettings"),
        config: (await value("server.getConfig")).settings as Json,
      };
      socket.close();
    }
    return replies;
  } finally {
    await server.stop();
  }
}

const sorted = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => [key, sorted(entry)]),
  );
};

const nodeState = NodePath.join(run, "node", "userdata");
const decoded = (value: Json) => encode(decode(value)) as Json;
// Node keeps overrides only for projects it has, so give it the one they name.
const setup = await start("node", 4975);
try {
  const socket = await connect(setup);
  const reply = await socket.call("projects.mutate", {
    type: "project.create",
    commandId: "command-1",
    projectId: "project-1",
    title: "Compare",
    workspaceRoot: run,
  });
  if ((reply.exit as Json)._tag !== "Success") throw new Error(JSON.stringify(reply));
  socket.close();
} finally {
  await setup.stop();
}
const node = await read("node", 4975, nodeState, []);
// The Rust server reads an input folder: the settings as written, and a database.
const input = NodePath.join(run, "input");
NodeFS.mkdirSync(input, { recursive: true });
// Node was stopped, so its latest writes may still be in the write-ahead log.
for (const name of ["statev2.sqlite", "statev2.sqlite-wal"]) {
  const from = NodePath.join(nodeState, name);
  if (NodeFS.existsSync(from)) NodeFS.copyFileSync(from, NodePath.join(input, name));
}
const rust = await read("rust", 4976, input, ["--db", NodePath.join(input, "statev2.sqlite")]);

/**
 * Where Node sends text of a driver it does not know, Rust sends the marker:
 * nothing says which of it is secret.
 */
const MARKER = "\u2022".repeat(6);
const masked = (value: unknown): unknown =>
  typeof value === "string"
    ? value && MARKER
    : Array.isArray(value)
      ? value.map(masked)
      : value && typeof value === "object"
        ? Object.fromEntries(Object.entries(value).map(([k, v]) => [k, masked(v)]))
        : value;

let passed = 0;
let failed = 0;
const check = (name: string, expected: unknown, actual: unknown) => {
  const a = JSON.stringify(sorted(expected));
  const b = JSON.stringify(sorted(actual));
  if (a === b) {
    passed++;
    console.log(args.includes("--show") ? `PASS ${name} ${b}` : `PASS ${name}`);
  } else {
    failed++;
    console.log(`FAIL ${name}\n  node=${a}\n  rust=${b}`);
  }
};
for (const client of Object.keys(CLIENTS) as Client[]) {
  for (const method of ["get", "config"] as const) {
    const expected = decoded(node[client][method]);
    const future = (expected.providerInstances as Record<string, Json>).future!;
    future.config = masked(future.config);
    const actual = decoded(rust[client][method]);
    for (const key of Object.keys(settings)) {
      check(`${client} ${method} ${key}`, expected[key], actual[key]);
    }
  }
}
const leaked = JSON.stringify(rust).match(/secret-[a-z-]+/g);
if (leaked) {
  failed++;
  console.log(`FAIL secrets sent: ${[...new Set(leaked)].join(", ")}`);
}
console.log(`\nSettings socket comparison: ${passed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
