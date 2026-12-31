#!/usr/bin/env node
// Writes made-up Claude and Codex history, asks both servers for the Usage
// page over it in every way the page asks, and compares the answers.
//
//   node scripts/rust-compare/compare-usage-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeZlib from "node:zlib";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, sleep, outcomeOf } = openWorkspace("usage");

const claude = NodePath.join(run, "claude");
const codex = NodePath.join(run, "codex");
const DAY = 86_400_000;
/** Noon UTC three days ago, so every record stays inside the retention. */
const base = Math.floor(Date.now() / DAY) * DAY - 3 * DAY + DAY / 2;
const at = (seconds: number) => new Date(base + seconds * 1000).toISOString();
const day = (offset: number) => new Date(base + offset * DAY).toISOString().slice(0, 10);

const price = (input: number, output: number, more: Json = {}) => ({
  input_cost_per_token: input,
  output_cost_per_token: output,
  ...more,
});
const rates = {
  "claude-opus-5-5": price(5e-6, 25e-6, {
    cache_read_input_token_cost: 5e-7,
    cache_creation_input_token_cost: 6.25e-6,
    cache_creation_input_token_cost_above_1hr: 1e-5,
    input_cost_per_token_above_200k_tokens: 1e-5,
    output_cost_per_token_above_200k_tokens: 37.5e-6,
    provider_specific_entry: { fast: 6 },
  }),
  "anthropic.claude-haiku-5-5": price(1e-6, 5e-6),
  "openai/gpt-9": price(1.25e-6, 1e-5, {
    cache_read_input_token_cost: 1.25e-7,
    input_cost_per_token_priority: 2.5e-6,
    output_cost_per_token_priority: 2e-5,
  }),
  "azure/gpt-8": price(1e-6, 2e-6),
  "opencode_go/kimi": price(3e-6, 4e-6),
  "zai/glm": price(2e-6, 6e-6),
  "gemini/gemini-3.1-pro": price(2e-6, 12e-6, { cache_read_input_token_cost: 2e-7 }),
  "gemini/gemini-3.7-flash": price(3e-7, 25e-7),
  "anthropic/claude-sonnet-4-5": price(3e-6, 15e-6),
  "openai/gpt-8-latest": { alias_of: "openai/gpt-9" },
  "openai/gpt-8": { alias_of: "openai/gpt-9" },
  "other/no-price": { max_tokens: 1 },
};

const lines = (records: ReadonlyArray<unknown>) =>
  records.map((record) => (typeof record === "string" ? record : JSON.stringify(record)));

const reply = (
  seconds: number,
  id: string,
  usage: Json,
  more: Json = {},
  model = "claude-opus-5-5",
) => ({
  type: "assistant",
  timestamp: at(seconds),
  sessionId: "s1",
  requestId: `r-${id}`,
  message: { id, model, usage, content: [{ type: "text", text: "made up" }] },
  ...more,
});
const small = { input_tokens: 100, output_tokens: 20 };

const firstChat = lines([
  { type: "user", timestamp: at(0), sessionId: "s1", message: { content: "hello usage" } },
  reply(1, "a", { ...small, output_tokens: 1, cache_read_input_tokens: 4000 }),
  reply(2, "a", {
    ...small,
    cache_read_input_tokens: 4000,
    cache_creation_input_tokens: 300,
    cache_creation: { ephemeral_1h_input_tokens: 200 },
    output_tokens_details: { thinking_tokens: 7 },
  }),
  reply(3, "b", { ...small, speed: "fast" }),
  reply(4, "c", {
    input_tokens: 250_000,
    output_tokens: 100,
    iterations: [
      { type: "message" },
      { type: "advisor_message", model: "claude-haiku-5-5", input_tokens: 9, output_tokens: 3 },
      { type: "advisor_message", model: "<synthetic>", input_tokens: 9 },
    ],
  }),
  reply(5, "d", small, {}, "<synthetic>"),
  reply(6, "e", small, {}, "a-model-nobody-lists"),
  reply(7, "f", small, { costUSD: 0.5 }),
  reply(8, "g", small, { costUSD: 0.25 }, "a-model-nobody-lists"),
  reply(9, "h", small, {}, "claude-opus-5-5[1m]"),
  `{"type":"assistant","usage":`,
  `{"type":"assistant","timestamp":"${at(10)}","sessionId":"s1","requestId":"r-i","message":{"id":"i","model":"claude-opus-5-5","usage":{"input_tokens":5,"output_tokens":6},"content":"half a pair \\ud800"}}`,
  reply(DAY / 1000 + 30, "j", small),
  { type: "assistant", timestamp: at(11), message: { model: "claude-opus-5-5", usage: small } },
]);
const resumedChat = lines([reply(2, "a", { ...small, output_tokens: 90 }), reply(20, "k", small)]);
const unfinished = JSON.stringify(reply(21, "l", { ...small, output_tokens: 33 }));
const appended = lines([reply(22, "m", { ...small, output_tokens: 44 })]);

const counts = (input: number, output: number, cached = 0, reasoning = 0) => ({
  input_tokens: input,
  cached_input_tokens: cached,
  output_tokens: output,
  reasoning_output_tokens: reasoning,
  total_tokens: input + output,
});
const counter = (seconds: number, last: Json, total: Json | undefined) => ({
  type: "event_msg",
  timestamp: at(seconds),
  payload: {
    type: "token_count",
    info: { last_token_usage: last, ...(total ? { total_token_usage: total } : {}) },
  },
});
const meta = (seconds: number, id: string, more: Json = {}) => ({
  type: "session_meta",
  timestamp: at(seconds),
  payload: { id, model_provider: "openai", ...more },
});
const context = (model: string, turn: string) => ({
  type: "turn_context",
  payload: { model, turn_id: turn },
});
const tier = (name: string | null) => ({
  type: "event_msg",
  payload: { type: "thread_settings_applied", thread_settings: { service_tier: name } },
});

const rollout = lines([
  meta(100, "x1"),
  context("gpt-9", "turn-1"),
  counter(101, counts(1000, 100, 200, 10), counts(1000, 100, 200, 10)),
  counter(102, counts(1000, 100, 200, 10), counts(1000, 100, 200, 10)),
  tier("priority"),
  counter(103, counts(500, 50), counts(1500, 150, 200, 10)),
  { type: "token_usage_record", timestamp: at(104), payload: { usage: counts(10, 5) } },
  counter(105, counts(20, 5), counts(1530, 160, 200, 10)),
  {
    type: "token_usage_record",
    timestamp: at(106),
    payload: { response_id: "resp-1", usage: counts(30, 6) },
  },
  {
    type: "token_usage_record",
    timestamp: at(106),
    payload: { response_id: "resp-1", usage: counts(30, 6) },
  },
  counter(107, counts(999, 9), counts(999, 9)),
  context("gpt-9", "turn-2"),
  counter(108, counts(40, 4), undefined),
  counter(109, { ...counts(40, 4), total_tokens: 90 }, counts(5000, 500)),
  counter(110, counts(7, 1), counts(3, 1)),
  tier(null),
  context("gpt-8", "turn-3"),
  counter(111, counts(70, 7), counts(70, 7)),
]);
const fork = lines([
  meta(200, "x2", { forked_from_id: "x1" }),
  context("gpt-9", "turn-1"),
  counter(200.1, counts(1000, 100, 200, 10), counts(1000, 100, 200, 10)),
  counter(208, counts(60, 6), counts(1060, 106, 200, 10)),
]);
const archived = lines([
  meta(300, "x3"),
  context("gpt-9", "turn-4"),
  counter(301, counts(11, 2), counts(11, 2)),
  counter(301, counts(11, 2), counts(22, 4)),
]);

const write = (file: string, content: string | Buffer, age: number) => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
  // The same dates for both servers' runs.
  NodeFS.utimesSync(file, new Date(base + age * 1000), new Date(base + age * 1000));
};
const text = (parts: ReadonlyArray<string>) => `${parts.join("\n")}\n`;
const chatFile = NodePath.join(claude, "projects", "made-up", "s1.jsonl");
const resumedFile = NodePath.join(claude, "projects", "made-up", "s2.jsonl");
const rolloutFile = NodePath.join(codex, "sessions", "2026", "01", "01", "rollout-x1.jsonl");
const movedFile = NodePath.join(codex, "archived_sessions", "rollout-x3.jsonl.zst");

const openCodeData = NodePath.join(run, "opencode-data");
const openCode = NodePath.join(openCodeData, "opencode");
const spent = (modelID: string, providerID: string, tokens: Json, more: Json = {}) => ({
  role: "assistant",
  modelID,
  providerID,
  tokens,
  time: { created: base + 400_000 },
  ...more,
});
const used = { input: 120, output: 30, reasoning: 5, cache: { read: 40, write: 8 } };

type Row = readonly [
  table: "message" | "session_message",
  id: string,
  session: string,
  seq: number,
  seconds: number,
  data: unknown,
  type?: string,
];
const messageRows: ReadonlyArray<Row> = [
  ["message", "m1", "o1", 1, 400, spent("gpt-9", "openai", used, { cost: 0.125 })],
  ["message", "m2", "o1", 2, 401, spent("gpt-9", "openai", used, { cost: 0 })],
  ["message", "m3", "o1", 3, 402, spent("nobody-free", "opencode", used, { cost: 0 })],
  ["message", "m4", "o1", 4, 403, spent("kimi", "opencode-go", used, { cost: 0 })],
  ["message", "m5", "o1", 5, 404, spent("z-ai/glm", "nvidia", used)],
  ["message", "m6", "o1", 6, 405, { role: "user", tokens: used, modelID: "gpt-9" }],
  ["message", "m7", "o1", 7, 406, "not json"],
  ["message", "m8", "o1", 8, 407, spent("gpt-9", "openai", {})],
  ["message", "m9", "o1", 9, 408, { model: { id: "gpt-8", providerID: "azure" }, tokens: used }],
  ["session_message", "s1", "o2", 1, 410, spent("gpt-9", "openai", used), "assistant"],
  ["session_message", "s2", "o2", 2, 411, spent("gpt-9", "openai", used), "compaction"],
  ["session_message", "s3", "o2", 3, 412, spent("gpt-9", "openai", used), "user"],
  // A fork of o2 up to its second message, copied under new ids.
  ["session_message", "s4", "o3", 1, 410, spent("gpt-9", "openai", used), "assistant"],
  ["session_message", "s5", "o3", 2, 411, spent("gpt-9", "openai", used), "compaction"],
  ["session_message", "s6", "o3", 3, 700, spent("gpt-9", "openai", used), "assistant"],
];

const database = (name: string, rows: ReadonlyArray<Row>) => {
  NodeFS.mkdirSync(openCode, { recursive: true });
  const file = NodePath.join(openCode, name);
  NodeFS.rmSync(file, { force: true });
  const db = new NodeSqlite.DatabaseSync(file);
  db.exec(`
    CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
    CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
    CREATE TABLE session_v2 (id TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT);
  `);
  db.prepare("INSERT INTO session_v2 VALUES (?,?,?,?)").run("o2", null, base, null);
  db.prepare("INSERT INTO session_v2 VALUES (?,?,?,?)").run(
    "o3",
    "o2",
    base + 600_000,
    JSON.stringify({ type: "through", messageID: "s2" }),
  );
  for (const [table, id, session, seq, seconds, data, type] of rows) {
    const created = base + seconds * 1000;
    const text = typeof data === "string" ? data : JSON.stringify(data);
    if (table === "message") {
      db.prepare("INSERT INTO message VALUES (?,?,?,?,?)").run(id, session, created, created, text);
    } else {
      db.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)").run(
        id,
        session,
        type!,
        seq,
        created,
        created,
        text,
      );
    }
  }
  db.close();
};

const openCodeHistory = () => {
  NodeFS.rmSync(NodePath.join(openCode, "storage"), { recursive: true, force: true });
  database("opencode.db", messageRows);
  database("opencode-work.db", [
    ["message", "m1", "o1", 1, 400, spent("gpt-9", "openai", used, { cost: 9 })],
    ["message", "w1", "o4", 1, 420, spent("gpt-9", "openai", used)],
  ]);
  NodeFS.writeFileSync(NodePath.join(openCode, "other.db"), "not a database");
  const old = (id: string, data: unknown) =>
    write(
      NodePath.join(openCode, "storage", "message", "o5", `${id}.json`),
      JSON.stringify(data),
      1000,
    );
  old("m2", spent("gpt-9", "openai", used));
  old("old1", { ...spent("gpt-9", "openai", used), sessionID: "o5" });
};

// Antigravity writes protobuf messages into its databases.
type Field = number | string | Uint8Array;
type Message = Record<number, Field | ReadonlyArray<Field> | undefined>;
const varint = (value: number) => {
  const bytes: number[] = [];
  let rest = value;
  while (rest >= 128) {
    bytes.push((rest % 128) + 128);
    rest = Math.floor(rest / 128);
  }
  return Buffer.from([...bytes, rest]);
};
const message = (fields: Message): Uint8Array =>
  Buffer.concat(
    Object.entries(fields).flatMap(([number, values]) =>
      (values === undefined ? [] : Array.isArray(values) ? values : [values as Field]).map(
        (value) => {
          if (typeof value === "number") {
            return Buffer.concat([varint(Number(number) * 8), varint(value)]);
          }
          const bytes = typeof value === "string" ? Buffer.from(value) : Buffer.from(value);
          return Buffer.concat([varint(Number(number) * 8 + 2), varint(bytes.length), bytes]);
        },
      ),
    ),
  );

const agy = NodePath.join(run, "agy");
const time = (seconds: number) => message({ 1: Math.floor(base / 1000) + seconds, 2: 500_000_000 });
const tokens = (model: number, more: Message = {}) =>
  message({ 1: model, 2: 900, 3: 40, 4: 10, 5: 300, 9: 25, 10: 30, ...more });
const generation = (
  model: number,
  seconds: number | undefined,
  usage: Uint8Array,
  more: Message = {},
) =>
  message({
    1: message({
      3: model,
      4: usage,
      ...(seconds === undefined ? {} : { 9: message({ 4: time(seconds) }) }),
      ...more,
    }),
  });
const step = (model: number, seconds: number, usage: Uint8Array, name: string) =>
  message({ 8: time(seconds), 9: usage, 24: message({ 1: model, 8: name }) });

interface Conversation {
  readonly generations?: ReadonlyArray<Uint8Array>;
  readonly steps?: ReadonlyArray<Uint8Array | null>;
  readonly started?: number;
}
const conversation = (file: string, content: Conversation | "index") => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.rmSync(file, { force: true });
  const db = new NodeSqlite.DatabaseSync(file);
  if (content === "index") {
    db.exec("CREATE TABLE summaries (id TEXT)");
  } else {
    db.exec(`CREATE TABLE gen_metadata (idx INTEGER, data BLOB);
      CREATE TABLE steps (idx INTEGER, metadata BLOB);
      CREATE TABLE trajectory_metadata_blob (data BLOB);`);
    for (const [index, data] of (content.generations ?? []).entries()) {
      db.prepare("INSERT INTO gen_metadata VALUES (?,?)").run(index, data);
    }
    for (const [index, data] of (content.steps ?? []).entries()) {
      db.prepare("INSERT INTO steps VALUES (?,?)").run(index, data);
    }
    if (content.started !== undefined) {
      db.prepare("INSERT INTO trajectory_metadata_blob VALUES (?)").run(
        message({ 2: time(content.started) }),
      );
    }
  }
  db.close();
  NodeFS.utimesSync(file, new Date(base + 1000_000), new Date(base + 1000_000));
};

const chats: Conversation = {
  generations: [
    generation(1016, 500, tokens(1016, { 11: "resp-a" }), { 19: "Gemini 3.1 Pro (High)" }),
    generation(1035, 501, tokens(1035, { 11: "resp-b" }), { 21: "claude-4.5-sonnet" }),
    generation(1298, 502, tokens(1298, { 12: "resp-c" })),
    generation(9999, 503, tokens(9999)),
    generation(0, 504, tokens(0)),
    generation(1016, 505, tokens(1016, { 11: "resp-d" }), {
      19: "gemini-3.1-pro",
      17: message({ 2: tokens(1035, { 11: "resp-retry" }) }),
    }),
    generation(1016, 506, message({ 1: 1016 })),
    generation(1016, undefined, tokens(1016, { 11: "resp-untimed" }), { 19: "gemini-3.1-pro" }),
  ],
  steps: [
    step(1016, 500, tokens(1016, { 11: "resp-a", 3: 90 }), "MODEL_PLACEHOLDER"),
    null,
    step(1298, 507, tokens(1298, { 7: "bare" }), "gemini-3.7-flash-high"),
  ],
  started: 450,
};

const antigravityHistory = () => {
  const folder = NodePath.join(agy, "conversations");
  NodeFS.mkdirSync(folder, { recursive: true });
  conversation(NodePath.join(folder, "chat-a.db"), chats);
  conversation(NodePath.join(folder, "nested", "chat-b.db"), {
    generations: [
      // A copy of one reply, then one of its own with no time at all.
      generation(1016, 600, tokens(1016, { 11: "resp-a", 2: 1900 })),
      generation(1018, undefined, tokens(1018, { 11: "resp-e" })),
      // Two writings of one reply that share only their second id, and name
      // different models and times.
      generation(0, undefined, tokens(0, { 12: "shared" })),
      generation(1016, 610, tokens(1016, { 11: "resp-f", 12: "shared" }), {
        19: "gemini-3.1-pro",
      }),
    ],
  });
  conversation(NodePath.join(folder, "conversation_summaries.db"), "index");
  NodeFS.writeFileSync(NodePath.join(folder, "notes.txt"), "not a database");
};

const profile = (kind: Kind, instance: string) =>
  NodePath.join(
    stateOf(kind),
    "providers",
    "antigravity",
    NodeCrypto.createHash("sha256").update(instance).digest("hex"),
    "antigravity-acp",
    "conversations",
  );
/** Ocean's own profiles: one in use, one of an instance not allowed, one left behind. */
const profiles = (kind: Kind) => {
  for (const [instance, seconds] of [
    ["antigravity", 700],
    ["antigravity_off", 701],
    ["removed", 702],
  ] as const) {
    conversation(NodePath.join(profile(kind, instance), `${instance}.db`), {
      generations: [
        generation(1016, seconds, tokens(1016, { 11: `own-${instance}` }), {
          19: "gemini-3.1-pro",
        }),
      ],
    });
  }
};

/** Writes the history as each server's run starts with it. */
const history = () => {
  write(chatFile, text(firstChat), 1000);
  write(resumedFile, `${text(resumedChat)}${unfinished}`, 1000);
  write(NodePath.join(claude, "projects", "made-up", "notes.txt"), "not a transcript", 1000);
  write(rolloutFile, text(rollout), 1000);
  write(NodePath.join(codex, "sessions", "2026", "01", "01", "rollout-x2.jsonl"), text(fork), 1000);
  write(
    NodePath.join(codex, "sessions", "2026", "01", "01", "rollout-x3.jsonl"),
    text(archived),
    1000,
  );
  write(movedFile, NodeZlib.zstdCompressSync(Buffer.from(text(archived))), 900);
  openCodeHistory();
  antigravityHistory();
};

const off = (driver: string) => ({ driver, usageAccess: "denied" });
const instances = {
  claudeAgent: { driver: "claudeAgent", usageAccess: "allowed", config: { homePath: claude } },
  codex: { driver: "codex", usageAccess: "allowed", config: { homePath: codex } },
  claude_unasked: { driver: "claudeAgent", config: { homePath: NodePath.join(run, "unasked") } },
  opencode: {
    driver: "opencode",
    enabled: true,
    usageAccess: "allowed",
    environment: [{ name: "XDG_DATA_HOME", value: openCodeData, sensitive: false }],
  },
  opencode_unasked: { driver: "opencode", enabled: true },
  antigravity: {
    driver: "antigravity",
    enabled: true,
    usageAccess: "allowed",
    environment: [{ name: "ANTIGRAVITY_DATA_DIR", value: agy, sensitive: false }],
  },
  antigravity_off: off("antigravity"),
  pi: off("pi"),
  muse: off("muse"),
  cursor: off("cursor"),
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

/** A price table dated ahead, so neither server asks the network for one. */
const seed = (kind: Kind, settings: Json) => {
  const state = stateOf(kind);
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  NodeFS.writeFileSync(
    NodePath.join(state, "usage-model-rates.json"),
    JSON.stringify({ fetchedAtMs: base + 400 * DAY, document: rates }),
  );
};

/** A chat of Ocean's own, which knows the tier of the rollout's first turn. */
const remember = (kind: Kind) => {
  const database = new NodeSqlite.DatabaseSync(NodePath.join(stateOf(kind), "statev2.sqlite"));
  database
    .prepare("INSERT INTO orchestration_v2_projection_provider_turns VALUES (?,?,?,?,?,?,?,?,?,?)")
    .run(
      "usage-turn",
      "usage-thread",
      "usage-provider-thread",
      "usage-node",
      "usage-attempt",
      1,
      "completed",
      null,
      null,
      JSON.stringify({ nativeTurnRef: { driver: "codex", nativeId: "turn-1" } }),
    );
  database
    .prepare(
      "INSERT INTO orchestration_v2_projection_run_attempts (attempt_id, thread_id, run_id, attempt_ordinal, root_node_id, provider, provider_thread_id, provider_turn_id, status, payload_json) VALUES (?,?,?,?,?,?,?,?,?,?)",
    )
    .run(
      "usage-attempt",
      "usage-thread",
      "usage-run",
      1,
      "usage-node",
      "codex",
      "usage-provider-thread",
      "usage-turn",
      "completed",
      JSON.stringify({ nativeThreadId: "x1" }),
    );
  // Numbered before every real event, so neither server replays it.
  database
    .prepare(
      "INSERT INTO orchestration_events (sequence, event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, actor_kind, payload_json, metadata_json, application_event_version) VALUES (-1,?,?,?,?,?,?,?,?,?,2)",
    )
    .run(
      "usage-event",
      "thread",
      "usage-thread",
      1,
      "run.updated",
      at(0),
      "server",
      JSON.stringify({
        id: "usage-run",
        activeAttemptId: "usage-attempt",
        status: "running",
        modelSelection: {
          instanceId: "codex",
          model: "gpt-9",
          options: [{ id: "serviceTier", value: "priority" }],
        },
      }),
      "{}",
    );
  database.close();
};

/** The scan cache Node saved, for both servers to start from. */
const savedByNode = NodePath.join(run, "node-scan-cache.json");
const CACHE = "usage-scan-cache-v22.json";
const databasesByNode = NodePath.join(run, "node-database-cache.json");
const DATABASES = "usage-opencode-cache-v1.json";
const antigravityByNode = NodePath.join(run, "node-antigravity-cache.json");
const ANTIGRAVITY = "usage-antigravity-cache-v1.json";

const window = { sinceDay: day(-4), untilDay: day(2), timeZone: "UTC" };
const hours = {
  ...window,
  resolution: "hour",
  sinceTime: at(-3600),
  untilTime: at(10 * 3600),
};

/** Times of the run, and each server's own state folder. */
const normalise =
  (kind: Kind) =>
  (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value, (key, inner: unknown) => {
        if (key === "readAt" || key === "scanDurationMs") return "<time>";
        if (key === "revision") return "<revision>";
        if (key === "fingerprint") {
          const fingerprint = inner as { resolvedHomePath: string };
          // Each server's profile folders are its own.
          if (fingerprint.resolvedHomePath.startsWith(stateOf(kind))) {
            return { ...fingerprint, volumeId: "<volume>" };
          }
        }
        return typeof inner === "string" ? inner.replace(stateOf(kind), "<state>") : inner;
      }),
    );

async function see(kind: Kind) {
  const rows: Array<readonly [string, unknown]> = [];
  // A first start, so the database is there to be written to.
  await (await start(kind, 0)).stop();
  remember(kind);
  history();
  const settings = { enableProviderUpdateChecks: false, providerInstances: instances };
  seed(kind, settings);
  profiles(kind);
  let server = await start(kind, 0);
  try {
    let socket = await connect(server);
    const ask = async (name: string, payload: Json, tag = "server.getUsageSummary") => {
      const answer = await socket.call(tag, payload);
      const seen = outcomeOf(answer, normalise(kind));
      rows.push([name, seen]);
      return (answer as { exit: { value?: Json } }).exit.value;
    };
    const first = await ask("a week", window);
    await ask("asked again with its revision", { ...window, ifRevision: first?.revision });
    await ask("in another zone", { ...window, timeZone: "Asia/Kolkata" });
    await ask("in a zone nobody knows", { ...window, timeZone: "Mars/Olympus" });
    await ask("by the hour", hours);
    await ask("one day", { sinceDay: day(1), untilDay: day(1), timeZone: "UTC" });
    await ask("only some models", {
      ...window,
      modelFilter: {
        include: [{ model: "gpt-9" }, { provider: "claude", model: "claude-opus-5-5" }],
      },
    });
    await ask("all but some models", {
      ...window,
      modelFilter: { exclude: [{ provider: "codex", model: "gpt-9" }, { model: "gpt-9" }] },
    });
    await ask("days the wrong way round", { ...window, sinceDay: day(3) });
    await ask("hours without times", { ...window, resolution: "hour" });
    await ask("too many hours", { ...hours, untilTime: at(2 * 86_400) });
    await ask("provisional with the files read", { ...window, provisional: true });
    await ask("fresh prices", {}, "server.refreshUsageRates");

    // The chat grows, and only the new part is read.
    write(chatFile, text([...firstChat, ...appended]), 2000);
    await ask("within its age", { ...window, maxStaleMs: 3_600_000 });
    await ask("after more was written", window);
    write(resumedFile, `${text(resumedChat)}${unfinished}\n`, 2100);
    await ask("after the last line was finished", window);
    NodeFS.rmSync(resumedFile);
    await ask("after a chat was deleted", window);

    // OpenCode writes more, then a database that cannot be read appears.
    database("opencode.db", [
      ...messageRows,
      ["message", "m10", "o1", 10, 800, spent("gpt-9", "openai", used)],
    ]);
    await ask("within the databases' age", { ...window, maxStaleMs: 3_600_000 });
    await ask("after OpenCode wrote more", window);
    const broken = NodePath.join(openCode, "opencode-broken.db");
    NodeFS.writeFileSync(broken, "not a database at all, only words in a file".repeat(40));
    await ask("with a database that cannot be read", window);
    NodeFS.rmSync(broken);

    // A new Antigravity chat, then one that cannot be read.
    const later = NodePath.join(agy, "conversations", "chat-c.db");
    conversation(later, {
      generations: [
        generation(1016, 800, tokens(1016, { 11: "resp-late" }), { 19: "gemini-3.1-pro" }),
      ],
    });
    await ask("within Antigravity's age", { ...window, maxStaleMs: 3_600_000 });
    await ask("after Antigravity wrote more", window);
    const garbled = NodePath.join(agy, "conversations", "chat-z.db");
    NodeFS.writeFileSync(garbled, "not a database at all, only words in a file".repeat(40));
    await ask("with a conversation that cannot be read", window);
    NodeFS.rmSync(garbled);
    NodeFS.rmSync(later);
    await ask("after a conversation was deleted", window);

    await socket.call("server.updateSettings", {
      patch: {
        usagePriceOverrides: {
          "gpt-9": { inputCostPerMillionTokens: 2, outputCostPerMillionTokens: 4 },
        },
        usageModelAliases: {
          "a-model-nobody-lists": "claude-opus-5-5",
          "gpt-8": "gpt-8-latest",
          "antigravity-unknown": "gemini-3.1-pro-high",
        },
      },
    });
    await sleep(500);
    await ask("with own prices and aliases", window);

    // Saved a moment after the answer.
    await sleep(3_500);
    socket.close();
    await server.stop();
    server = await start(kind, 0);
    socket = await connect(server);
    await ask("from what was saved, after a restart", { ...window, provisional: true });
    await ask("then read again", { ...window, awaitRefresh: true });
    if (kind === "node") {
      NodeFS.copyFileSync(NodePath.join(stateOf(kind), CACHE), savedByNode);
      NodeFS.copyFileSync(NodePath.join(stateOf(kind), DATABASES), databasesByNode);
      NodeFS.copyFileSync(NodePath.join(stateOf(kind), ANTIGRAVITY), antigravityByNode);
    }
    await ask("by the hour after a restart", hours);

    await socket.call("server.updateSettings", { patch: { usageHistoryRetentionDays: 1 } });
    await sleep(500);
    await ask("with a day of retention", window);
    socket.close();
  } finally {
    if (process.env.DEBUG_NODE) console.log(server.output().split("\n").slice(-60).join("\n"));
    await server.stop();
  }
  return rows;
}

/** Starts from Node's saved cache, with two chats gone and one grown. */
async function inherit(kind: Kind) {
  const rows: Array<readonly [string, unknown]> = [];
  const state = stateOf(kind);
  history();
  seed(kind, { enableProviderUpdateChecks: false, providerInstances: instances });
  for (const name of [CACHE, `${CACHE}.changes`, "usage-summary-cache-v1.json"]) {
    NodeFS.rmSync(NodePath.join(state, name), { force: true });
  }
  // A real upgrade keeps one state folder; here each server has its own, and
  // the cache names it.
  const inFile = (path: string) => JSON.stringify(path).slice(1, -1);
  NodeFS.writeFileSync(
    NodePath.join(state, CACHE),
    NodeFS.readFileSync(savedByNode, "utf8").replaceAll(inFile(stateOf("node")), inFile(state)),
  );
  NodeFS.copyFileSync(databasesByNode, NodePath.join(state, DATABASES));
  NodeFS.writeFileSync(
    NodePath.join(state, ANTIGRAVITY),
    NodeFS.readFileSync(antigravityByNode, "utf8").replaceAll(
      inFile(stateOf("node")),
      inFile(state),
    ),
  );
  profiles(kind);
  // Only the cache still knows this one.
  NodeFS.rmSync(NodePath.join(agy, "conversations", "nested", "chat-b.db"));
  NodeFS.rmSync(chatFile);
  NodeFS.rmSync(resumedFile);
  write(
    rolloutFile,
    text([...rollout, ...lines([counter(112, counts(8, 2), counts(78, 9))])]),
    3000,
  );
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    for (const [name, payload] of [
      ["provisionally from the caches Node saved", { ...window, provisional: true }],
      ["from the cache Node saved", window],
    ] as const) {
      const answer = await socket.call("server.getUsageSummary", payload);
      rows.push([name, outcomeOf(answer, normalise(kind))]);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return rows;
}

const node = await see("node");
const rust = await see("rust");
node.push(...(await inherit("node")));
rust.push(...(await inherit("rust")));

/** Lists of the two answers, by what each entry is. */
const flat = (value: unknown, path: string, out: Map<string, unknown>) => {
  if (value !== null && typeof value === "object") {
    const entries = Object.entries(value);
    if (entries.length === 0) out.set(path, value);
    for (const [key, inner] of entries) flat(inner, `${path}.${key}`, out);
    return;
  }
  out.set(path, value);
};

let passed = 0;
let failed = 0;
for (const [index, [name, expected]] of node.entries()) {
  const a = new Map<string, unknown>();
  const b = new Map<string, unknown>();
  flat(expected, "", a);
  flat(rust[index]![1], "", b);
  const wrong: string[] = [];
  for (const path of new Set([...a.keys(), ...b.keys()])) {
    try {
      NodeAssert.deepStrictEqual(b.get(path), a.get(path));
      passed += 1;
    } catch {
      failed += 1;
      wrong.push(
        `  ${path}: node=${JSON.stringify(a.get(path))} rust=${JSON.stringify(b.get(path))}`,
      );
    }
  }
  const summary = (expected as { success?: { buckets?: unknown[]; sources?: unknown[] } }).success;
  console.log(
    `${wrong.length === 0 ? "SAME  " : "DIFFER"} ${name}: ${summary?.buckets?.length ?? "-"} buckets, ${summary?.sources?.length ?? "-"} sources`,
  );
  for (const line of wrong.slice(0, 12)) console.log(line);
}
if (process.env.DUMP) console.log(JSON.stringify(node[0], null, 1));
console.log(`Usage socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
