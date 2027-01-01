#!/usr/bin/env node
// Asks the Node server and the Rust server to clean up transcripts, and
// compares each reply and what each model program was given. Codex and Claude
// are the fake provider: no account, no network.
//
//   node scripts/rust-compare/compare-cleanup-socket.ts \
//     --rust-bin <ocean-server.exe> --fake <fake_provider.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, connect, start, run, restrictedCookie } = openWorkspace("cleanup");
const built = args[args.indexOf("--fake") + 1]!;
if (!args.includes("--fake") || !NodeFS.existsSync(built))
  throw new Error("Pass --fake <fake_provider.exe>");
// Settings may only name a program the comparison made.
const fake = NodePath.join(run, "fake_provider.exe");
NodeFS.copyFileSync(built, fake);

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");
const logOf = (kind: Kind) => NodePath.join(run, `${kind}.log`);

/** An extra Codex instance whose program answers in its own way. */
const instance = (environment: Record<string, string>, enabled = true) => ({
  driver: "codex",
  enabled,
  config: { binaryPath: fake },
  environment: Object.entries(environment).map(([name, value]) => ({ name, value })),
});
const settings = {
  providers: { codex: { binaryPath: fake }, claudeAgent: { binaryPath: fake } },
  providerInstances: {
    broken: instance({ OCEAN_FAKE_EXIT: "1", OCEAN_FAKE_REPLY: "made-up failure" }),
    blank: instance({ OCEAN_FAKE_REPLY: '{"transcription":"   "}' }),
    garbled: instance({ OCEAN_FAKE_REPLY: "not json" }),
    off: instance({}, false),
  },
};

const body = (changes: Json = {}, options: Json = {}) => ({
  transcript: "um so open the oh shun settings, sorry, the profile",
  draft: { text: "Please ", selection: { start: 7, end: 7 } },
  options: {
    speechCustomWords: [{ term: "Ocean", aliases: ["oh shun"] }],
    speechPostProcessingPrompt: { mode: "default", customInstructions: "" },
    ...options,
  },
  ...changes,
});

type Results = Array<readonly [name: string, value: unknown]>;

/** What the programs were given, without the folders each run invents. */
function calls(kind: Kind) {
  if (!NodeFS.existsSync(logOf(kind))) return [];
  return NodeFS.readFileSync(logOf(kind), "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line) as { args: string[]; cwd: string; schema: string | null })
    .filter((entry) => entry.args.includes("exec") || entry.args.includes("-p"))
    .map((entry) => ({
      ...entry,
      args: entry.args.map((arg, index) =>
        ["--output-schema", "--output-last-message"].includes(entry.args[index - 1] ?? "")
          ? "<scratch>"
          : arg,
      ),
      cwd: NodePath.basename(entry.cwd).startsWith("ocean-voice-cleanup-")
        ? "<cleanup folder>"
        : entry.cwd,
      schema: entry.schema === null ? null : JSON.parse(entry.schema),
    }));
}

async function scenario(kind: Kind) {
  const results: Results = [];
  const env = {
    OCEAN_FAKE_LOG: logOf(kind),
    OCEAN_FAKE_REPLY: '{"transcription":"  Open the oh shun profile.  "}',
    CODEX_HOME: NodePath.join(run, "codex-home"),
    CLAUDE_CONFIG_DIR: NodePath.join(run, "claude-home"),
  };
  // The server makes its own data folder, then the settings go in.
  await (await start(kind, 0, [], env)).stop();
  NodeFS.writeFileSync(
    NodePath.join(stateOf(kind), "settings.json"),
    JSON.stringify(settings, null, 2),
  );
  const server = await start(kind, 0, [], env);
  try {
    const owner = await connect(server);
    const readerCookie = await restrictedCookie(server, ["orchestration:read"]);
    const post = async (
      name: string,
      payload: unknown,
      headers: Record<string, string> = {},
      raw = false,
    ) => {
      const response = await fetch(`http://127.0.0.1:${server.port}/api/voice/post-process`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie: server.cookie, ...headers },
        body: raw ? String(payload) : JSON.stringify(payload),
      });
      const text = await response.text();
      let reply: unknown = text;
      try {
        const parsed = JSON.parse(text) as Json;
        delete parsed.traceId;
        reply = Object.fromEntries(
          Object.entries(parsed).toSorted(([a], [b]) => a.localeCompare(b)),
        );
      } catch {
        // Not JSON: compared as text.
      }
      results.push([name, { status: response.status, reply }]);
    };
    const choose = async (name: string, selection: Json | null) => {
      const reply = await owner.call("server.updateSettings", {
        patch: { speechPostProcessingModelSelection: selection },
      });
      results.push([`choose ${name}`, (reply.exit as Json | undefined)?._tag ?? null]);
    };

    await post("default model", body());
    await post(
      "custom instructions",
      body(
        {},
        {
          speechPostProcessingPrompt: { mode: "custom", customInstructions: "  Be brief.  " },
          speechCorrectionWord: ' "sorry" ',
        },
      ),
    );
    await post(
      "custom left blank",
      body({}, { speechPostProcessingPrompt: { mode: "custom", customInstructions: "  " } }),
    );
    await post(
      "replaces a selection",
      body({ draft: { text: "Fix the 😀 old words now", selection: { start: 8.9, end: 17.2 } } }),
    );
    await post(
      "selection out of range",
      body({ draft: { text: "short", selection: { start: -4, end: 900 } } }),
    );
    await post(
      "selection reversed",
      body({ draft: { text: "short", selection: { start: 4, end: 1 } } }),
    );
    await post("nothing said", body({ transcript: " \n " }));

    await choose("claude", { instanceId: "claudeAgent", model: "claude-haiku-4-5" });
    await post("claude", body());
    await choose("broken", { instanceId: "broken", model: "gpt-6-luna" });
    await post("program fails", body());
    await choose("blank", { instanceId: "blank", model: "gpt-6-luna" });
    await post("blank reply", body());
    await choose("garbled", { instanceId: "garbled", model: "gpt-6-luna" });
    await post("unreadable reply", body());
    await choose("off", { instanceId: "off", model: "gpt-6-luna" });
    await post("chosen one is off", body());
    await choose("unknown", { instanceId: "nope", model: "gpt-6-luna" });
    await post("chosen one is unknown", body());

    await post("reader", body(), { cookie: readerCookie });
    await post("signed out", body(), { cookie: "none=1" });
    await post("no draft", body({ draft: undefined }));
    await post(
      "bad mode",
      body({}, { speechPostProcessingPrompt: { mode: "x", customInstructions: "" } }),
    );
    await post("long transcript", body({ transcript: "a".repeat(100_001) }));
    await post("long cue", body({}, { speechCorrectionWord: "a".repeat(51) }));
    await post("duplicate words", body({}, { speechCustomWords: [{ term: "a", aliases: ["A"] }] }));
    await post("not json", "{", {}, true);
    await post("wrong type", body(), { "content-type": "text/plain" });
    owner.close();
  } finally {
    await server.stop();
  }
  results.push(["programs were given", calls(kind)]);
  return results;
}

const node = await scenario("node");
const rust = await scenario("rust");

let same = 0;
const different: string[] = [];
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const a = JSON.stringify(node[index]);
  const b = JSON.stringify(rust[index]);
  if (a === b) same++;
  else different.push(`node ${a?.slice(0, 900)}\nrust ${b?.slice(0, 900)}`);
}
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
