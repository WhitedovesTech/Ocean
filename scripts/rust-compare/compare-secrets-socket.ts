#!/usr/bin/env node
// Sends recordings to the Node server and the Rust server with speech keys that
// live in a password manager, and compares every reply, what `op` was asked and
// which key reached the provider. `op` and the provider are fakes.
//
//   node scripts/rust-compare/compare-secrets-socket.ts \
//     --rust-bin <ocean-server.exe> --models <folder for the fake host> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { startFakeProviders } from "./fake-speech-providers.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, start, run } = openWorkspace("secrets");
const models = args[args.indexOf("--models") + 1]!;
if (!args.includes("--models")) throw new Error("Pass --models <folder>");
const here = import.meta.dirname;

const programs = NodePath.join(run, "programs");
NodeFS.mkdirSync(programs, { recursive: true });
NodeChildProcess.execFileSync("rustc", [
  "--edition=2024",
  NodePath.join(here, "device-shim.rs"),
  "-o",
  NodePath.join(programs, "op.exe"),
]);

const fake = await startFakeProviders(NodePath.resolve(models));
const pathKey = Object.keys(process.env).find((key) => key.toUpperCase() === "PATH") ?? "PATH";
const logOf = (kind: Kind) => NodePath.join(run, `${kind}-op.log`);
const environment = (kind: Kind): Record<string, string> => ({
  [pathKey]: `${programs}${NodePath.delimiter}${process.env[pathKey]}`,
  FAKE_DEVICES_NODE: process.execPath,
  FAKE_DEVICES_TOOLS: NodePath.join(here, "fake-op.mjs"),
  FAKE_OP_LOG: logOf(kind),
  ...(kind === "node"
    ? {
        NODE_OPTIONS: `--import ${NodeURL.pathToFileURL(NodePath.join(here, "redirect-speech.mjs")).href}`,
        OCEAN_FAKE_PROVIDERS: fake.url,
      }
    : { OCEAN_DEV_SPEECH_ENDPOINT: fake.url }),
});

const vault = (kind: string, account: unknown) => ({
  kind,
  label: "My vault",
  config: { account },
});
const secretProviders = {
  one: vault("one_password", "fake.1password.com"),
  dashed: vault("one_password", "--reveal"),
  other: vault("some_other", "fake.1password.com"),
};
const cases: Array<[name: string, provider: string, reference: string]> = [
  ["read", "one", "op://v/i/good"],
  ["locked", "one", "op://v/i/locked"],
  ["not a key", "one", "op://v/i/spaced"],
  ["empty", "one", "op://v/i/empty"],
  ["not a reference", "one", "op://v"],
  ["account that is a flag", "dashed", "op://v/i/good"],
  ["unknown kind", "other", "op://v/i/good"],
  ["unknown provider", "gone", "op://v/i/good"],
];

// A short, silent recording: the fake provider answers by the key it gets.
const metadata = Buffer.from(
  JSON.stringify({
    speechLanguage: "en",
    speechTranslateToEnglish: false,
    speechCustomWords: [],
    speechRemoveFillerWords: false,
    speechSilenceFiltering: true,
  }),
);
const head = Buffer.alloc(4);
head.writeUInt32LE(metadata.length + 0x8000_0000);
const recording = Buffer.concat([head, metadata, Buffer.alloc(3_200)]);

type Results = Array<readonly [name: string, value: unknown]>;

async function scenario(kind: Kind) {
  const results: Results = [];
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  // The server makes its own data folder, then the settings go in.
  await (await start(kind, 0, [], environment(kind))).stop();
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({ secretProviders }, null, 2),
  );
  const server = await start(kind, 0, [], environment(kind));
  try {
    const call = async (path: string, body?: Buffer | Json) => {
      const bytes = Buffer.isBuffer(body);
      fake.seen.length = 0;
      const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
        method: body === undefined ? "GET" : "POST",
        headers: {
          cookie: server.cookie,
          ...(body === undefined
            ? {}
            : { "content-type": bytes ? "application/octet-stream" : "application/json" }),
        },
        ...(body === undefined
          ? {}
          : { body: bytes ? new Uint8Array(body) : JSON.stringify(body) }),
      });
      const reply = await response.text();
      // Field by field; an error's trace id differs on every request.
      const text = reply.startsWith("{")
        ? Object.entries(JSON.parse(reply) as Json)
            .filter(([name]) => name !== "traceId")
            .toSorted(([a], [b]) => a.localeCompare(b))
        : reply;
      return { status: response.status, body: text, provider: [...fake.seen] };
    };
    for (const [name, provider, reference] of cases) {
      results.push([
        `save ${name}`,
        await call("/api/voice/cloud/openai/key", { key: { provider, reference } }),
      ]);
      results.push([`use ${name}`, await call("/api/voice/cloud/openai/transcribe", recording)]);
    }
    results.push(["keys", await call("/api/voice/cloud/keys")]);
  } finally {
    await server.stop();
  }
  results.push([
    "op was asked",
    NodeFS.existsSync(logOf(kind)) ? NodeFS.readFileSync(logOf(kind), "utf8").split("\n") : [],
  ]);
  return results;
}

const node = await scenario("node");
const rust = await scenario("rust");
fake.close();

/** Matches only the new `gemini: false` entry Rust adds to `/api/voice/cloud/keys`. */
function isOnlyGeminiKey(
  nodeEntry: readonly [string, unknown],
  rustEntry: readonly [string, unknown],
): boolean {
  if (nodeEntry[0] !== "keys" || rustEntry[0] !== "keys") return false;
  const n = nodeEntry[1] as { status?: unknown; body?: unknown; provider?: unknown };
  const r = rustEntry[1] as { status?: unknown; body?: unknown; provider?: unknown };
  if (n?.status !== r?.status || JSON.stringify(n?.provider) !== JSON.stringify(r?.provider)) {
    return false;
  }
  if (!Array.isArray(n?.body) || !Array.isArray(r?.body)) return false;
  const expected = [...n.body, ["gemini", false]].toSorted((a, b) =>
    String((a as [string])[0]).localeCompare(String((b as [string])[0])),
  );
  return JSON.stringify(expected) === JSON.stringify(r.body);
}

let same = 0;
let known = 0;
const different: string[] = [];
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const n = node[index];
  const r = rust[index];
  const a = JSON.stringify(n);
  const b = JSON.stringify(r);
  if (a === b) same++;
  else if (n && r && isOnlyGeminiKey(n, r)) {
    known++;
    console.log(
      'KNOWN DIFFERENCE (1): Rust also reports ["gemini", false] in /api/voice/cloud/keys',
    );
  } else different.push(`node ${a}\nrust ${b}`);
}
for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 200));
console.log(
  `\n${same} identical, ${known} known, ${different.length} different (details in ${run})`,
);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
