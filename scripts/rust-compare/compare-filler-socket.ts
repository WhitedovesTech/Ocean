#!/usr/bin/env node
// Transcribes one spoken clip on the Node server and the Rust server with the
// real tiny speech model and the real English cleanup tagger, as WAV samples and
// as M4A through ffmpeg, and compares the text. Nothing is downloaded or sent:
// the files are given.
//
//   node scripts/rust-compare/compare-filler-socket.ts --rust-bin <ocean-server.exe> \
//     --models <folder with moonshine-tiny and Silero> --tagger <folder holding tagger-3> \
//     --speech <16 kHz mono PCM16 WAV> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, start, run, sleep } = openWorkspace("filler");
const argument = (name: string) => {
  const value = args[args.indexOf(name) + 1];
  if (!args.includes(name) || !value) throw new Error(`Pass ${name}`);
  return NodePath.resolve(value);
};
const models = argument("--models");
const tagger = argument("--tagger");
const speech = NodeFS.readFileSync(argument("--speech")).subarray(44);

// The clip as a phone would send it, with the index after the sound.
const m4aFile = NodePath.join(run, "clip.m4a");
NodeChildProcess.execFileSync(
  "ffmpeg",
  [
    "-v",
    "error",
    "-f",
    "s16le",
    "-ar",
    "16000",
    "-ac",
    "1",
    "-i",
    "pipe:0",
    "-c:a",
    "aac",
    "-b:a",
    "64k",
    m4aFile,
  ],
  { input: speech },
);
const m4a = NodeFS.readFileSync(m4aFile);

const PCM16 = 0x8000_0000;
const M4A = 0x4000_0000;
function upload(options: Json, audio: Buffer = speech, flag = PCM16) {
  const metadata = Buffer.from(
    JSON.stringify({
      speechLanguage: "en",
      speechTranslateToEnglish: false,
      speechCustomWords: [],
      speechSilenceFiltering: true,
      ...options,
    }),
  );
  const head = Buffer.alloc(4);
  head.writeUInt32LE(metadata.length + flag);
  return Buffer.concat([head, metadata, audio]);
}

type Results = Array<readonly [name: string, value: unknown]>;
const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");
const env = {
  OCEAN_SPEECH_WORKER: NodePath.resolve("apps", "server", "dist", "bin.mjs"),
  OCEAN_SPEECH_NODE: process.execPath,
};

/**
 * A machine without ffmpeg: the search path holds Windows' own folder only.
 * Checked on the Rust server alone, because the Node server adds the path it
 * reads from the registry and still finds ffmpeg.
 */
/**
 * One M4A recording for a server started with almost nothing on PATH. Each
 * rebuilds PATH from the registry, so whether ffmpeg is found must agree.
 */
async function withBarePath(kind: Kind) {
  const key = Object.keys(process.env).find((name) => name.toUpperCase() === "PATH") ?? "PATH";
  await (await start(kind, 0, [], env)).stop();
  const server = await start(kind, 0, [], {
    ...env,
    [key]: NodePath.join(process.env.SystemRoot ?? "C:/Windows", "System32"),
  });
  try {
    await fetch(`http://127.0.0.1:${server.port}/api/voice/models/link`, {
      method: "POST",
      headers: { "content-type": "application/json", cookie: server.cookie },
      body: JSON.stringify({ path: models }),
    });
    await fetch(`http://127.0.0.1:${server.port}/api/voice/models/select`, {
      method: "POST",
      headers: { "content-type": "application/json", cookie: server.cookie },
      body: JSON.stringify({ modelId: "handy-computer/moonshine-tiny-gguf" }),
    });
    const response = await fetch(`http://127.0.0.1:${server.port}/api/voice/transcribe`, {
      method: "POST",
      headers: { cookie: server.cookie, "content-type": "application/octet-stream" },
      body: new Uint8Array(upload({ speechRemoveFillerWords: false }, m4a, M4A)),
    });
    const body = (await response.text()).replace(/"traceId":"[^"]+"/, "");
    return { status: response.status, body };
  } finally {
    await server.stop();
  }
}

async function scenario(kind: Kind) {
  const results: Results = [];
  // The server makes its own data folder, then the tagger goes in.
  await (await start(kind, 0, [], env)).stop();
  NodeFS.cpSync(tagger, NodePath.join(stateOf(kind), "speech", "cleanup"), { recursive: true });
  const server = await start(kind, 0, [], env);
  try {
    const call = async (path: string, body?: Buffer | Json) => {
      const bytes = Buffer.isBuffer(body);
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
      const text = await response.text();
      return { status: response.status, body: text };
    };
    const ok = async (path: string, body?: Json) => {
      const reply = await call(path, body);
      if (reply.status !== 200) throw new Error(`${path}: ${reply.status} ${reply.body}`);
    };
    await ok("/api/voice/models/link", { path: models });
    await ok("/api/voice/models/select", { modelId: "handy-computer/moonshine-tiny-gguf" });

    const transcribe = async (name: string, options: Json, audio?: Buffer, flag?: number) => {
      const reply = await call("/api/voice/transcribe", upload(options, audio, flag));
      // An error's trace id differs on every request.
      results.push([name, { ...reply, body: reply.body.replace(/"traceId":"[^"]+"/, "") }]);
    };
    const heard = { speechRemoveFillerWords: false };
    await transcribe("m4a", heard, m4a, M4A);
    await transcribe("m4a cut short", heard, m4a.subarray(0, m4a.length / 2), M4A);
    await transcribe(
      "m4a header only",
      heard,
      Buffer.from("\0\0\0\u0018ftypM4A and some audio", "latin1"),
      M4A,
    );
    await transcribe("sound sent as m4a", heard, speech, M4A);
    await transcribe("as heard", { speechRemoveFillerWords: false });
    // The first request only loads the tagger; both servers answer it within a
    // second either way, so it is not compared.
    for (let warm = 0; warm < 3; warm += 1) {
      await call("/api/voice/transcribe", upload({ speechRemoveFillerWords: true }));
      await sleep(3_000);
    }
    await transcribe("tidied", { speechRemoveFillerWords: true });
    await transcribe("tidied with a cue", {
      speechRemoveFillerWords: true,
      speechCorrectionWord: "sorry",
      speechHints: ["Ocean"],
      speechCustomWords: [{ term: "March", aliases: [] }],
    });
    await transcribe("asked for another language", {
      speechRemoveFillerWords: true,
      speechLanguage: "de",
    });
  } finally {
    await server.stop();
  }
  return results;
}

const node = await scenario("node");
const rust = await scenario("rust");

node.push(["m4a with a bare PATH", await withBarePath("node")]);
rust.push(["m4a with a bare PATH", await withBarePath("rust")]);

let same = 0;
const different: string[] = [];
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const a = JSON.stringify(node[index]);
  const b = JSON.stringify(rust[index]);
  if (a === b) same++;
  else different.push(`node ${a}\nrust ${b}`);
}
for (const [name, value] of node) console.log(name, JSON.stringify(value));
console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
