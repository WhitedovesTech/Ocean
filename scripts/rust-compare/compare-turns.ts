#!/usr/bin/env node
// Runs whole chat turns through Node's server (orchestrator, effect worker and
// real Codex adapter) and through the Rust engine, both talking to the fake
// provider program replaying a recording, then compares every table.
//
// Usage: node scripts/rust-compare/compare-turns.ts --probe <chat_probe>
//        --fake <fake_provider> [--scenario a,b] [--keep <dir>]
//        [--orders <n>]: instead of comparing, run each scenario n times on
//        each server and count the orders in which it stored the events.
//
// Everything each server writes to the provider program is compared too.
//
// Normalisations: random ids and clock times are numbered by first appearance;
// a plan step's duration must be present on both sides but may differ;
// object key order inside JSON is ignored; the effect outbox keeps what was
// asked and how it ended, not its leases.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/any-unknown-in-error-context, effecttsgo/unsafe-effect-type-assertion -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  CommandId,
  EventId,
  ProjectId,
  type ProviderReplayTranscript,
  ThreadId,
} from "@ocean/contracts";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import {
  type ImportedHistoryMessage,
  importedMessageEvents,
} from "../../apps/server/src/orchestration-v2/importedHistory.ts";
import { OrchestratorV2 } from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as ProjectStore from "../../apps/server/src/orchestration-v2/ProjectStore.ts";
import * as OrchestrationEventStore from "../../apps/server/src/persistence/OrchestrationEventStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import {
  READ_ONLY_NEVER_POLICY,
  READ_ONLY_ON_REQUEST_POLICY,
  RESTRICTED_GRANULAR_POLICY,
  WORKSPACE_NEVER_POLICY,
} from "../../apps/server/testkit/fixtures/shared.ts";
import * as ProviderReplayHarness from "../../apps/server/testkit/ProviderReplayHarness.ts";
import { compareDatabases } from "./db-compare.ts";
import { claudeRegistryLayer, codexRegistryLayer, pairedRegistryLayer } from "./live-providers.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const probe = getFlag("--probe");
const fake = getFlag("--fake");
const only = getFlag("--scenario")?.split(",");
// A Claude recording's scenario is named claude/<name>.
const keep = getFlag("--keep");
const orders = Number(getFlag("--orders") ?? 0);
for (const [flag, path] of [
  ["--probe", probe],
  ["--fake", fake],
] as const) {
  if (path === undefined || !NodeFS.existsSync(path)) {
    throw new Error(`Missing ${flag} binary: ${path ?? "<unset>"}`);
  }
}

const PROJECT_ID = ProjectId.make("project:turns");
const THREAD = "thread:turns";
const WAIT_MS = 60_000;
const QUIET_MS = 700;
/** How many of Node's runs a scenario it varies in may be matched against. */
const RUNS = 8;
/**
 * The fake waits this long before a plan update, so both servers see two
 * updates at different times. Otherwise a repeated write depends on luck.
 */
const PACE_MS = 20;
/** How long Claude takes to start answering. */
const ANSWER_MS = 500;

type Step =
  | { readonly command: Record<string, unknown> }
  /** Someone adds a file to the project. */
  | { readonly writeFile: string }
  /** The server is killed here, and another one takes over the database. */
  | { readonly crash: true }
  | { readonly waitRun: { threadId: string; ordinal: number; status: string; busy?: boolean } }
  /** Nothing is left to run and nothing is still being stored. */
  | { readonly waitIdle: true }
  /** A provider turn is running and its events have settled. */
  | { readonly waitTurn: { threadId: string } }
  | { readonly waitItem: { threadId: string; type: string } }
  | { readonly respond: Record<string, unknown> }
  /** Messages the thread had before it ran here, written as Node's importers do. */
  | { readonly importMessages: ReadonlyArray<ImportedHistoryMessage> };

type Driver = "codex" | "claudeAgent";

/** One line of a recording. */
interface Entry {
  readonly type?: string;
  readonly frame?: { readonly method?: string; readonly type?: string; readonly id?: number };
}

interface Scenario {
  readonly name: string;
  readonly driver: Driver;
  readonly recording: string;
  /** Node's own runs differ in where a session update lands. */
  readonly nodeVaries?: boolean;
  /** The title both servers' providers write; without it none is asked for. */
  readonly title?: string;
  /** Changes what was recorded, such as cutting it where a process dies. */
  readonly rewrite?: (entries: ReadonlyArray<Entry>) => ReadonlyArray<Entry>;
  readonly policy?: Parameters<
    typeof ProviderReplayHarness.layerWithRegistry
  >[0]["runtimePolicyOverride"];
  readonly steps: (cwd: string) => ReadonlyArray<Step>;
  /** The thread starts as an imported one with this history. */
  readonly imported?: ReadonlyArray<ImportedHistoryMessage>;
  /** A second provider the thread can move to, with its own recording. */
  readonly also?: {
    readonly driver: Driver;
    readonly recording: string;
    readonly rewrite?: Scenario["rewrite"];
  };
}

const create = (
  driver: Driver,
  scenario: string,
  cwd: string,
  model: string,
  extra: Record<string, unknown> = {},
): Step => ({
  command: {
    type: "thread.create",
    commandId: "cmd:create",
    threadId: THREAD,
    projectId: PROJECT_ID,
    // The recordings name the Codex thread after the scenario.
    title: `Replay fixture: ${scenario}`,
    modelSelection: { instanceId: driver, model },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: "main",
    worktreePath: cwd,
    createdBy: "user",
    creationSource: "web",
    ...extra,
  },
});

const send = (
  index: number,
  text: string,
  dispatchMode: Record<string, unknown> = { type: "start_immediately" },
  messageId = `message:turns:${index}`,
): Step => ({
  command: {
    type: "message.dispatch",
    commandId: `cmd:send:${index}`,
    threadId: THREAD,
    messageId,
    text,
    attachments: [],
    dispatchMode,
    createdBy: "user",
    creationSource: "web",
  },
});

const ran = (ordinal: number, status = "completed"): Step => ({
  waitRun: { threadId: THREAD, ordinal, status },
});

const fixture = (driver: Driver, name: string) =>
  NodePath.join(
    import.meta.dirname,
    "../../apps/server/testkit/fixtures",
    name,
    `${driver === "codex" ? "codex" : "claude"}_transcript.ndjson`,
  );

function load(path: string, rewrite?: Scenario["rewrite"]): ProviderReplayTranscript {
  const lines = NodeFS.readFileSync(path, "utf8")
    .split("\n")
    .filter((line) => line.trim() !== "")
    .map((line) => JSON.parse(line) as Record<string, unknown>);
  const [{ type: _, ...header }, ...all] = lines as [Record<string, unknown>, ...Array<Entry>];
  const entries = rewrite?.(all) ?? all;
  return {
    ...header,
    entries: entries.map((line, index) => {
      if (line.frame?.method === "turn/plan/updated") return { ...line, afterMs: PACE_MS };
      // Node writes session updates on their own path, which overtakes the run's
      // events unless Claude's frames arrive one at a time.
      if (header["provider"] === "claudeAgent" && line.type !== "expect_outbound") {
        const before = entries[index - 1];
        // A model takes a while to answer, and the process exits only once the
        // turn's last frame has been stored.
        const wait = before?.type === "expect_outbound" || line.type === "runtime_exit";
        return { ...line, afterMs: wait ? ANSWER_MS : PACE_MS };
      }
      return line;
    }),
  } as unknown as ProviderReplayTranscript;
}

/** The model and prompts a recording was made with. */
function recorded(transcript: ProviderReplayTranscript) {
  const prompts: string[] = [];
  const steers: Array<{ text: string; messageId: string }> = [];
  let model = "";
  for (const entry of transcript.entries) {
    if (entry.type !== "expect_outbound") continue;
    const frame = entry.frame as {
      type?: string;
      method?: string;
      params?: Record<string, unknown>;
      options?: { model?: string };
      message?: { message?: { content?: string | Array<{ text?: string }> } };
    };
    // Claude: the query names the model and each prompt is offered to it.
    if (frame.type === "query.open") model = frame.options?.model ?? model;
    if (frame.type === "prompt.offer") {
      const content = frame.message?.message?.content;
      prompts.push(
        typeof content === "string"
          ? content
          : (content?.find((part) => part.text !== undefined)?.text ?? ""),
      );
    }
    if (frame.method === "thread/start" && typeof frame.params?.["model"] === "string") {
      model = frame.params["model"];
    }
    if (frame.method === "turn/start" || frame.method === "turn/steer") {
      const input = frame.params?.["input"] as Array<{ text?: string }> | undefined;
      const text = input?.find((part) => part.text !== undefined)?.text ?? "";
      if (frame.method === "turn/start") prompts.push(text);
      // The provider echoes this id when it has read the steer.
      else steers.push({ text, messageId: String(frame.params?.["clientUserMessageId"]) });
    }
  }
  return { model, prompts, steers };
}

type Recorded = ReturnType<typeof recorded>;

const scenario = (
  name: string,
  steps: (recording: Recorded) => ReadonlyArray<Step>,
  options: {
    readonly policy?: Scenario["policy"];
    readonly plan?: boolean;
    readonly driver?: Driver;
  } = {},
): Scenario => ({
  name: options.driver === "claudeAgent" ? `claude/${name}` : name,
  driver: options.driver ?? "codex",
  recording: fixture(options.driver ?? "codex", name),
  ...(options.policy === undefined ? {} : { policy: options.policy }),
  steps: (cwd) => {
    const driver = options.driver ?? "codex";
    const recording = recorded(load(fixture(driver, name)));
    const extra = options.plan ? { interactionMode: "plan" } : {};
    return [
      create(driver, name, cwd, recording.model, extra),
      ...steps(recording),
      { waitIdle: true },
    ];
  },
});

/** One turn per recorded prompt. */
const turns = ({ prompts }: Recorded) =>
  prompts.flatMap((prompt, index) => [send(index + 1, prompt), ran(index + 1)]);

/** A turn that asks the user something before it ends. */
const asks =
  (answer: Record<string, unknown>) =>
  ({ prompts }: Recorded): ReadonlyArray<Step> => [
    send(1, prompts[0]!),
    { respond: { threadId: THREAD, commandId: "cmd:respond", ...answer } },
    ran(1),
  ];

const RUN_1 = `run:thread:${encodeURIComponent(THREAD)}:ordinal:1`;

const steered = ({ prompts, steers }: Recorded): ReadonlyArray<Step> => [
  send(1, prompts[0]!),
  { waitTurn: { threadId: THREAD } },
  send(
    2,
    steers[0]?.text ?? prompts[1]!,
    { type: "steer_active", targetRunId: RUN_1 },
    steers[0]?.messageId,
  ),
  ran(1),
];

const queued = ({ prompts }: Recorded): ReadonlyArray<Step> => [
  send(1, prompts[0]!),
  send(2, prompts[1]!, { type: "queue_after_active" }),
  ran(1),
  ran(2),
];

const interrupt: Step = {
  command: { type: "run.interrupt", commandId: "cmd:stop", threadId: THREAD, runId: RUN_1 },
};

const stopped = ({ prompts }: Recorded): ReadonlyArray<Step> => [
  send(1, prompts[0]!),
  { waitTurn: { threadId: THREAD } },
  interrupt,
  ran(1, "interrupted"),
];

const stoppedMidTool = ({ prompts }: Recorded): ReadonlyArray<Step> => [
  send(1, prompts[0]!),
  { waitItem: { threadId: THREAD, type: "command_execution" } },
  interrupt,
  ran(1, "interrupted"),
];

/** Where the first frame of this method or type is. */
const first = (entries: ReadonlyArray<Entry>, kind: string, from = 0) =>
  entries.findIndex(({ frame }, index) => index >= from && (frame?.method ?? frame?.type) === kind);

/** The recording up to that frame, after which the process dies. */
const diesAfter =
  (kind: string) =>
  (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => [
    ...entries.slice(0, first(entries, kind) + 1),
    { type: "runtime_exit", status: "error", afterMs: ANSWER_MS } as Entry,
  ];

/**
 * The first turn up to its first text, and then what a second process plays:
 * the recording's opening again and its second turn.
 */
function splitAtDeath(
  entries: ReadonlyArray<Entry>,
): readonly [ReadonlyArray<Entry>, ReadonlyArray<Entry>] {
  const firstTurn = first(entries, "turn/start");
  const secondTurn = first(entries, "turn/start", firstTurn + 1);
  // A second process resumes the conversation, and does not name it again.
  const opening = entries.slice(0, firstTurn);
  const naming = first(opening, "thread/name/set");
  const afterNaming = opening.findIndex(
    ({ type }, index) => index > naming && type === "expect_outbound",
  );
  const second = [
    ...[...opening.slice(0, naming), ...opening.slice(afterNaming)].map((entry) =>
      entry.frame?.method === "thread/start"
        ? { ...entry, frame: { ...entry.frame, method: "thread/resume" } }
        : entry,
    ),
    // The second process numbers its requests from the start again.
    ...entries
      .slice(secondTurn)
      .map((entry) =>
        entry.frame?.id === entries[secondTurn]!.frame?.id
          ? { ...entry, frame: { ...entry.frame, id: entries[firstTurn]!.frame!.id! } }
          : entry,
      ),
  ];
  return [entries.slice(0, first(entries, "item/agentMessage/delta") + 1), second];
}

/** The process dies during the first of two turns, and a second one replies. */
function diesThenReplies(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const [before, after] = splitAtDeath(entries);
  const exit = { type: "runtime_exit", status: "error", afterMs: ANSWER_MS } as Entry;
  return [...before, exit, ...after];
}

/**
 * Adds requests and their answers after the first turn, moving the later ids
 * up. An optional one may be left out by the client.
 */
const betweenTurns =
  (
    ...added: ReadonlyArray<{
      method: string;
      result?: unknown;
      error?: unknown;
      optional?: boolean;
    }>
  ) =>
  (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
    const at = entries.findIndex(
      ({ type }, index) => index > first(entries, "turn/start") && type === "expect_outbound",
    );
    const id = entries[at]!.frame!.id!;
    const later = (entry: Entry) =>
      entry.frame?.id === undefined || entry.frame.id < id
        ? entry
        : { ...entry, frame: { ...entry.frame, id: entry.frame.id + added.length } };
    return [
      ...entries.slice(0, at),
      ...added.flatMap(({ method, result = {}, error, optional }, index) => [
        {
          type: "expect_outbound",
          frame: { id: id + index, method },
          ...(optional ? { optional } : {}),
        } as Entry,
        {
          type: "emit_inbound",
          frame: { id: id + index, ...(error === undefined ? { result } : { error }) },
        } as unknown as Entry,
      ]),
      ...entries.slice(at).map(later),
    ];
  };

/** What the recorded conversation answered when it was started. */
function started(entries: ReadonlyArray<Entry>): unknown {
  const id = entries[first(entries, "thread/start")]!.frame!.id;
  const answer = entries.find((entry) => entry.type === "emit_inbound" && entry.frame?.id === id);
  return (answer!.frame as { result?: unknown }).result;
}

/** Two turns with something done to the thread between them. */
const between =
  (...changes: ReadonlyArray<Record<string, unknown>>) =>
  ({ prompts }: Recorded): ReadonlyArray<Step> => [
    send(1, prompts[0]!),
    ran(1),
    ...changes.flatMap((change, index): ReadonlyArray<Step> => [
      { command: { commandId: `cmd:change:${index}`, threadId: THREAD, ...change } },
      { waitIdle: true },
    ]),
    send(2, prompts[1]!),
    ran(2),
  ];

const renamed: Scenario = {
  ...scenario("multi_turn", between({ type: "thread.metadata.update", title: "Renamed" })),
  name: "rename_then_send",
  rewrite: betweenTurns({ method: "thread/name/set" }),
};

const unarchived: Scenario = {
  ...scenario("multi_turn", between({ type: "thread.archive" }, { type: "thread.unarchive" })),
  name: "unarchive_then_send",
  // Node unsubscribes the archived thread and resumes it for the next turn.
  // Rust cannot unsubscribe yet, which shows as a difference.
  rewrite: (entries) =>
    betweenTurns(
      { method: "thread/unsubscribe", optional: true },
      { method: "config/read", result: { config: {}, origins: {} } },
      { method: "thread/resume", result: started(entries) },
    )(entries),
};

/** Stop, then a second message on the same thread. */
const stoppedThenSent: Scenario = scenario(
  "turn_interrupt_restart",
  ({ prompts }) => [
    send(1, prompts[0]!),
    { waitItem: { threadId: THREAD, type: "command_execution" } },
    interrupt,
    ran(1, "interrupted"),
    send(2, prompts[1]!),
    ran(2),
  ],
  { driver: "claudeAgent", policy: WORKSPACE_NEVER_POLICY },
);

/** The running turn is replaced by a new message. */
const replaced: Scenario = {
  ...scenario(
    "turn_interrupt_restart",
    ({ prompts }) => [
      send(1, prompts[0]!),
      { waitItem: { threadId: THREAD, type: "command_execution" } },
      send(2, prompts[1]!, { type: "restart_active", targetRunId: RUN_1 }),
      ran(2),
    ],
    { driver: "claudeAgent", policy: WORKSPACE_NEVER_POLICY },
  ),
  name: "claude/restart_active",
  nodeVaries: true,
};

/** The same on Codex, which restarts the run's turn where it is. */
const restartedInPlace: Scenario = (() => {
  // A turn, then one that is stopped mid command, then the message's turn.
  const rewrite = (entries: ReadonlyArray<Entry>) =>
    entries.slice(0, first(entries, "thread/read"));
  const codex = () => recorded(load(fixture("codex", "thread_rollback_to_stopped_turn"), rewrite));
  return {
    name: "restart_active",
    driver: "codex",
    recording: fixture("codex", "thread_rollback_to_stopped_turn"),
    rewrite,
    policy: WORKSPACE_NEVER_POLICY,
    steps: (cwd) => {
      const { prompts, model } = codex();
      return [
        create("codex", "thread_rollback_to_stopped_turn", cwd, model),
        send(1, prompts[0]!),
        ran(1),
        { waitIdle: true },
        send(2, prompts[1]!),
        { waitItem: { threadId: THREAD, type: "command_execution" } },
        send(3, prompts[2]!, { type: "restart_active", targetRunId: RUN_1.replace(/1$/u, "2") }),
        ran(2),
        { waitIdle: true },
      ];
    },
  };
})();

/** A restart that picks another provider, which is told what the turn did. */
const restartedOnClaude: Scenario = (() => {
  const codex = () => recorded(load(fixture("codex", "turn_interrupt_mid_tool")));
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "restart_to_claude",
    driver: "codex",
    recording: fixture("codex", "turn_interrupt_mid_tool"),
    policy: WORKSPACE_NEVER_POLICY,
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => [
      create("codex", "turn_interrupt_mid_tool", cwd, codex().model),
      send(1, codex().prompts[0]!),
      { waitItem: { threadId: THREAD, type: "command_execution" } },
      {
        command: {
          ...(
            send(2, claude().prompts[0]!, { type: "restart_active", targetRunId: RUN_1 }) as {
              command: Record<string, unknown>;
            }
          ).command,
          modelSelection: { instanceId: "claudeAgent", model: claude().model },
        },
      },
      ran(1),
      { waitIdle: true },
    ],
  };
})();

const SCOPE = `checkpoint-scope:thread:${encodeURIComponent(THREAD)}:name:root`;

/**
 * Two turns, then a rewind to the first one's checkpoint and another turn. A
 * file added between the turns stays unless the rewind restores files.
 */
const rewound =
  (restoreFiles: boolean) =>
  ({ prompts }: Recorded): ReadonlyArray<Step> => [
    send(1, prompts[0]!),
    ran(1),
    { writeFile: "added-after-first.txt" },
    send(2, prompts[1]!),
    ran(2),
    {
      command: {
        type: "checkpoint.rollback",
        commandId: "cmd:rewind",
        threadId: THREAD,
        scopeId: SCOPE,
        checkpointId: `checkpoint:scope:${encodeURIComponent(SCOPE)}:name:1`,
        restoreFiles,
      },
    },
    { waitIdle: true },
    send(3, prompts[2]!),
    ran(3),
  ];

/** A first message that names the thread, then a retitle the person asks for. */
const titled: Scenario = {
  ...scenario("simple", ({ prompts }) => [
    {
      command: {
        ...(send(1, prompts[0]!) as { command: Record<string, unknown> }).command,
        titleSeed: "Replay fixture: simple",
      },
    },
    ran(1),
    { waitIdle: true },
    {
      command: {
        type: "thread.metadata.update",
        commandId: "cmd:retitle",
        threadId: THREAD,
        regenerateTitle: true,
      },
    },
  ]),
  name: "titled_thread",
  title: "Fix phone login",
};

const died: Scenario = {
  ...scenario("simple", ({ prompts }) => [send(1, prompts[0]!), ran(1, "failed")]),
  name: "provider_dies",
  rewrite: diesAfter("item/agentMessage/delta"),
};

const claudeDied: Scenario = {
  ...scenario("simple", ({ prompts }) => [send(1, prompts[0]!), ran(1, "failed")], {
    driver: "claudeAgent",
  }),
  name: "claude/provider_dies",
  rewrite: diesAfter("assistant"),
};

const repliedAfter: Scenario = {
  ...scenario("multi_turn", ({ prompts }) => [
    send(1, prompts[0]!),
    ran(1, "failed"),
    { waitIdle: true },
    send(2, prompts[1]!),
    ran(2),
  ]),
  name: "provider_dies_then_reply",
  nodeVaries: true,
  rewrite: diesThenReplies,
};

/**
 * A restarted server resumes the conversation, asks for its goal and names it
 * again, so the second opening has one more exchange and later ids move up.
 */
function diesWithServer(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const [before] = splitAtDeath(entries);
  const firstTurn = first(entries, "turn/start");
  const secondTurn = first(entries, "turn/start", firstTurn + 1);
  const opening = entries.slice(0, firstTurn);
  const resume = first(opening, "thread/start");
  const resumeId = opening[resume]!.frame!.id!;
  const answered = opening.findIndex(
    (entry, index) =>
      index > resume && entry.type === "emit_inbound" && entry.frame?.id === resumeId,
  );
  const moved = (entry: Entry, id: number) => ({ ...entry, frame: { ...entry.frame, id } });
  const later = (entry: Entry) => {
    const id = entry.frame?.id;
    return id === undefined || id <= resumeId ? entry : moved(entry, id + 1);
  };
  const lastId = Math.max(...opening.map((entry) => entry.frame?.id ?? 0));
  const goal = resumeId + 1;
  return [
    ...before,
    ...opening
      .slice(0, answered + 1)
      .map((entry, index) =>
        index === resume ? { ...entry, frame: { ...entry.frame, method: "thread/resume" } } : entry,
      ),
    // The Rust adapter does not ask for goals yet; that shows as a difference.
    {
      type: "expect_outbound",
      frame: { id: goal, method: "thread/goal/get" },
      optional: true,
    } as Entry,
    { type: "emit_inbound", frame: { id: goal, result: { goal: null } } } as unknown as Entry,
    ...opening.slice(answered + 1).map(later),
    ...entries
      .slice(secondTurn)
      .map((entry) =>
        entry.frame?.id === entries[secondTurn]!.frame?.id ? moved(entry, lastId + 2) : entry,
      ),
  ];
}

const restarted: Scenario = {
  ...scenario("multi_turn", ({ prompts }) => [
    send(1, prompts[0]!),
    { waitTurn: { threadId: THREAD } },
    { crash: true },
    ran(2),
  ]),
  name: "server_crash",
  // The program waits on its client, so it lives until the server is killed.
  rewrite: diesWithServer,
};

const scenarios: ReadonlyArray<Scenario> = [
  died,
  claudeDied,
  repliedAfter,
  restarted,
  titled,
  scenario("thread_rollback", rewound(false)),
  { ...scenario("thread_rollback", rewound(true)), name: "rewind_restoring_files" },
  scenario("thread_rollback", rewound(false), { driver: "claudeAgent" }),
  renamed,
  unarchived,
  stoppedThenSent,
  replaced,
  scenario("simple", turns),
  scenario("multi_turn", turns),
  scenario("codex_model_reroute", turns),
  scenario("web_search", turns),
  scenario("command_output_streaming", turns),
  scenario("todo_list", turns, { policy: READ_ONLY_NEVER_POLICY }),
  scenario("proposed_plan", turns, { policy: READ_ONLY_NEVER_POLICY, plan: true }),
  scenario("tool_call_workspace_never", turns, { policy: WORKSPACE_NEVER_POLICY }),
  scenario("tool_call_read_only_on_request", asks({ decision: "accept" }), {
    policy: READ_ONLY_ON_REQUEST_POLICY,
  }),
  scenario("tool_call_restricted_granular", asks({ decision: "accept" }), {
    policy: RESTRICTED_GRANULAR_POLICY,
  }),
  scenario(
    "plan_questions",
    asks({
      answers: {
        schema_preference: "Strict schemas (Recommended)",
      },
    }),
    { policy: READ_ONLY_NEVER_POLICY, plan: true },
  ),
  scenario("queued_turn", queued),
  scenario("message_steering", steered),
  scenario("turn_interrupt", stopped, { policy: WORKSPACE_NEVER_POLICY }),
  scenario("turn_interrupt_mid_tool", stoppedMidTool, { policy: WORKSPACE_NEVER_POLICY }),
  ...(
    [
      ["simple", turns],
      ["multi_turn", turns],
      ["web_search", turns],
      ["command_output_streaming", turns],
      ["tool_call_read_only", turns, READ_ONLY_NEVER_POLICY],
      ["tool_call_workspace_never", turns, WORKSPACE_NEVER_POLICY],
      ["tool_call_read_only_on_request", asks({ decision: "accept" }), READ_ONLY_ON_REQUEST_POLICY],
      ["tool_call_restricted_granular", asks({ decision: "accept" }), RESTRICTED_GRANULAR_POLICY],
      ["queued_turn", queued],
      ["message_steering", steered],
      ["turn_interrupt", stopped, WORKSPACE_NEVER_POLICY],
      ["turn_interrupt_mid_tool", stoppedMidTool, WORKSPACE_NEVER_POLICY],
    ] as const
  ).map(([name, steps, policy]) => ({
    ...scenario(name, steps, {
      driver: "claudeAgent",
      ...(policy === undefined ? {} : { policy }),
    }),
    ...(name === "turn_interrupt_mid_tool" ? { nodeVaries: true } : {}),
  })),
];

/** A send that picks another provider's model. */
const sendWith = (index: number, text: string, instanceId: Driver, model: string): Step => ({
  command: {
    ...(send(index, text) as { command: Record<string, unknown> }).command,
    modelSelection: { instanceId, model },
  },
});

/**
 * Claude is stopped before it takes the prompt with the history, so the next
 * prompt carries it again.
 */
const droppedHandoff: Scenario = (() => {
  const stoppedEarly = () => recorded(load(fixture("claudeAgent", "turn_interrupt")));
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "switch_then_prompt_dropped",
    driver: "codex",
    recording: fixture("codex", "simple"),
    also: {
      driver: "claudeAgent",
      recording: fixture("claudeAgent", "turn_interrupt"),
      // The next message opens a new process, which answers it.
      rewrite: (entries) => [
        ...entries,
        ...(load(fixture("claudeAgent", "simple")).entries as unknown as ReadonlyArray<Entry>),
      ],
    },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      return [
        create("codex", "simple", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        sendWith(2, stoppedEarly().prompts[0]!, "claudeAgent", stoppedEarly().model),
        { waitTurn: { threadId: THREAD } },
        {
          command: {
            type: "run.interrupt",
            commandId: "cmd:stop",
            threadId: THREAD,
            runId: RUN_1.replace(/1$/u, "2"),
          },
        },
        ran(2, "interrupted"),
        { waitIdle: true },
        sendWith(3, claude().prompts[0]!, "claudeAgent", claude().model),
        ran(3),
        { waitIdle: true },
      ];
    },
  };
})();

/** One turn on Codex, then one on Claude, which has to be told what was said. */
const toClaude: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "switch_to_claude",
    driver: "codex",
    recording: fixture("codex", "simple"),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      return [
        create("codex", "simple", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        sendWith(2, claude().prompts[0]!, "claudeAgent", claude().model),
        ran(2),
        { waitIdle: true },
      ];
    },
  };
})();

/** Puts an exchange ahead of the first request of a kind, moving the ids up. */
const beforeRequest =
  (kind: string, method: string, reply: Record<string, unknown>) =>
  (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
    const at = first(entries, kind);
    const id = entries[at]!.frame!.id!;
    return [
      ...entries.slice(0, at),
      { type: "expect_outbound", frame: { id, method } } as Entry,
      { type: "emit_inbound", frame: { id, ...reply } } as unknown as Entry,
      ...entries
        .slice(at)
        .map((entry) =>
          entry.frame?.id === undefined || entry.frame.id < id
            ? entry
            : { ...entry, frame: { ...entry.frame, id: entry.frame.id + 1 } },
        ),
    ];
  };

/** One turn on Claude, then one on Codex, which takes the history into its own. */
const toCodex = (name: string, reply: Record<string, unknown>): Scenario => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name,
    driver: "claudeAgent",
    recording: fixture("claudeAgent", "simple"),
    also: {
      driver: "codex",
      recording: fixture("codex", "simple"),
      // A new thread is told the history before it is named.
      rewrite: beforeRequest("thread/name/set", "thread/inject_items", reply),
    },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      return [
        create("claudeAgent", "simple", cwd, claude().model),
        send(1, claude().prompts[0]!),
        ran(1),
        { waitIdle: true },
        sendWith(2, codex.prompts[0]!, "codex", codex.model),
        ran(2),
        { waitIdle: true },
      ];
    },
  };
};

/**
 * Codex, Claude, then Codex again: the last turn resumes the Codex thread and
 * is told only what it missed.
 */
const andBack: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "switch_and_back",
    driver: "codex",
    recording: fixture("codex", "multi_turn"),
    rewrite: (entries) =>
      betweenTurns(
        { method: "thread/unsubscribe", optional: true },
        { method: "config/read", result: { config: {}, origins: {} } },
        { method: "thread/resume", result: started(entries) },
        { method: "thread/inject_items" },
      )(entries),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "multi_turn")));
      return [
        create("codex", "multi_turn", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        sendWith(2, claude().prompts[0]!, "claudeAgent", claude().model),
        ran(2),
        { waitIdle: true },
        sendWith(3, codex.prompts[1]!, "codex", codex.model),
        ran(3),
        { waitIdle: true },
      ];
    },
  };
})();

const FORK = "thread:fork";

const forkLatest: Step = {
  command: {
    type: "thread.fork",
    commandId: "cmd:fork",
    sourceThreadId: THREAD,
    targetThreadId: FORK,
    sourcePoint: { type: "latest_stable" },
    createdBy: "user",
    creationSource: "web",
  },
};

/** A send to the forked thread. */
const sendFork = (index: number, text: string, extra: Record<string, unknown> = {}): Step => ({
  command: {
    ...(send(index, text) as { command: Record<string, unknown> }).command,
    threadId: FORK,
    ...extra,
  },
});

const ranFork = (ordinal: number): Step => ({
  waitRun: { threadId: FORK, ordinal, status: "completed" },
});

/** A Codex thread forked and continued on Claude, which is told the history. */
const forkToClaude: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "fork_to_claude",
    driver: "codex",
    recording: fixture("codex", "simple"),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      return [
        create("codex", "simple", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        forkLatest,
        sendFork(2, claude().prompts[0]!, {
          modelSelection: { instanceId: "claudeAgent", model: claude().model },
        }),
        ranFork(1),
        { waitIdle: true },
      ];
    },
  };
})();

const FORKED_NATIVE = "01a0d5ed-ffff-7000-8000-000000000001";

/** The second turn runs on a thread Codex forked from the first. */
function forksNatively(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const turn = first(entries, "turn/start");
  const at = entries.findIndex(({ type }, index) => index > turn && type === "expect_outbound");
  const id = entries[at]!.frame!.id!;
  const opened = started(entries) as { thread: { id: string } };
  const source = opened.thread.id;
  const forked = JSON.parse(JSON.stringify(opened).replaceAll(source, FORKED_NATIVE)) as unknown;
  // The turn's own config read is already recorded.
  const added: ReadonlyArray<readonly [string, unknown]> = [
    ["config/read", { config: {}, origins: {} }],
    ["thread/fork", forked],
    ["thread/name/set", {}],
  ];
  const later = entries.slice(at).map((entry) => {
    const moved = JSON.parse(JSON.stringify(entry).replaceAll(source, FORKED_NATIVE)) as Entry;
    return moved.frame?.id === undefined || moved.frame.id < id
      ? moved
      : { ...moved, frame: { ...moved.frame, id: moved.frame.id + added.length } };
  });
  return [
    ...entries.slice(0, at),
    ...added.flatMap(([method, result], index) => [
      { type: "expect_outbound", frame: { id: id + index, method } } as Entry,
      { type: "emit_inbound", frame: { id: id + index, result } } as unknown as Entry,
    ]),
    ...later,
  ];
}

const forkCodex: Scenario = (() => ({
  name: "fork_codex",
  driver: "codex",
  recording: fixture("codex", "multi_turn"),
  rewrite: forksNatively,
  steps: (cwd) => {
    const codex = recorded(load(fixture("codex", "multi_turn")));
    return [
      create("codex", "multi_turn", cwd, codex.model),
      send(1, codex.prompts[0]!),
      ran(1),
      { waitIdle: true },
      forkLatest,
      sendFork(2, codex.prompts[1]!),
      ranFork(1),
      { waitIdle: true },
    ];
  },
}))();

/** A fork worked on with Claude, then merged back into its Codex parent. */
const mergeBack: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "merge_back",
    driver: "codex",
    recording: fixture("codex", "multi_turn"),
    rewrite: betweenTurns({ method: "thread/inject_items" }),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "multi_turn")));
      return [
        create("codex", "multi_turn", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        forkLatest,
        sendFork(2, claude().prompts[0]!, {
          modelSelection: { instanceId: "claudeAgent", model: claude().model },
        }),
        ranFork(1),
        { waitIdle: true },
        {
          command: {
            type: "thread.merge_back",
            commandId: "cmd:merge",
            sourceThreadId: FORK,
            targetThreadId: THREAD,
            sourcePoint: { type: "latest_stable" },
            createdBy: "user",
            creationSource: "web",
          },
        },
        send(3, codex.prompts[1]!),
        ran(2),
        { waitIdle: true },
      ];
    },
  };
})();

const sideChat: Step = {
  command: {
    ...(forkLatest as { command: Record<string, unknown> }).command,
    sideChat: true,
  },
};

/** A side chat on Claude beside a Codex thread: only its first turn is told. */
const sideChatOnClaude: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "multi_turn")));
  return {
    name: "side_chat_on_claude",
    driver: "codex",
    recording: fixture("codex", "simple"),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "multi_turn") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      const selection = { instanceId: "claudeAgent", model: claude().model };
      return [
        create("codex", "simple", cwd, codex.model),
        send(1, codex.prompts[0]!),
        ran(1),
        { waitIdle: true },
        sideChat,
        sendFork(2, claude().prompts[0]!, { modelSelection: selection }),
        ranFork(1),
        { waitIdle: true },
        sendFork(3, claude().prompts[1]!),
        ranFork(2),
        { waitIdle: true },
      ];
    },
  };
})();

const sideChatCodex: Scenario = { ...forkCodex, name: "side_chat_codex" };

/** A message queued behind a Codex turn that asks for Claude. */
const queuedSwitch: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  return {
    name: "queued_switch",
    driver: "codex",
    recording: fixture("codex", "simple"),
    also: { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    steps: (cwd) => {
      const codex = recorded(load(fixture("codex", "simple")));
      return [
        create("codex", "simple", cwd, codex.model),
        send(1, codex.prompts[0]!),
        {
          command: {
            ...(
              send(2, claude().prompts[0]!, { type: "queue_after_active" }) as {
                command: Record<string, unknown>;
              }
            ).command,
            modelSelection: { instanceId: "claudeAgent", model: claude().model },
          },
        },
        ran(1),
        ran(2),
        { waitIdle: true },
      ];
    },
  };
})();

const RESUMED_ELSEWHERE = "01a0d5ed-eeee-7000-8000-000000000001";

/**
 * Codex refuses to resume the thread, so the second turn starts a new one and
 * is told the history.
 */
function resumeFails(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const opened = started(entries) as { thread: { id: string } };
  const source = opened.thread.id;
  const moved = (entry: unknown) =>
    JSON.parse(JSON.stringify(entry).replaceAll(source, RESUMED_ELSEWHERE)) as Entry;
  const second = first(entries, "turn/start", first(entries, "turn/start") + 1);
  const rewritten = [...entries.slice(0, second), ...entries.slice(second).map(moved)];
  return betweenTurns(
    { method: "thread/unsubscribe", optional: true },
    { method: "config/read", result: { config: {}, origins: {} } },
    { method: "thread/resume", error: { code: -32000, message: "no rollout found" } },
    { method: "config/read", result: { config: {}, origins: {} } },
    { method: "thread/start", result: moved(opened) },
    { method: "thread/inject_items" },
    { method: "thread/name/set" },
  )(rewritten);
}

const resumeFallback: Scenario = {
  ...scenario("multi_turn", between({ type: "thread.archive" }, { type: "thread.unarchive" })),
  name: "resume_fails_then_recovers",
  rewrite: resumeFails,
};

/**
 * Codex refuses the history its thread holds, so the next turn leaves that
 * thread and is told what was said.
 */
function historyRejected(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const opened = started(entries) as { thread: { id: string } };
  const source = opened.thread.id;
  const moved = (entry: unknown) =>
    JSON.parse(JSON.stringify(entry).replaceAll(source, RESUMED_ELSEWHERE)) as Entry;
  const second = first(entries, "turn/start", first(entries, "turn/start") + 1);
  const completed = first(entries, "turn/completed");
  const rejected = entries.map((entry, index) => {
    if (index !== completed) return index < second ? entry : moved(entry);
    const frame = JSON.parse(JSON.stringify(entry.frame)) as {
      params: { turn: Record<string, unknown> };
    };
    frame.params.turn["status"] = "failed";
    frame.params.turn["error"] = {
      message: "Invalid 'input[0].content[0].audio_url': string too long.",
      codexErrorInfo: null,
      additionalDetails: null,
    };
    return { ...entry, frame } as Entry;
  });
  return betweenTurns(
    { method: "thread/unsubscribe", optional: true },
    { method: "config/read", result: { config: {}, origins: {} } },
    { method: "thread/start", result: moved(opened) },
    { method: "thread/inject_items" },
    { method: "thread/name/set" },
  )(rejected);
}

const rejectedHistory: Scenario = {
  ...scenario("multi_turn", ({ prompts }) => [
    send(1, prompts[0]!),
    ran(1, "failed"),
    { waitIdle: true },
    send(2, prompts[1]!),
    ran(2),
    { waitIdle: true },
  ]),
  name: "rejected_history",
  rewrite: historyRejected,
};

/** Gives requests from `id` on new numbers, in the order they are made. */
function renumbered(entries: ReadonlyArray<Entry>, id: number): ReadonlyArray<Entry> {
  const numbers = new Map<number, number>();
  return entries.map((entry) => {
    const old = entry.frame?.id;
    if (old === undefined) return entry;
    if (entry.type === "expect_outbound") numbers.set(old, id++);
    const next = numbers.get(old);
    return next === undefined ? entry : { ...entry, frame: { ...entry.frame, id: next } };
  });
}

/**
 * Codex fails while taking the history, which may or may not have reached it,
 * so the next message gets a new thread.
 */
function injectionFails(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const opened = started(entries) as { thread: { id: string } };
  const moved = (entry: unknown) =>
    JSON.parse(JSON.stringify(entry).replaceAll(opened.thread.id, RESUMED_ELSEWHERE)) as Entry;
  const naming = first(entries, "thread/name/set");
  const exchange = (id: number, method: string, reply: Record<string, unknown>) => [
    { type: "expect_outbound", frame: { id, method } } as Entry,
    { type: "emit_inbound", frame: { id, ...reply } } as unknown as Entry,
  ];
  const at = entries[naming]!.frame!.id!;
  return [
    ...entries.slice(0, naming),
    ...exchange(at, "thread/inject_items", {
      error: { code: -32000, message: "the history was lost on the way" },
    }),
    { ...exchange(at + 1, "thread/unsubscribe", { result: {} })[0]!, optional: true } as Entry,
    exchange(at + 1, "thread/unsubscribe", { result: {} })[1]!,
    ...renumbered(
      [
        ...exchange(1, "config/read", { result: { config: {}, origins: {} } }),
        ...exchange(2, "thread/start", { result: moved(opened) }),
        ...exchange(3, "thread/inject_items", { result: {} }),
        ...renumbered(entries.slice(naming).map(moved), 4),
      ],
      at + 2,
    ),
  ];
}

const uncertainDelivery: Scenario = (() => {
  const claude = () => recorded(load(fixture("claudeAgent", "simple")));
  const codex = () => recorded(load(fixture("codex", "simple")));
  return {
    name: "injection_fails_then_recovers",
    driver: "claudeAgent",
    recording: fixture("claudeAgent", "simple"),
    also: { driver: "codex", recording: fixture("codex", "simple"), rewrite: injectionFails },
    steps: (cwd) => [
      create("claudeAgent", "simple", cwd, claude().model),
      send(1, claude().prompts[0]!),
      ran(1),
      { waitIdle: true },
      sendWith(2, codex().prompts[0]!, "codex", codex().model),
      ran(2, "failed"),
      { waitIdle: true },
      sendWith(3, codex().prompts[0]!, "codex", codex().model),
      ran(3),
      { waitIdle: true },
    ],
  };
})();

const IMPORTED: ReadonlyArray<ImportedHistoryMessage> = [
  { role: "user", text: "What is 2+2?", createdAt: "2026-05-01T10:00:00.000Z" },
  { role: "reasoning", text: "Add them.", createdAt: "2026-05-01T10:00:01.000Z" },
  { role: "assistant", text: "4", createdAt: "2026-05-01T10:00:02.000Z" },
];

/** The first message to an imported thread, which tells Claude what was said. */
const imported: Scenario = {
  ...scenario("simple", ({ prompts }) => [send(1, prompts[0]!), ran(1)], {
    driver: "claudeAgent",
  }),
  name: "claude/imported_thread",
  imported: IMPORTED,
};

const handoffs: ReadonlyArray<Scenario> = [
  imported,
  rejectedHistory,
  uncertainDelivery,
  toClaude,
  droppedHandoff,
  restartedInPlace,
  restartedOnClaude,
  toCodex("switch_to_codex", { result: {} }),
  {
    ...toCodex("switch_to_codex_without_injection", {
      error: { code: -32601, message: "no such method" },
    }),
    nodeVaries: true,
  },
  andBack,
  forkToClaude,
  forkCodex,
  mergeBack,
  queuedSwitch,
  resumeFallback,
  sideChatOnClaude,
  {
    ...sideChatCodex,
    steps: (cwd) => forkCodex.steps(cwd).map((step) => (step === forkLatest ? sideChat : step)),
  },
];

/** A fresh repository with one commit, at the same path for both sides. */
function makeRepository(cwd: string) {
  NodeFS.rmSync(cwd, { recursive: true, force: true });
  NodeFS.mkdirSync(cwd, { recursive: true });
  const git = (...args: string[]) =>
    NodeChildProcess.execFileSync("git", args, { cwd, stdio: "pipe" });
  git("init", "-q", "-b", "main");
  git("config", "core.autocrlf", "false");
  git("config", "user.name", "Turn");
  git("config", "user.email", "turn@example.invalid");
  NodeFS.writeFileSync(NodePath.join(cwd, "readme.md"), "start\n");
  git("add", "-A");
  git("commit", "-q", "-m", "start");
}

const databaseLayer = (dbPath: string) =>
  SqlitePersistence.layerFromPath(dbPath).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)),
  );

async function seed(dbPath: string, cwd: string) {
  const at = DateTime.formatIso(DateTime.makeUnsafe(Date.parse("2026-06-01T12:00:00.000Z")));
  const database = databaseLayer(dbPath);
  await Effect.runPromise(
    Effect.gen(function* () {
      const eventStore = yield* OrchestrationEventStore.OrchestrationEventStore;
      const projects = yield* ProjectStore.ProjectStoreV2;
      const created = yield* eventStore.appendProjectEvent({
        eventId: EventId.make("ev:turns:project"),
        type: "project.created",
        aggregateKind: "project",
        aggregateId: PROJECT_ID,
        occurredAt: at as never,
        commandId: CommandId.make("cmd:turns:project"),
        causationEventId: null,
        correlationId: null,
        payload: {
          projectId: PROJECT_ID,
          title: "Turns",
          workspaceRoot: cwd,
          defaultModelSelection: null,
          defaultThreadEnvMode: "local",
          scripts: [],
          createdAt: at,
          updatedAt: at,
        },
        metadata: {},
      });
      yield* projects.apply(created);
    }).pipe(
      Effect.provide(
        Layer.mergeAll(OrchestrationEventStore.layer, ProjectStore.layer).pipe(
          Layer.provide(database),
        ),
      ),
      Effect.scoped,
    ) as Effect.Effect<void>,
  );
}

function query(dbPath: string, sql: string, ...params: Array<string | number>) {
  const database = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    database.exec("PRAGMA busy_timeout = 5000");
    return database.prepare(sql).all(...params) as Array<Record<string, unknown>>;
  } finally {
    database.close();
  }
}

const busy = (dbPath: string) =>
  query(
    dbPath,
    `SELECT 1 FROM orchestration_v2_effect_outbox
     WHERE status IN ('pending', 'running') AND effect_type IN
       ('provider-turn.start', 'provider-turn.interrupt', 'provider-turn.steer',
        'runtime-request.respond', 'checkpoint.capture', 'provider-thread.rollback',
        'thread-title.generate', 'provider-session.apply-thread-title') LIMIT 1`,
  ).length > 0;

/** Waits until the providers' events have stopped arriving. */
function quiet(dbPath: string) {
  let last = -1;
  let since = 0;
  return () => {
    const count = Number(query(dbPath, "SELECT COUNT(*) AS n FROM orchestration_events")[0]?.["n"]);
    if (count !== last) {
      last = count;
      since = performance.now();
    }
    return performance.now() - since >= QUIET_MS;
  };
}

const until = Effect.fn("CompareTurns.until")(function* (what: string, done: () => boolean) {
  for (let waited = 0; !done(); waited += 20) {
    if (waited > WAIT_MS) return yield* Effect.die(new Error(`timed out waiting for ${what}`));
    yield* Effect.sleep("20 millis");
  }
});

async function runNode(
  scenario: Scenario,
  dbPath: string,
  folder: string,
  steps: ReadonlyArray<Step>,
  restarted = false,
) {
  let setup: Record<string, unknown> = {};
  const transcript = load(scenario.recording, scenario.rewrite);
  const context = {
    fake: fake!,
    dir: folder,
    record: (given: Record<string, unknown>) => {
      setup = given;
    },
    released: () => {},
    resumed: restarted,
  };
  const also = scenario.also;
  const registry =
    also === undefined
      ? (scenario.driver === "codex" ? codexRegistryLayer : claudeRegistryLayer)(
          transcript,
          context,
        )
      : pairedRegistryLayer(
          { driver: scenario.driver, transcript },
          { driver: also.driver, transcript: load(also.recording, also.rewrite) },
          context,
        );
  const layer = ProviderReplayHarness.layerWithRegistry(
    {
      name: `turns-${scenario.name}`,
      ...(scenario.policy === undefined ? {} : { runtimePolicyOverride: scenario.policy }),
    },
    registry as never,
    {
      databaseLayer: databaseLayer(dbPath) as never,
      ...(restarted ? { recoverOnStartup: true, continueThreadsAfterServerUpdate: true } : {}),
      // Node's replay server has no provider instances to write with, so the
      // title is given to it. compare-titles.ts compares the writing itself.
      ...(scenario.title === undefined
        ? {}
        : {
            textGeneration: {
              generateThreadTitle: () => Effect.succeed({ title: scenario.title! }),
            },
          }),
    },
  );
  const program = Effect.gen(function* () {
    const orchestrator = yield* OrchestratorV2;
    for (const step of steps) {
      if ("crash" in step) {
        // As if the server had been killed: nothing is shut down or written.
        process.exit(0);
      } else if ("command" in step) {
        yield* orchestrator.dispatch(step.command as never).pipe(Effect.ignore);
      } else if ("importMessages" in step) {
        const sink = yield* EventSink.EventSinkV2;
        const projections = yield* ProjectionStore.ProjectionStoreV2;
        const { thread } = yield* projections.getThreadProjection(ThreadId.make(THREAD));
        yield* sink
          .write({
            events: [
              {
                id: EventId.make("ev:turns:imported"),
                type: "thread.metadata-updated",
                threadId: thread.id,
                occurredAt: thread.updatedAt,
                payload: { ...thread, historyOrigin: "v1_import" },
              },
              ...step.importMessages.flatMap((message, index) =>
                importedMessageEvents({ prefix: "turns", threadId: thread.id, index, message }),
              ),
            ],
          })
          .pipe(Effect.orDie);
      } else if ("writeFile" in step) {
        NodeFS.writeFileSync(
          NodePath.join(NodePath.dirname(dbPath), "repo", step.writeFile),
          "added\n",
        );
      } else if ("waitRun" in step) {
        const wait = step.waitRun;
        yield* until(`run ${wait.ordinal} to be ${wait.status}`, () => {
          const [run] = query(
            dbPath,
            `SELECT status FROM orchestration_v2_projection_runs
             WHERE thread_id = ? AND ordinal = ?`,
            wait.threadId,
            wait.ordinal,
          );
          return run?.["status"] === wait.status && (wait.busy === true || !busy(dbPath));
        });
      } else if ("waitIdle" in step) {
        const events = quiet(dbPath);
        yield* until("the server to be idle", () => !busy(dbPath) && events());
      } else if ("waitTurn" in step) {
        yield* until("a running provider turn", () => {
          return (
            query(
              dbPath,
              `SELECT 1 FROM orchestration_v2_projection_provider_turns
               WHERE thread_id = ? AND status = 'running'`,
              step.waitTurn.threadId,
            ).length > 0
          );
        });
        yield* until("events to settle", quiet(dbPath));
      } else if ("waitItem" in step) {
        yield* until(`a ${step.waitItem.type} item`, () => {
          return (
            query(
              dbPath,
              `SELECT 1 FROM orchestration_v2_projection_turn_items
               WHERE thread_id = ? AND type = ?`,
              step.waitItem.threadId,
              step.waitItem.type,
            ).length > 0
          );
        });
        yield* until("events to settle", quiet(dbPath));
      } else {
        let request: unknown;
        yield* until("a pending request", () => {
          request = query(
            dbPath,
            `SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ? AND status = 'pending'`,
            String(step.respond["threadId"]),
          )[0]?.["runtime_request_id"];
          return request !== undefined;
        });
        yield* until("events to settle", quiet(dbPath));
        yield* orchestrator
          .dispatch({
            ...step.respond,
            type: "runtime-request.respond",
            requestId: request,
          } as never)
          .pipe(Effect.orDie);
      }
    }
  });
  await Effect.runPromise(
    program.pipe(Effect.provide(layer as never), Effect.scoped) as Effect.Effect<void>,
  );
  return setup;
}

/** Numbers each random id and clock time by where it first appears. */
function numbering() {
  const seen = new Map<string, string>();
  const number = (kind: string) => (value: string) => {
    let name = seen.get(value);
    if (name === undefined) {
      name = `<${kind}-${seen.size}>`;
      seen.set(value, name);
    }
    return name;
  };
  return (text: string) =>
    text
      .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g, "<time>")
      .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, number("uuid"));
}

/** What a server wrote to the provider program, and what the recording made of it. */
function frames(path: string) {
  const rename = numbering();
  // Claude's control requests carry a random id of no fixed shape.
  const requests = new Map<string, string>();
  const request = (_: string, id: string) => {
    const name = requests.get(id) ?? `<request-${requests.size}>`;
    requests.set(id, name);
    return `"request_id":"${name}"`;
  };
  return NodeFS.readFileSync(path, "utf8")
    .split("\n")
    .filter((line) => line.trim() !== "")
    .map((line) => JSON.parse(line) as Record<string, unknown>)
    .flatMap((entry) =>
      typeof entry["in"] === "string"
        ? [
            rename(JSON.stringify(sorted(JSON.parse(entry["in"])))).replace(
              /"request_id":"([^"]+)"/g,
              request,
            ),
          ]
        : [],
    );
}

function sorted(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value)
      .toSorted(([left], [right]) => left.localeCompare(right))
      .map(([key, entry]) => [key, sorted(entry)]),
  );
}

/**
 * Whether two runs stored the same events and only placed session updates
 * differently. Node stores those apart from the run's events, so their position
 * can depend on how far behind the run is. Such a run still counts as different.
 */
function onlySessionPosition(nodeDb: string, rustDb: string) {
  const read = (dbPath: string) => {
    const rows = query(
      dbPath,
      "SELECT event_type, payload_json FROM orchestration_events ORDER BY sequence",
    );
    const session = (row: Record<string, unknown>) =>
      row["event_type"] === "provider-session.updated";
    const numbered = (ordered: typeof rows) => {
      const rename = numbering();
      return ordered
        .map(
          (row) =>
            `${String(row["event_type"])} ${rename(JSON.stringify(sorted(JSON.parse(String(row["payload_json"])))))}`,
        )
        .join("\n");
    };
    return {
      inOrder: numbered(rows),
      apart: numbered([...rows.filter((row) => !session(row)), ...rows.filter(session)]),
    };
  };
  const node = read(nodeDb);
  const rust = read(rustDb);
  return node.inOrder !== rust.inOrder && node.apart === rust.apart;
}

/** Where a run put each session update, as `position:status` among the other events. */
function order(dbPath: string) {
  const rows = query(
    dbPath,
    "SELECT event_type, payload_json FROM orchestration_events ORDER BY sequence",
  );
  let others = 0;
  const news: string[] = [];
  for (const row of rows) {
    if (row["event_type"] !== "provider-session.updated") {
      others += 1;
      continue;
    }
    const session = JSON.parse(String(row["payload_json"])) as Record<string, unknown>;
    const before = rows[rows.indexOf(row) + 1]?.["event_type"] ?? "the end";
    news.push(`${others}:${String(session["status"])} before ${String(before)}`);
  }
  return `${others} events; session updates at ${news.join(", ")}`;
}

/** Runs one scenario `orders` times on each server and counts the orders stored. */
async function countOrders(scenario: Scenario) {
  const folder = folderOf(scenario.name);
  const counts = new Map<string, { node: number; rust: number }>();
  const count = (side: "node" | "rust", dbPath: string) => {
    const key = order(dbPath);
    const found = counts.get(key) ?? { node: 0, rust: 0 };
    found[side] += 1;
    counts.set(key, found);
  };
  let setup: Record<string, unknown> = {};
  for (const side of ["node", "rust"] as const) {
    for (let again = 0; again < orders; again += 1) {
      NodeFS.rmSync(folder, { recursive: true, force: true });
      NodeFS.mkdirSync(folder, { recursive: true });
      const cwd = NodePath.join(folder, "repo");
      const base = NodePath.join(folder, "base.sqlite");
      makeRepository(cwd);
      await seed(base, cwd);
      let steps = scenario.steps(cwd);
      if (scenario.imported !== undefined) {
        const [created, ...rest] = steps;
        await runNode(scenario, base, folder, [created!, { importMessages: scenario.imported }]);
        steps = rest;
      }
      const killed = steps.findIndex((step) => "crash" in step);
      const survivors = steps.slice(killed + 1);
      const db = NodePath.join(folder, `${side}.sqlite`);
      NodeFS.copyFileSync(base, db);
      if (side === "node") {
        if (killed >= 0) {
          NodeChildProcess.spawnSync(
            process.execPath,
            [...process.argv.slice(1), "--keep", root, "--crash-phase", scenario.name],
            { encoding: "utf8", timeout: 180_000 },
          );
        }
        setup = await runNode(scenario, db, folder, survivors, killed >= 0);
      } else {
        // The Rust server takes its program's setup from a Node run.
        if (again === 0 && orders > 0 && Object.keys(setup).length === 0) {
          const scratch = NodePath.join(folder, "setup.sqlite");
          NodeFS.copyFileSync(base, scratch);
          setup = await runNode(scenario, scratch, folder, survivors, killed >= 0);
          makeRepository(cwd);
        }
        if (killed >= 0) runRust(scenario, folder, setup, steps.slice(0, killed + 1));
        const ran = runRust(scenario, folder, setup, survivors);
        if (ran.status !== 0) {
          console.log(`    rust run ${again} failed: ${ran.stderr.slice(-500)}`);
          continue;
        }
      }
      count(side, db);
    }
  }
  console.log(`orders of ${scenario.name}, ${orders} runs each:`);
  for (const [key, found] of [...counts].toSorted((a, b) => b[1].node - a[1].node)) {
    console.log(`  node ${found.node}  rust ${found.rust}  ${key}`);
  }
}

/** The project folder's files, as a run left them. */
const files = (cwd: string) =>
  NodeFS.readdirSync(cwd)
    .filter((name) => name !== ".git")
    .map((name) => `${name}: ${NodeFS.readFileSync(NodePath.join(cwd, name), "utf8")}`)
    .join("");

const root = keep ?? NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "rust-turns-"));
NodeFS.mkdirSync(root, { recursive: true });
const all = [...scenarios, ...handoffs];
const selected = only ? all.filter(({ name }) => only.includes(name)) : all;
let exact = 0;

const folderOf = (name: string) => NodePath.resolve(root, name.replace("/", "-"));

// The first server of a crash scenario runs in its own process, to be killed.
const crashing = all.find(({ name }) => name === getFlag("--crash-phase"));
if (crashing !== undefined) {
  const folder = folderOf(crashing.name);
  const steps = crashing.steps(NodePath.join(folder, "repo"));
  await runNode(crashing, NodePath.join(folder, "node.sqlite"), folder, steps);
  throw new Error(`${crashing.name} did not reach its crash`);
}

/** One run of the Rust server over these steps. */
function runRust(
  scenario: Scenario,
  folder: string,
  setup: Record<string, unknown>,
  steps: ReadonlyArray<Step>,
) {
  const script = NodePath.join(folder, "script.json");
  NodeFS.writeFileSync(
    script,
    JSON.stringify({
      setup: {
        ...setup,
        driver: scenario.driver,
        ...(scenario.title === undefined
          ? {}
          : {
              instanceEnvironment: [
                ...(setup["instanceEnvironment"] as Array<Record<string, unknown>>),
                {
                  name: "OCEAN_FAKE_REPLY",
                  value: JSON.stringify({ title: scenario.title, needsRefinement: false }),
                },
              ],
            }),
      },
      dir: folder,
      streamingMode: "turn",
      steps,
      ...(scenario.policy === undefined ? {} : { policy: scenario.policy }),
    }),
  );
  return NodeChildProcess.spawnSync(probe!, [NodePath.join(folder, "rust.sqlite"), script], {
    encoding: "utf8",
    timeout: 180_000,
  });
}

/** How Rust's run differs from one of Node's: tables, files and frames sent. */
function differences(
  nodeDb: string,
  rustDb: string,
  folder: string,
  nodeFiles: string,
  rustFiles: string,
) {
  const problems: string[] = [];
  if (nodeFiles !== rustFiles) {
    problems.push(
      `the project folder: node=${JSON.stringify(nodeFiles)} rust=${JSON.stringify(rustFiles)}`,
    );
  }
  const compared = compareDatabases(nodeDb, rustDb, {
    renameEach: numbering,
    // A plan step's duration is wall-clock time between two frames.
    measured: (object) =>
      typeof object["durationMs"] === "number" && /^step-/.test(String(object["id"]))
        ? { ...object, durationMs: "<ms>" }
        : object,
    columns: {
      orchestration_v2_effect_outbox: [
        "effect_id",
        "command_id",
        "thread_id",
        "effect_type",
        "payload_json",
        "status",
      ],
    },
  });
  problems.push(...compared.problems);
  let sent = 0;
  // A second program has its own logs.
  for (const [program, of] of [
    ["the provider", folder],
    ["the second provider", NodePath.join(folder, "second")],
  ] as const) {
    if (!NodeFS.existsSync(NodePath.join(of, "node.log.ndjson"))) continue;
    const nodeFrames = frames(NodePath.join(of, "node.log.ndjson"));
    const rustLog = NodePath.join(of, "rust.log.ndjson");
    const rustFrames = NodeFS.existsSync(rustLog) ? frames(rustLog) : [];
    sent += nodeFrames.length;
    for (let index = 0; index < Math.max(nodeFrames.length, rustFrames.length); index += 1) {
      if (nodeFrames[index] === rustFrames[index]) continue;
      // Long frames are shown from where they part.
      const [node = "", rust = ""] = [nodeFrames[index], rustFrames[index]];
      let at = 0;
      while (at < node.length && node[at] === rust[at]) at += 1;
      const from = Math.max(0, at - 120);
      problems.push(
        `frame ${index} to ${program}: node=…${node.slice(from, from + 400)} rust=…${rust.slice(from, from + 400)}`,
      );
      break;
    }
  }
  return { problems, rows: compared.rows, events: compared.events, sent };
}

if (orders > 0) {
  for (const scenario of selected) await countOrders(scenario);
  if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
  process.exit(0);
}

for (const scenario of selected) {
  const folder = folderOf(scenario.name);
  NodeFS.rmSync(folder, { recursive: true, force: true });
  NodeFS.mkdirSync(folder, { recursive: true });
  const cwd = NodePath.join(folder, "repo");
  const base = NodePath.join(folder, "base.sqlite");
  const nodeDb = NodePath.join(folder, "node.sqlite");
  const rustDb = NodePath.join(folder, "rust.sqlite");
  makeRepository(cwd);
  await seed(base, cwd);
  NodeFS.copyFileSync(base, nodeDb);
  NodeFS.copyFileSync(base, rustDb);
  let steps = scenario.steps(cwd);
  const problems: string[] = [];
  let rows = 0;
  let events = 0;
  let sent = 0;
  let matched = "";
  try {
    if (scenario.imported !== undefined) {
      // Both servers start from the thread as imported.
      const [created, ...rest] = steps;
      await runNode(scenario, base, folder, [created!, { importMessages: scenario.imported }]);
      NodeFS.copyFileSync(base, nodeDb);
      NodeFS.copyFileSync(base, rustDb);
      steps = rest;
    }
    const killed = steps.findIndex((step) => "crash" in step);
    const survivors = steps.slice(killed + 1);
    if (killed >= 0) {
      const first = NodeChildProcess.spawnSync(
        process.execPath,
        [...process.argv.slice(1), "--keep", root, "--crash-phase", scenario.name],
        { encoding: "utf8", timeout: 180_000 },
      );
      if (first.status !== 0) problems.push(`the first server: ${first.stderr.slice(-1500)}`);
    }
    const setup = await runNode(scenario, nodeDb, folder, survivors, killed >= 0);
    const nodeFiles = files(cwd);
    makeRepository(cwd);
    if (killed >= 0) runRust(scenario, folder, setup, steps.slice(0, killed + 1));
    const rust = runRust(scenario, folder, setup, survivors);
    if (rust.status !== 0) problems.push(`chat_probe ${rust.status}: ${rust.stderr.slice(-2000)}`);
    else if (rust.stderr.trim() !== "") console.log(rust.stderr.slice(-1500));
    const rustFiles = files(cwd);
    let found = differences(nodeDb, rustDb, folder, nodeFiles, rustFiles);
    // Node stores a session update apart from the run's events, so where it
    // lands can differ between its own runs. Rust passes only if it matches one
    // of them in full, so anything Node never does still shows.
    for (
      let again = 2;
      scenario.nodeVaries && found.problems.length > 0 && again <= RUNS;
      again++
    ) {
      const nextDb = NodePath.join(folder, `node-${again}.sqlite`);
      NodeFS.copyFileSync(base, nextDb);
      makeRepository(cwd);
      await runNode(scenario, nextDb, folder, survivors, killed >= 0);
      const next = differences(nextDb, rustDb, folder, files(cwd), rustFiles);
      if (next.problems.length === 0) {
        found = next;
        matched = ` (Node run ${again} of its own orders)`;
      }
    }
    rows = found.rows;
    events = found.events;
    sent = found.sent;
    problems.push(...found.problems);
  } catch (error) {
    problems.push(String(error).slice(0, 1500));
  }
  if (problems.length === 0) {
    exact += 1;
    console.log(
      `exact  ${scenario.name}: ${events} events, ${rows} rows, ${sent} frames sent${matched}`,
    );
  } else {
    const position = NodeFS.existsSync(rustDb) && onlySessionPosition(nodeDb, rustDb);
    console.log(
      `DIFFER ${scenario.name}${position ? " (only where session updates sit among the events)" : ""}`,
    );
    for (const problem of problems.slice(0, 8)) console.log(`    ${problem.slice(0, 900)}`);
  }
}
console.log(`${exact}/${selected.length} chat scenarios exact`);
if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
process.exit(exact === selected.length ? 0 : 1);
