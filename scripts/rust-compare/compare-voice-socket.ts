#!/usr/bin/env node
// Runs the same voice input requests against the Node server and the Rust server
// and compares each answer, what each provider was sent, and what each saved.
// Every provider is a fake on loopback; no real key or service is used.
//
//   node scripts/rust-compare/compare-voice-socket.ts \
//     --rust-bin <debug ocean-server.exe> --work-dir <new folder> \
//     --models <folder with the tiny models and Silero> --speech <16 kHz PCM16 WAV>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { startFakeProviders } from "./fake-speech-providers.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const workspace = openWorkspace("voice");
const { start, run, args, restrictedCookie } = workspace;
const argument = (name: string) => {
  const value = args[args.indexOf(name) + 1];
  if (!args.includes(name) || !value) throw new Error(`Pass ${name}`);
  return NodePath.resolve(value);
};
const modelsDir = argument("--models");
const speech = NodeFS.readFileSync(argument("--speech")).subarray(44);

const TINY = "handy-computer/moonshine-tiny-gguf";
const STREAMING = "handy-computer/moonshine-streaming-tiny-gguf";

type Results = Array<readonly [name: string, value: unknown]>;
type Server = Awaited<ReturnType<typeof start>>;

const options = (patch: Json = {}): Json => ({
  speechLanguage: "auto",
  speechTranslateToEnglish: false,
  speechCustomWords: [
    { term: "Ocean", aliases: ["oh shun"] },
    { term: "Kubernetes", aliases: [] },
  ],
  speechRemoveFillerWords: true,
  speechSilenceFiltering: true,
  ...patch,
});

const PCM16 = 0x8000_0000;
const M4A = 0x4000_0000;
function upload(audio: Uint8Array, flag: number, sent: unknown = options()) {
  const metadata = Buffer.from(typeof sent === "string" ? sent : JSON.stringify(sent));
  const head = Buffer.alloc(4);
  head.writeUInt32LE(metadata.length + flag);
  return Buffer.concat([head, metadata, audio]);
}

const samples = new Int16Array(speech.buffer, speech.byteOffset, speech.byteLength / 2);
const pcm16 = new Uint8Array(speech);
const float32 = new Uint8Array(Float32Array.from(samples, (s) => s / 32768).buffer);
const m4a = Buffer.from("\0\0\0\u0018ftypM4A and some audio", "latin1");

const sorted = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => [key, sorted(entry)]),
  );
};

async function request(
  server: Server,
  path: string,
  init: {
    method?: string;
    json?: unknown;
    bytes?: Uint8Array;
    type?: string;
    cookie?: string;
  } = {},
) {
  const body =
    init.bytes ??
    (init.json === undefined
      ? undefined
      : typeof init.json === "string"
        ? init.json
        : JSON.stringify(init.json));
  const type =
    init.type ??
    (init.bytes ? "application/octet-stream" : body === undefined ? undefined : "application/json");
  const cookie = init.cookie ?? server.cookie;
  const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
    method: init.method ?? (body === undefined ? "GET" : "POST"),
    headers: { ...(cookie ? { cookie } : {}), ...(type ? { "content-type": type } : {}) },
    ...(body === undefined ? {} : { body: body as never }),
  });
  const contentType = response.headers.get("content-type")?.split(";")[0] ?? null;
  const text = await response.text();
  let parsed: unknown = text;
  if (contentType === "application/json") {
    parsed = JSON.parse(text);
    const record = parsed as Json;
    if (record && typeof record.traceId === "string") record.traceId = "<trace>";
  }
  return { status: response.status, type: contentType, body: parsed };
}

async function ticket(server: Server, use: string, cookie = server.cookie) {
  const response = await fetch(`http://127.0.0.1:${server.port}/api/auth/websocket-ticket/${use}`, {
    method: "POST",
    headers: { cookie },
  });
  return ((await response.json()) as { ticket: string }).ticket;
}

/** The status of a refused upgrade, or 101. */
function upgradeStatus(server: Server, query: string) {
  return new Promise<number>((resolve, reject) => {
    const attempt = NodeHttp.request({
      host: "127.0.0.1",
      port: server.port,
      path: `/ws/voice${query}`,
      headers: {
        connection: "Upgrade",
        upgrade: "websocket",
        "sec-websocket-version": "13",
        "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==",
      },
    });
    attempt.on("upgrade", (_response, socket) => {
      socket.destroy();
      resolve(101);
    });
    attempt.on("response", (response) => {
      response.resume();
      resolve(response.statusCode!);
    });
    attempt.on("error", reject);
    attempt.end();
  });
}

/** Sends each frame after the reply to the one before, and records every reply. */
async function dictate(server: Server, frames: Array<Uint8Array | Json | string>) {
  const socket = new WebSocket(
    `ws://127.0.0.1:${server.port}/ws/voice?wsTicket=${await ticket(server, "media")}`,
  );
  const events: unknown[] = [];
  let wake = () => {};
  let closed: number | undefined;
  socket.addEventListener("message", (event) => {
    events.push(JSON.parse(String(event.data)));
    wake();
  });
  socket.addEventListener("close", (event) => {
    closed = event.code;
    wake();
  });
  const opened = await new Promise<boolean>((resolve) => {
    socket.addEventListener("open", () => resolve(true));
    socket.addEventListener("error", () => resolve(false));
  });
  if (!opened) return { events, closed: "refused" };
  const settled = (count: number) =>
    new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("no voice reply")), 60_000);
      wake = () => {
        if (events.length >= count || closed !== undefined) {
          clearTimeout(timer);
          resolve();
        }
      };
      wake();
    });
  for (const frame of frames) {
    if (closed !== undefined) break;
    const count = events.length + 1;
    socket.send(
      typeof frame === "string"
        ? frame
        : frame instanceof Uint8Array
          ? new Uint8Array(frame)
          : JSON.stringify(frame),
    );
    await settled(count);
  }
  // A failure or the final answer is followed by the close.
  const last = events.at(-1) as Json | undefined;
  if (closed === undefined && (last?.type === "error" || last?.type === "finished")) {
    await settled(events.length + 1);
  }
  socket.close();
  return { events, closed: closed ?? null };
}

const startFrame = (patch: Json = {}, sent: Json = options()) => ({
  type: "start",
  options: sent,
  audioEncoding: "pcm16",
  ...patch,
});
const finish = { type: "finish" };
const chunks = (count: number, size = 16_000) =>
  Array.from(
    { length: count },
    (_, i) => new Uint8Array(speech.subarray(i * size, (i + 1) * size)),
  );

const fake = await startFakeProviders(modelsDir);
const redirect = NodeURL.pathToFileURL(
  NodePath.resolve("scripts", "rust-compare", "redirect-speech.mjs"),
).href;
const environments: Record<Kind, Record<string, string>> = {
  node: { NODE_OPTIONS: `--import ${redirect}`, OCEAN_FAKE_PROVIDERS: fake.url },
  rust: {
    OCEAN_DEV_SPEECH_ENDPOINT: fake.url,
    OCEAN_SPEECH_WORKER: NodePath.resolve("apps", "server", "dist", "bin.mjs"),
    OCEAN_SPEECH_NODE: process.execPath,
  },
};

async function scenario(kind: Kind, port: number) {
  const results: Results = [];
  /** What only one of the servers can do, kept apart from the comparison. */
  const own = new Map<string, unknown>();
  const record = (name: string, value: unknown) => results.push([name, value]);
  const userdata =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  // Node names itself after the machine; give the Rust server the same label.
  const labelled = kind === "rust" ? ["--label", NodeOS.hostname()] : [];
  // A cleanup tagger that cannot load goes in first, so neither server
  // downloads the real one and both keep the word list.
  await (await start(kind, port, labelled, environments[kind])).stop();
  const state = kind === "node" ? NodePath.join("node", "userdata") : "rust-state";
  const stub = NodePath.join(run, state, "speech", "cleanup", "tagger-3");
  NodeFS.mkdirSync(stub, { recursive: true });
  for (const name of ["tokenizer.json", "runtime.json", "cleanup_tagger_v3.int8.onnx"])
    NodeFS.writeFileSync(NodePath.join(stub, name), "{}");
  NodeFS.writeFileSync(
    NodePath.join(stub, ".pin"),
    "e8e468e3e36b45a0c62f6aab136a49ecb0de451e43690f02bffe5303140c42ce",
  );
  const server = await start(kind, port, labelled, environments[kind]);
  const http = async (name: string, path: string, init?: Parameters<typeof request>[2]) => {
    fake.seen.length = 0;
    const answer = await request(server, path, init);
    record(name, answer);
    if (fake.seen.length) record(`${name} -> provider`, [...fake.seen]);
    return answer;
  };
  const saved = (name: string) => {
    const file = NodePath.join(userdata, "settings.json");
    const all = NodeFS.existsSync(file)
      ? (JSON.parse(NodeFS.readFileSync(file, "utf8")) as Json)
      : {};
    const secrets = NodePath.join(userdata, "secrets");
    record(name, {
      credentials: all.cloudSpeechCredentials ?? null,
      model: all.speechModelId ?? null,
      acceleration: all.speechAcceleration ?? null,
      unload: all.speechModelUnloadTimeout ?? null,
      secrets: Object.fromEntries(
        NodeFS.readdirSync(secrets)
          .filter((file) => file.startsWith("voice-"))
          .toSorted()
          .map((file) => [file, NodeFS.readFileSync(NodePath.join(secrets, file), "utf8")]),
      ),
    });
  };
  const setKey = (provider: string, key: unknown) =>
    http(`key ${provider} ${JSON.stringify(key)}`, `/api/voice/cloud/${provider}/key`, {
      json: { key },
    });
  const transcribe = (name: string, provider: string, body: Uint8Array, query = "") =>
    http(name, `/api/voice/cloud/${provider}/transcribe${query}`, { bytes: body });
  const socket = async (name: string, frames: Parameters<typeof dictate>[1]) => {
    fake.seen.length = 0;
    record(name, await dictate(server, frames));
  };

  try {
    const restricted = await restrictedCookie(server, ["orchestration:read"]);
    const operator = await restrictedCookie(server, ["orchestration:operate"]);

    // Keys.
    await http("keys none", "/api/voice/cloud/keys");
    await http("keys warm unknown", "/api/voice/cloud/keys?warm=nope");
    await http("key unknown provider", "/api/voice/cloud/nope/key", { json: { key: "a" } });
    await setKey("openai", "has space");
    await setKey("openai", "https://not.a.key");
    await setKey("openai", "");
    await http("key no field", "/api/voice/cloud/openai/key", { json: {} });
    await http("key broken json", "/api/voice/cloud/openai/key", { json: "{" });
    await http("key as text", "/api/voice/cloud/openai/key", {
      bytes: Buffer.from("x"),
      type: "text/plain",
    });
    for (const provider of ["openai", "xai", "openrouter", "elevenlabs"]) {
      await setKey(provider, `  sk-${provider}-ok  `);
    }
    await http("keys saved", "/api/voice/cloud/keys");
    saved("saved keys");

    // Every provider, every encoding, every option that changes the request.
    const variants: Array<[string, Json]> = [
      ["defaults", options()],
      [
        "german",
        options({
          speechLanguage: "de",
          speechHints: ["Project <x>", "Ocean"],
          speechRemoveFillerWords: false,
          speechSilenceFiltering: false,
          speechCorrectionWord: "sorry",
        }),
      ],
      [
        "cue",
        options({
          speechLanguage: "xx",
          speechHints: ["one two three four five six"],
          speechCorrectionWord: "sorry",
        }),
      ],
    ];
    for (const provider of ["openai", "xai", "openrouter", "elevenlabs"]) {
      const query = provider === "openrouter" ? "?model=vendor/model-two" : "";
      for (const [variant, sent] of variants) {
        await transcribe(
          `${provider} ${variant}`,
          provider,
          upload(pcm16.subarray(0, 3200), PCM16, sent),
          query,
        );
      }
      await transcribe(
        `${provider} float32`,
        provider,
        upload(float32.subarray(0, 6400), 0),
        query,
      );
      await transcribe(`${provider} m4a`, provider, upload(m4a, M4A), query);
      for (const failure of [
        "s401",
        "s402",
        "s403",
        "s404",
        "s429",
        "s500",
        "junk",
        "notext",
        "moved",
      ]) {
        await request(server, `/api/voice/cloud/${provider}/key`, {
          json: { key: `sk-${failure}` },
        });
        await transcribe(
          `${provider} ${failure}`,
          provider,
          upload(pcm16.subarray(0, 320), PCM16),
          query,
        );
      }
      await request(server, `/api/voice/cloud/${provider}/key`, { json: { key: "sk-ok" } });
    }

    // Refused audio and options.
    const bad: Array<[string, Uint8Array]> = [
      ["one byte", new Uint8Array([1])],
      ["no audio", upload(new Uint8Array(), PCM16)],
      ["odd pcm16", upload(new Uint8Array(3), PCM16)],
      ["float out of range", upload(new Uint8Array(new Float32Array([2]).buffer), 0)],
      ["float not a number", upload(new Uint8Array(new Float32Array([Number.NaN]).buffer), 0)],
      ["float short", upload(new Uint8Array(3), 0)],
      ["m4a without header", upload(new Uint8Array(32), M4A)],
      ["options not json", upload(pcm16.subarray(0, 4), PCM16, "{")],
      ["options missing field", upload(pcm16.subarray(0, 4), PCM16, { speechLanguage: "auto" })],
      [
        "options long language",
        upload(pcm16.subarray(0, 4), PCM16, options({ speechLanguage: "x".repeat(17) })),
      ],
      [
        "options repeated word",
        upload(
          pcm16.subarray(0, 4),
          PCM16,
          options({ speechCustomWords: [{ term: "a", aliases: ["A "] }] }),
        ),
      ],
    ];
    for (const [name, body] of bad) await transcribe(`refused ${name}`, "openai", body);
    await transcribe("refused as json type", "openai", upload(pcm16.subarray(0, 4), PCM16));
    await http("transcribe wrong type", "/api/voice/cloud/openai/transcribe", { json: { a: 1 } });
    await transcribe("openrouter no model", "openrouter", upload(pcm16.subarray(0, 4), PCM16));
    await transcribe(
      "openrouter bad model id",
      "openrouter",
      upload(pcm16.subarray(0, 4), PCM16),
      "?model=openrouter/auto",
    );
    await transcribe(
      "openrouter unlisted model",
      "openrouter",
      upload(pcm16.subarray(0, 4), PCM16),
      "?model=vendor/unlisted",
    );
    await transcribe("unknown provider", "nope", upload(pcm16.subarray(0, 4), PCM16));

    // OpenRouter's catalog.
    await http("openrouter models", "/api/voice/cloud/openrouter/models");

    // Removing a key.
    await setKey("openai", null);
    await transcribe("openai removed", "openai", upload(pcm16.subarray(0, 4), PCM16));
    saved("saved after removal");

    const signIn = async (name: string, callbackUrl: unknown) => {
      const answer = await request(server, "/api/voice/cloud/openrouter/sign-in", {
        json: { callbackUrl },
      });
      const body = answer.body as Json;
      if (answer.status !== 200) {
        record(name, answer);
        return { state: "", challenge: "" };
      }
      const url = new URL(body.authorizationUrl as string);
      const state = url.searchParams.get("state")!;
      const challenge = url.searchParams.get("code_challenge")!;
      url.searchParams.set("state", "<state>");
      url.searchParams.set("code_challenge", "<challenge>");
      record(name, {
        url: url.toString().replace(/key_label=[^&]*/, (label) => label),
        sameState: state === body.state,
        lengths: [state.length, challenge.length],
      });
      return { state, challenge };
    };
    await signIn(
      "sign-in refused callback",
      "http://example.invalid/api/voice/cloud/openrouter/callback",
    );
    await signIn("sign-in wrong path", "https://example.invalid/elsewhere");
    await signIn("sign-in numeric callback", 4);
    const status = (name: string, state: string) =>
      http(name, "/api/voice/cloud/openrouter/sign-in/status", { json: { state } });
    const code = (name: string, state: string, value: string) =>
      http(name, "/api/voice/cloud/openrouter/sign-in/code", { json: { state, code: value } });
    for (const sent of ["good-code", "bad-code", "broken-code"]) {
      const started = await signIn(`sign-in ${sent}`, null);
      await status(`status pending ${sent}`, started.state);
      await code(`finish ${sent}`, started.state, sent);
      const verifier = fake.verifiers.at(-1) ?? "";
      record(`challenge matches ${sent}`, (await challengeOf(verifier)) === started.challenge);
      await status(`status after ${sent}`, started.state);
      await code(`finish replay ${sent}`, started.state, sent);
      await status(`status after replay ${sent}`, started.state);
    }
    saved("saved after sign-in");
    await status("status unknown", "nothing");
    await http("status empty", "/api/voice/cloud/openrouter/sign-in/status", {
      json: { state: "" },
    });
    const back = await signIn(
      "sign-in callback",
      `http://localhost:${port === 4975 ? 4975 : 4975}/api/voice/cloud/openrouter/callback`,
    );
    const callback = "/api/voice/cloud/openrouter/callback";
    await http("callback success", `${callback}?state=${back.state}&code=good`, { cookie: "" });
    await http("callback replayed", `${callback}?state=${back.state}&code=good`, { cookie: "" });
    await http("callback empty", callback, { cookie: "" });

    // Local models, before any is installed.
    await http("status", "/api/voice/status");
    await http("models", "/api/voice/models");
    await http("models with benchmarks", "/api/voice/models?benchmarks=1");
    await http("models bad query", "/api/voice/models?benchmarks=2");
    await http("select unknown", "/api/voice/models/select", { json: { modelId: "nope" } });
    await http("select missing", "/api/voice/models/select", { json: { modelId: TINY } });
    await http("select empty", "/api/voice/models/select", { json: { modelId: "" } });
    await http("remove unknown", "/api/voice/models/remove", { json: { modelId: "nope" } });
    await http("download unknown", "/api/voice/models/download", { json: { modelId: "nope" } });
    await http("cancel idle", "/api/voice/models/cancel", { json: { modelId: TINY } });
    await http("link nowhere", "/api/voice/models/link", {
      json: { path: NodePath.join(run, "nowhere") },
    });
    await http("link blank", "/api/voice/models/link", { json: { path: "  " } });
    await http("unload", "/api/voice/models/unload", { method: "POST" });
    await http("prepare missing", "/api/voice/models/prepare", { method: "POST" });
    await http("transcribe missing", "/api/voice/transcribe", {
      bytes: upload(pcm16.subarray(0, 320), PCM16),
    });
    await http("transcribe refused", "/api/voice/transcribe", { bytes: new Uint8Array([1]) });
    await http("acceleration cpu", "/api/voice/acceleration", { json: { acceleration: "cpu" } });
    await http("acceleration bad", "/api/voice/acceleration", { json: { acceleration: "gpu" } });
    await http("unload timeout", "/api/voice/model-unload-timeout", { json: { timeout: "min_2" } });
    await http("unload timeout bad", "/api/voice/model-unload-timeout", { json: { timeout: "x" } });
    saved("saved voice settings");
    await socket("stream missing model", [startFrame()]);
    await socket("stream audio before start", [new Uint8Array(4)]);
    await socket("stream finish before start", [finish]);
    await socket("stream not a command", ["{"]);
    await socket("stream unknown command", [{ type: "stop" }]);
    await socket("stream huge chunk", [new Uint8Array(64_001)]);

    // A download that works, then one the host refuses. In this order Silero is
    // already there for the second, so neither server can race to fetch it.
    await http("download", "/api/voice/models/download", { json: { modelId: TINY } });
    // Both servers fetch the model and Silero at once, so either request may arrive first.
    const [label, fetched] = results.at(-1)!;
    if (Array.isArray(fetched)) {
      const byPath = (a: Json, b: Json) => String(a.path).localeCompare(String(b.path));
      results[results.length - 1] = [label, (fetched as Json[]).toSorted(byPath)];
    }
    fake.modes.set("whisper-tiny.en-Q8_0.gguf", "404");
    await http("download refused by host", "/api/voice/models/download", {
      json: { modelId: "handy-computer/whisper-tiny.en-gguf" },
    });
    await http("link folder", "/api/voice/models/link", { json: { path: modelsDir } });
    await http("status installed", "/api/voice/status");
    await http("prepare", "/api/voice/models/prepare", { method: "POST" });
    await http("status prepared", "/api/voice/status");
    await http("select", "/api/voice/models/select", { json: { modelId: TINY } });
    saved("saved selection");
    for (const [variant, sent] of variants) {
      await http(`local ${variant}`, "/api/voice/transcribe", {
        bytes: upload(pcm16, PCM16, sent),
      });
    }
    await http("local float32", "/api/voice/transcribe", { bytes: upload(float32, 0) });
    await http("local silence", "/api/voice/transcribe", {
      bytes: upload(new Uint8Array(32_000), PCM16),
    });
    await http("local m4a", "/api/voice/transcribe", { bytes: upload(m4a, M4A) });
    await socket("stream buffered", [
      startFrame(),
      ...chunks(Math.ceil(speech.length / 16_000)),
      finish,
    ]);
    await http("select streaming", "/api/voice/models/select", { json: { modelId: STREAMING } });
    await socket("stream live", [
      startFrame(),
      ...chunks(Math.ceil(speech.length / 16_000)),
      finish,
    ]);
    await socket("stream without partial text", [
      startFrame({ partialText: false }),
      ...chunks(2),
      finish,
    ]);
    await socket("stream started twice", [startFrame(), startFrame()]);
    await socket("stream odd chunk", [startFrame(), new Uint8Array(3)]);
    await socket("stream after failures", [startFrame(), ...chunks(1), finish]);

    // Removing.
    await http("remove streaming", "/api/voice/models/remove", { json: { modelId: STREAMING } });
    await http("status after removal", "/api/voice/status");
    saved("saved after model removal");

    // Permission and sign-in.
    const routes: Array<[string, Parameters<typeof request>[2]?]> = [
      ["/api/voice/cloud/keys"],
      ["/api/voice/cloud/openai/key", { json: { key: "sk-x" } }],
      ["/api/voice/cloud/openrouter/sign-in", { json: { callbackUrl: null } }],
      ["/api/voice/cloud/openrouter/sign-in/code", { json: { state: "a", code: "b" } }],
      ["/api/voice/cloud/openrouter/sign-in/status", { json: { state: "a" } }],
      ["/api/voice/cloud/openrouter/models"],
      ["/api/voice/cloud/openai/transcribe", { bytes: upload(pcm16.subarray(0, 4), PCM16) }],
      ["/api/voice/status"],
      ["/api/voice/models"],
      ["/api/voice/models/prepare", { method: "POST" }],
      ["/api/voice/models/unload", { method: "POST" }],
      ["/api/voice/models/download", { json: { modelId: TINY } }],
      ["/api/voice/models/select", { json: { modelId: TINY } }],
      ["/api/voice/models/cancel", { json: { modelId: TINY } }],
      ["/api/voice/models/remove", { json: { modelId: TINY } }],
      ["/api/voice/models/link", { json: { path: modelsDir } }],
      ["/api/voice/acceleration", { json: { acceleration: "auto" } }],
      ["/api/voice/model-unload-timeout", { json: { timeout: "never" } }],
      ["/api/voice/transcribe", { bytes: upload(pcm16.subarray(0, 4), PCM16) }],
    ];
    for (const [path, init] of routes) {
      await http(`read-only ${path}`, path, { ...init, cookie: restricted });
      await http(`signed out ${path}`, path, { ...init, cookie: "" });
    }
    for (const [path, init] of routes) {
      if (/key|sign-in|unload|download|select|cancel|remove|link|acceleration/.test(path)) {
        await http(`operator ${path}`, path, { ...init, cookie: operator });
      }
    }
    record("ws signed out", await upgradeStatus(server, ""));
    record(
      "ws rpc ticket",
      await upgradeStatus(server, `?wsTicket=${await ticket(server, "rpc")}`),
    );
    record(
      "ws media ticket",
      await upgradeStatus(server, `?wsTicket=${await ticket(server, "media")}`),
    );
    record(
      "ws read-only",
      await upgradeStatus(server, `?wsTicket=${await ticket(server, "media", restricted)}`),
    );

    // Gemini: the Rust server's new provider.
    const gemini = async (name: string, run: () => Promise<unknown>) => {
      fake.seen.length = 0;
      own.set(name, { answer: await run(), provider: [...fake.seen] });
    };
    const geminiKey = (key: string | null) =>
      request(server, "/api/voice/cloud/gemini/key", { json: { key } });
    const live = (frames: Parameters<typeof dictate>[1]) => () => dictate(server, frames);
    const started = (patch: Json = {}) => startFrame({ provider: "gemini", ...patch });
    await gemini("keys", async () => (await request(server, "/api/voice/cloud/keys")).body);
    await gemini("no key", live([started()]));
    record("gemini key saved", await geminiKey("g-ok-secret"));
    saved("saved gemini key");
    await gemini("live", live([started(), ...chunks(4, 3200), finish]));
    await gemini(
      "live german",
      live([
        startFrame({ provider: "gemini" }, options({ speechLanguage: "de" })),
        ...chunks(1, 3200),
        finish,
      ]),
    );
    await gemini(
      "live no partial",
      live([started({ partialText: false }), ...chunks(3, 3200), finish]),
    );
    await gemini("buffered", async () =>
      request(server, "/api/voice/cloud/gemini/transcribe", {
        bytes: upload(pcm16.subarray(0, 12_800), PCM16),
      }),
    );
    await gemini("buffered m4a", async () =>
      request(server, "/api/voice/cloud/gemini/transcribe", { bytes: upload(m4a, M4A) }),
    );
    for (const key of ["g-s403", "g-badkey", "g-quota", "g-expire", "g-silent"]) {
      await geminiKey(`${key}-secret`);
      await gemini(key, live([started(), ...chunks(8, 3200), finish]));
    }
    await geminiKey(null);
    await gemini("removed", live([started()]));
    record("gemini key removed", (await request(server, "/api/voice/cloud/keys")).status);

    const output = server.output();
    const secrets = output.match(/sk-[a-z0-9-]+-ok|g-[a-z0-9]+-secret/g);
    record("secrets printed by the server", secrets ? [...new Set(secrets)] : []);
  } finally {
    await server.stop();
  }
  return { results, own };
}

async function challengeOf(verifier: string) {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return Buffer.from(hash).toString("base64url");
}

/** The paths and labels that differ between two otherwise equal runs. */
const normalise = (value: unknown) =>
  JSON.stringify(sorted(value) ?? null)
    .replaceAll(JSON.stringify(run).slice(1, -1), "<run>")
    .replaceAll("rust-state", "<state>")
    .replaceAll("node\\\\userdata", "<state>")
    .replaceAll("node/userdata", "<state>");

let passed = 0;
let failed = 0;
let added = 0;
/** Key listings, where the Rust server also answers for Gemini. */
const LISTS_KEYS = new Set(["keys none", "keys saved", "operator /api/voice/cloud/keys"]);
const withGemini = (value: unknown) => {
  const answer = value as { body: Json };
  return { ...answer, body: { ...answer.body, gemini: false } };
};
const short = (text: string) => (text.length > 600 ? `${text.slice(0, 600)}…` : text);
/** Both values from shortly before the first character that differs. */
const around = (a: string, b: string) => {
  let at = 0;
  while (at < a.length && a[at] === b[at]) at++;
  const from = Math.max(0, at - 200);
  return `\n  node=${short(a.slice(from))}\n  rust=${short(b.slice(from))}`;
};

try {
  const node = await scenario("node", 4975);
  const rust = await scenario("rust", 4976);
  const rustResults = new Map(rust.results);
  const names = new Set([...node.results.map(([name]) => name), ...rustResults.keys()]);
  const nodeResults = new Map(node.results);
  for (const name of names) {
    const listsKeys = LISTS_KEYS.has(name);
    const expected = normalise(
      listsKeys ? withGemini(nodeResults.get(name)) : nodeResults.get(name),
    );
    const actual = normalise(rustResults.get(name));
    if (expected === actual && listsKeys) {
      added++;
      console.log(`DIFF ${name}: Rust also reports "gemini": false`);
    } else if (expected === actual) {
      passed++;
      if (args.includes("--show")) console.log(`PASS ${name} ${short(actual)}`);
    } else {
      failed++;
      console.log(`FAIL ${name}${around(expected, actual)}`);
    }
  }
  console.log("\nGemini, which only the Rust server can run:");
  for (const [name, value] of rust.own) {
    console.log(
      `  ${name}\n    node=${short(normalise(node.own.get(name)))}\n    rust=${normalise(value)}`,
    );
  }
} finally {
  fake.close();
}
console.log(
  `\nVoice comparison: ${passed} passed, ${added} differ only by the new Gemini flag, ${failed} failed.`,
);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
