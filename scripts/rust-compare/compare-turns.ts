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
import * as Context from "effect/Context";
import * as Layer from "effect/Layer";
import * as OrchestratorMcpService from "../../apps/server/src/mcp/OrchestratorMcpService.ts";
import * as ProviderAdapterRegistry from "../../apps/server/src/orchestration-v2/ProviderAdapterRegistry.ts";
import * as ThreadLaunchService from "../../apps/server/src/orchestration-v2/ThreadLaunchService.ts";
import * as RemoteDelegation from "../../apps/server/src/peer/RemoteDelegation.ts";
import * as ProjectService from "../../apps/server/src/project/ProjectService.ts";
import * as ProviderRegistry from "../../apps/server/src/provider/ProviderRegistry.ts";
import * as ScheduledTaskService from "../../apps/server/src/scheduledTasks/ScheduledTaskService.ts";
import * as SecretRequests from "../../apps/server/src/secrets/SecretRequests.ts";
import * as GitVcsDriver from "../../apps/server/src/vcs/GitVcsDriver.ts";

import * as CommandReceiptStore from "../../apps/server/src/orchestration-v2/CommandReceiptStore.ts";
import * as DelegatedTaskQuestionReactor from "../../apps/server/src/orchestration-v2/DelegatedTaskQuestionReactor.ts";
import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import {
  type ImportedHistoryMessage,
  importedMessageEvents,
} from "../../apps/server/src/orchestration-v2/importedHistory.ts";
import { OrchestratorV2 } from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as ProjectStore from "../../apps/server/src/orchestration-v2/ProjectStore.ts";
import * as ThreadManagementService from "../../apps/server/src/orchestration-v2/ThreadManagementService.ts";
import * as OrchestrationEventStore from "../../apps/server/src/persistence/OrchestrationEventStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import * as ServerSettings from "../../apps/server/src/serverSettings.ts";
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
const listScenarios = args.includes("--list-scenarios");
for (const [flag, path] of [
  ["--probe", probe],
  ["--fake", fake],
] as const) {
  if (!listScenarios && (path === undefined || !NodeFS.existsSync(path))) {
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
  /** An agent's thread call, whose answer is compared. */
  | {
      readonly call:
        | { readonly send: Record<string, unknown> }
        | { readonly wait: Record<string, unknown> }
        | { readonly interrupt: Record<string, unknown> }
        /** `task_status` of the parent's task. */
        | { readonly status: TaskRead }
        /** `task_cancel` of it. */
        | { readonly cancel: TaskCancel }
        /** A `wait` for it, which either times out or lasts until the task ends. */
        | { readonly awaitTask: TaskRead & { readonly timeoutMs: number; readonly ends: boolean } };
    }
  /** The thread's worktree moves to this folder, a repository of its own. */
  | { readonly moveWorktree: string }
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
  readonly label?: string;
  readonly frame?: { readonly method?: string; readonly type?: string; readonly id?: number };
}

interface TaskRead {
  readonly parentThreadId: string;
  readonly taskId: string;
  readonly providerInstanceId: string;
  readonly acknowledge: boolean;
  readonly acknowledgeCommandId: string;
}

interface TaskCancel {
  readonly parentThreadId: string;
  readonly taskId: string;
  readonly providerInstanceId: string;
  readonly reason: string;
  readonly requestNamespace: string;
  readonly requestKey: string;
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
  /** The `agentFeedback.mode` setting of both servers. */
  readonly feedback?: "on-request" | "auto";
  /** After a crash both servers take over what the killed Node server left, as an upgrade does. */
  readonly takesOver?: boolean;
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
        return { afterMs: wait ? ANSWER_MS : PACE_MS, ...line };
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

/** Long enough for a change to reach a turn that is still running. */
const LINGER_MS = 5_000;

/**
 * The first turn ends late, or only after a request the client makes while it
 * runs: the recording waits for that request before it sends the end.
 */
const lingers =
  (end: (entry: Entry) => boolean, awaited?: string, ms = LINGER_MS) =>
  (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
    const at = entries.findIndex(end);
    if (awaited === undefined) {
      return entries.map((entry, index) =>
        index === at ? ({ ...entry, afterMs: ms } as Entry) : entry,
      );
    }
    const asked = entries
      .slice(0, at)
      .filter((entry) => entry.type === "expect_outbound" && entry.frame?.id !== undefined);
    const id = Math.max(...asked.map((entry) => entry.frame!.id!)) + 1;
    const later = (entry: Entry) =>
      entry.frame?.id === undefined || entry.frame.id < id
        ? entry
        : { ...entry, frame: { ...entry.frame, id: entry.frame.id + 1 } };
    return [
      ...entries.slice(0, at),
      { type: "expect_outbound", frame: { id, method: awaited } } as Entry,
      { type: "emit_inbound", frame: { id, result: {} } } as unknown as Entry,
      ...entries.slice(at).map(later),
    ];
  };

/** The thread's model is changed while its first turn runs. */
function changedMidTurn(
  name: string,
  driver: Driver,
  change: (model: string) => Record<string, unknown>,
  rewrite: Scenario["rewrite"],
): Scenario {
  const base = scenario(
    "multi_turn",
    (recording) => {
      const { prompts, model } = recording;
      return [
        send(1, prompts[0]!),
        { waitTurn: { threadId: THREAD } },
        {
          command: {
            type: "thread.model-selection.set",
            commandId: "cmd:model",
            threadId: THREAD,
            modelSelection: { instanceId: driver, ...change(model) },
          },
        },
        ran(1),
        { waitIdle: true },
        send(2, prompts[1]!),
        ran(2),
      ];
    },
    { driver },
  );
  return { ...base, name, ...(rewrite === undefined ? {} : { rewrite }) };
}

const claudeResult = (entry: Entry) =>
  (entry.frame as { type?: string } | undefined)?.type === "result";

const modelChanges: ReadonlyArray<Scenario> = [
  changedMidTurn(
    "tier_mid_turn",
    "codex",
    (model) => ({ model, options: [{ id: "serviceTier", value: "fast" }] }),
    (entries) => {
      // The next turn's selection loads the thread again, with its new config.
      const read = entries.find((entry) => entry.frame?.method === "config/read")!;
      const answer = entries.find(
        (entry) => entry.type === "emit_inbound" && entry.frame?.id === read.frame!.id,
      )!;
      const reloaded = betweenTurns(
        { method: "config/read", result: (answer.frame as { result?: unknown }).result },
        { method: "thread/resume", result: started(entries) },
      )(entries);
      return lingers(
        (entry) => entry.type === "emit_inbound" && entry.frame?.method === "turn/completed",
        "thread/settings/update",
      )(reloaded);
    },
  ),
  changedMidTurn(
    "claude/effort_mid_turn",
    "claudeAgent",
    (model) => ({ model, options: [{ id: "effort", value: "low" }] }),
    lingers(claudeResult),
  ),
  changedMidTurn(
    "claude/model_mid_turn",
    "claudeAgent",
    () => ({ model: "claude-sonnet-5-6" }),
    lingers(claudeResult),
  ),
];

/** A call an agent's tool makes about the test thread. */
const call = (kind: "send" | "wait" | "interrupt", input: Record<string, unknown>): Step => {
  const full = { projectId: PROJECT_ID, threadId: THREAD, ...input };
  return {
    call: kind === "send" ? { send: full } : kind === "wait" ? { wait: full } : { interrupt: full },
  };
};

const sent = (index: number, text: string, mode: string, messageId = `message:call:${index}`) =>
  call("send", {
    commandId: `cmd:call:${index}`,
    messageId,
    text,
    attachments: [],
    mode,
    createdBy: "agent",
    creationSource: "mcp",
  });

const waited = (extra: Record<string, unknown> = {}) =>
  call("wait", { timeoutMs: 30_000, ...extra });

const stopCall = (index: number, extra: Record<string, unknown> = {}) =>
  call("interrupt", { commandId: `cmd:call:${index}`, ...extra });

/** How a launched thread ended, told to the thread that launched it. */
const launchNotice = (messageId: string): Step => ({
  command: {
    type: "message.dispatch",
    commandId: "server:launch-notice:other",
    threadId: THREAD,
    messageId,
    text: "The thread you launched ended: completed.",
    notification: {
      source: { kind: "system", launchedThreadId: "thread:other" },
      threads: [{ threadId: "thread:other" }],
      outcome: "completed",
      summary: "Launched thread completed",
    },
    attachments: [],
    dispatchMode: { type: "queue_after_active" },
    createdBy: "agent",
    creationSource: "server",
  },
});

/** The second turn ends without saying anything. */
const saysNothingSecond = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  const second = first(entries, "turn/start", first(entries, "turn/start") + 1);
  return entries.filter((entry, index) => {
    const frame = entry.frame as { method?: string; params?: { item?: { type?: string } } };
    return (
      index < second ||
      entry.type !== "emit_inbound" ||
      (frame.method !== "item/agentMessage/delta" && frame.params?.item?.type !== "agentMessage")
    );
  });
};

const threadCalls: ReadonlyArray<Scenario> = [
  // A wake that ends without a reply leaves the report of the run before it.
  {
    ...scenario("multi_turn", ({ prompts }) => [
      send(1, prompts[0]!),
      ran(1),
      { waitIdle: true },
      launchNotice("message:notice"),
      ran(2),
      { waitIdle: true },
      waited({ untilDelegatedWorkSettled: true }),
    ]),
    name: "wait_after_silent_wake",
    rewrite: saysNothingSecond,
  },
  {
    ...scenario("queued_turn", ({ prompts }) => [
      sent(1, prompts[0]!, "auto"),
      { waitTurn: { threadId: THREAD } },
      sent(2, prompts[1]!, "queue"),
      waited({ runId: RUN_1 }),
      waited({ untilDelegatedWorkSettled: true }),
      sent(3, "Steer an idle thread", "steer"),
      call("send", {
        projectId: "project:other",
        commandId: "cmd:call:4",
        messageId: "message:call:4",
        text: "Elsewhere",
        attachments: [],
        mode: "auto",
        createdBy: "agent",
        creationSource: "mcp",
      }),
      stopCall(5),
      stopCall(6, { runId: RUN_1 }),
      waited({ runId: "run:none" }),
    ]),
    name: "thread_calls",
    // Still running while the second message is queued behind it.
    rewrite: lingers(
      (entry) => entry.type === "emit_inbound" && entry.frame?.method === "turn/completed",
    ),
  },
  {
    ...scenario("message_steering", ({ prompts, steers }) => [
      sent(1, prompts[0]!, "auto"),
      { waitTurn: { threadId: THREAD } },
      sent(2, steers[0]?.text ?? prompts[1]!, "auto", steers[0]?.messageId),
      waited({ runId: RUN_1 }),
    ]),
    name: "thread_steer_call",
  },
  {
    ...scenario(
      "turn_interrupt",
      ({ prompts }) => [
        sent(1, prompts[0]!, "auto"),
        { waitTurn: { threadId: THREAD } },
        waited({ runId: RUN_1, timeoutMs: 100 }),
        stopCall(2),
        waited({ runId: RUN_1 }),
        { waitIdle: true },
        stopCall(3),
      ],
      { driver: "claudeAgent" },
    ),
    name: "claude/thread_interrupt_call",
  },
];

const CHILD_THREAD = `thread:delegated-task:${encodeURIComponent("cmd:delegate")}`;

const CHILD_THREAD_2 = `thread:delegated-task:${encodeURIComponent("cmd:delegate-2")}`;

const claudeSimple = () => recorded(load(fixture("claudeAgent", "simple")));

/** The parent's running turn hands a task to Claude. */
const delegateStep = (
  completionWake: "settled_only" | "always",
  commandId = "cmd:delegate",
): Step => ({
  command: {
    type: "delegated_task.request",
    commandId,
    parentThreadId: THREAD,
    parentRunId: RUN_1,
    parentNodeId: "<rootNode>",
    task: claudeSimple().prompts[0],
    modelSelection: { instanceId: "claudeAgent", model: claudeSimple().model },
    runtimeMode: "full-access",
    interactionMode: "default",
    completionWake,
    createdBy: "agent",
    creationSource: "mcp",
  },
});

const childRan: Step = {
  waitRun: { threadId: CHILD_THREAD, ordinal: 1, status: "completed", busy: true },
};

/** A Claude child whose answer takes this long. */
const slowChild = (ms: number): NonNullable<Scenario["also"]> => ({
  driver: "claudeAgent",
  recording: fixture("claudeAgent", "simple"),
  rewrite: lingers(claudeResult, undefined, ms),
});

const completion = (entry: Entry) =>
  entry.type === "emit_inbound" && entry.frame?.method === "turn/completed";

/** The wake's turn is answered only once the child's checkpoint is stored. */
const slowSecondTurn = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  const answers = entries.filter(
    (entry) =>
      entry.type === "emit_inbound" && entry.label === "turn/start" && !entry.frame?.method,
  );
  return entries.map((entry) =>
    entry === answers[1] ? ({ ...entry, afterMs: 2 * LINGER_MS } as Entry) : entry,
  );
};

/** The last turn once more, under new ids, its two requests numbered from `id`. */
const turnAgain = (entries: ReadonlyArray<Entry>, id: number): ReadonlyArray<Entry> => {
  const last = (match: (entry: Entry) => boolean) => entries.findLast(match)!;
  const inbound = (method: string) =>
    last((entry) => entry.type === "emit_inbound" && entry.frame?.method === method);
  const outbound = (label: string) =>
    last((entry) => entry.type === "expect_outbound" && entry.label === label);
  const answer = (label: string) =>
    last((entry) => entry.type === "emit_inbound" && entry.label === label && !entry.frame?.method);
  const turnId = (inbound("turn/started").frame as { params: { turn: { id: string } } }).params.turn
    .id;
  const said = (method: string) =>
    last(
      (entry) =>
        entry.type === "emit_inbound" &&
        entry.frame?.method === method &&
        (entry.frame as { params: { item?: { type?: string } } }).params.item?.type ===
          "agentMessage",
    );
  return [
    outbound("config/read"),
    answer("config/read"),
    outbound("turn/start"),
    answer("turn/start"),
    inbound("turn/started"),
    said("item/started"),
    said("item/completed"),
    inbound("turn/completed"),
  ].map((entry) => {
    const again = JSON.parse(
      JSON.stringify(entry)
        .replaceAll(turnId, `${turnId}-again`)
        .replaceAll(/"(msg_\w+)"/g, '"$1-again"'),
    ) as Entry & { frame?: { id?: number } };
    if (again.frame?.id !== undefined) {
      again.frame.id = again.label === "config/read" ? id : id + 1;
    }
    return again as Entry;
  });
};

/** Neither server takes the steered wake as read, so both send it again. */
const answersTheWakeAgain = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  // The requests follow the steer's, which was the seventh.
  const turn = turnAgain(entries, 8);
  // The steer is marked delivered before the provider says anything more.
  const after = entries.findIndex(
    (entry) => entry.type === "emit_inbound" && entry.label === "turn/steer",
  );
  const end = entries.length - 1;
  return [
    ...entries
      .slice(0, end)
      .map((entry, index) =>
        index === after + 1 ? ({ ...entry, afterMs: LINGER_MS } as Entry) : entry,
      ),
    ...turn,
    entries[end]!,
  ];
};

/**
 * The server is killed during the parent's turn. The next one has the program
 * continue that turn, and then answer the wake for the finished task.
 */
const diesThenContinuesAndWakes = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  // The second program answers late: the child's checkpoint, cut off by the kill, is taken
  // beside the resumed turn, and how long that takes decides nothing this way.
  const died = diesWithServer(entries);
  const answers = died.findLastIndex(
    (entry) => entry.type === "emit_inbound" && entry.label === "initialize",
  );
  const restarted = died.map((entry, index) =>
    index === answers ? ({ ...entry, afterMs: LINGER_MS } as Entry) : entry,
  );
  const lastId = Math.max(...restarted.map((entry) => entry.frame?.id ?? 0));
  const end = restarted.length - 1;
  return [...restarted.slice(0, end), ...turnAgain(restarted, lastId + 1), restarted[end]!];
};

/** The wake's turn is interrupted for a new message, which gets a turn of its own. */
const restartsTheWake = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  // The wake's turn begins once the child's checkpoint, taken beside it, is stored.
  const parent = slowSecondTurn(lingers(completion, undefined, LINGER_MS)(entries));
  const completed = parent.findLastIndex(completion);
  const ended = parent[completed]!.frame as unknown as {
    params: { turn: Record<string, unknown> & { id: string }; threadId: string };
  };
  const asked = parent.findLast(
    (entry) => entry.type === "expect_outbound" && entry.label === "turn/start",
  )!;
  const id = asked.frame!.id! + 1;
  return [
    ...parent.slice(0, completed),
    {
      type: "expect_outbound",
      label: "turn/interrupt",
      frame: {
        id,
        method: "turn/interrupt",
        params: { threadId: ended.params.threadId, turnId: ended.params.turn.id },
      },
    } as unknown as Entry,
    {
      type: "emit_inbound",
      label: "turn/interrupt",
      frame: { id, result: {} },
    } as unknown as Entry,
    {
      type: "emit_inbound",
      label: "turn/completed",
      frame: {
        method: "turn/completed",
        params: { ...ended.params, turn: { ...ended.params.turn, status: "interrupted" } },
      },
    } as unknown as Entry,
    ...turnAgain(parent, id + 1),
    parent.at(-1)!,
  ];
};

function delegation(
  name: string,
  recording: string,
  parentRewrite: Scenario["rewrite"],
  also: NonNullable<Scenario["also"]>,
  steps: (codex: Recorded) => ReadonlyArray<Step>,
): Scenario {
  const codex = () => recorded(load(fixture("codex", recording)));
  return {
    name,
    driver: "codex",
    recording: fixture("codex", recording),
    ...(parentRewrite === undefined ? {} : { rewrite: parentRewrite }),
    also,
    steps: (cwd) => [
      create("codex", recording, cwd, codex().model),
      send(1, codex().prompts[0]!),
      { waitTurn: { threadId: THREAD } },
      ...steps(codex()),
      { waitIdle: true },
    ],
  };
}

const CHILD_TASK = `node:delegated-task:${encodeURIComponent("cmd:delegate")}`;

const taskRead = (taskId = CHILD_TASK): TaskRead => ({
  parentThreadId: THREAD,
  taskId,
  providerInstanceId: "codex",
  acknowledge: true,
  acknowledgeCommandId:
    "command:mcp:probe:task-status-acknowledge:00000000-0000-4000-8000-000000000001",
});

const readTask = (taskId?: string): Step => ({ call: { status: taskRead(taskId) } });

const awaitTask = (timeoutMs: number, ends: boolean): Step => ({
  call: { awaitTask: { ...taskRead(), timeoutMs, ends } },
});

const cancelTask: Step = {
  call: {
    cancel: {
      parentThreadId: THREAD,
      taskId: CHILD_TASK,
      providerInstanceId: "codex",
      reason: "not needed",
      requestNamespace: "probe",
      requestKey: "cancel",
    },
  },
};

/** A Claude child that works until it is stopped. */
const stoppableChild: NonNullable<Scenario["also"]> = {
  driver: "claudeAgent",
  recording: fixture("claudeAgent", "turn_interrupt"),
};

const childWorks: Step = { waitTurn: { threadId: CHILD_THREAD } };

const delegations: ReadonlyArray<Scenario> = [
  // Still running well after the child ends, so its checkpoint is not raced.
  delegation(
    "delegated_task",
    "simple",
    lingers(completion, undefined, 4 * LINGER_MS),
    { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
    () => [delegateStep("settled_only"), childRan, ran(1)],
  ),
  // The parent reads its task while the child works and after, so it is not woken.
  delegation(
    "delegated_status",
    "simple",
    lingers(completion, undefined, 6 * LINGER_MS),
    slowChild(2 * LINGER_MS),
    () => [
      delegateStep("settled_only"),
      { waitRun: { threadId: CHILD_THREAD, ordinal: 1, status: "running", busy: true } },
      readTask(),
      awaitTask(100, false),
      awaitTask(45_000, true),
      readTask(),
      readTask("node:delegated-task:unknown"),
      ran(1),
    ],
  ),
  // An agent cancels its task while the child works.
  delegation(
    "delegated_cancel",
    "simple",
    lingers(completion, undefined, 4 * LINGER_MS),
    stoppableChild,
    () => [delegateStep("always"), childWorks, cancelTask, readTask(), ran(1)],
  ),
  // The person stops the parent's turn: its delegated task stops too. Node stores the parent's
  // checkpoint before the child's stop on an idle machine and after it on a loaded one.
  {
    ...delegation("delegated_parent_stop", "turn_interrupt", undefined, stoppableChild, () => [
      delegateStep("always"),
      childWorks,
      { command: { type: "thread.stop", commandId: "cmd:stop", threadId: THREAD } },
      { waitRun: { threadId: CHILD_THREAD, ordinal: 1, status: "interrupted" } },
    ]),
    nodeVaries: true,
  },
  // The child's program dies: the task fails.
  delegation(
    "delegated_failed",
    "simple",
    lingers(completion, undefined, 4 * LINGER_MS),
    {
      driver: "claudeAgent",
      recording: fixture("claudeAgent", "simple"),
      rewrite: diesAfter("assistant"),
    },
    () => [
      delegateStep("settled_only"),
      { waitRun: { threadId: CHILD_THREAD, ordinal: 1, status: "failed" } },
      // The task is read once the child's session is released, which follows its checkpoint.
      { waitIdle: true },
      readTask(),
      ran(1),
    ],
  ),
  // Two tasks at once, each reported.
  {
    ...delegation(
      "delegated_two",
      "simple",
      lingers(completion, undefined, 6 * LINGER_MS),
      slowChild(2 * LINGER_MS),
      () => [
        delegateStep("settled_only"),
        // The second starts once the first works, so they end about in turn.
        childWorks,
        delegateStep("settled_only", "cmd:delegate-2"),
        childRan,
        { waitRun: { threadId: CHILD_THREAD_2, ordinal: 1, status: "completed", busy: true } },
        ran(1),
      ],
    ),
    // The two children run at once, so where each one's news lands varies.
    nodeVaries: true,
  },
  // The child reports after the parent's turn: the wake is a turn of its own.
  {
    ...delegation(
      "delegated_wake",
      "multi_turn",
      (entries) => slowSecondTurn(lingers(completion, undefined, LINGER_MS)(entries)),
      slowChild(4 * LINGER_MS),
      () => [delegateStep("settled_only"), ran(1), childRan, ran(2)],
    ),
    // 8 Node runs gave 4 orders of the session updates (5, 1, 1, 1); Rust
    // gave the first 6 times and another of them twice.
    nodeVaries: true,
  },
  // The child reports while the parent works: the wake is steered into the turn.
  {
    ...delegation(
      "delegated_wake_steered",
      "message_steering",
      answersTheWakeAgain,
      { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
      () => [delegateStep("always"), childRan, ran(2)],
    ),
    // 8 Node runs gave 4 orders of the session updates, 2 each; all 8 Rust
    // runs gave one of them.
    nodeVaries: true,
  },
  // The finished task is asked to wake while the parent works.
  {
    ...delegation(
      "delegated_wake_asked",
      "message_steering",
      answersTheWakeAgain,
      { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
      () => [
        delegateStep("settled_only"),
        childRan,
        {
          command: {
            type: "delegated_task.wake-policy",
            commandId: "cmd:wake-always",
            parentThreadId: THREAD,
            taskId: CHILD_TASK,
            completionWake: "always",
          },
        },
        ran(2),
      ],
    ),
    nodeVaries: true,
  },
  // The turn the wake started is given up for a new message.
  {
    ...delegation(
      "delegated_wake_restarted",
      "multi_turn",
      restartsTheWake,
      slowChild(4 * LINGER_MS),
      () => [
        delegateStep("settled_only"),
        ran(1),
        childRan,
        { waitRun: { threadId: THREAD, ordinal: 2, status: "running" } },
        { waitTurn: { threadId: THREAD } },
        send(2, "Change course", {
          type: "restart_active",
          targetRunId: `run:thread:${encodeURIComponent(THREAD)}:ordinal:2`,
        }),
        ran(2),
      ],
    ),
    nodeVaries: true,
  },
  // The restart cuts the parent's turn: it is continued before the result comes.
  {
    ...delegation(
      "delegated_restart",
      "multi_turn",
      diesThenContinuesAndWakes,
      { driver: "claudeAgent", recording: fixture("claudeAgent", "simple") },
      () => [
        delegateStep("settled_only"),
        // Killed before the child's result reaches the parent's task.
        childRan,
        { crash: true },
        ran(3),
      ],
    ),
    // The child's late checkpoint and the parent's resumed turn run at once.
    nodeVaries: true,
    takesOver: true,
  },
  // A child that asks a question wakes its parent, whose blocking wait has
  // ended or never saw it.
  ...(["after", "during"] as const).map((when): Scenario => {
    const parent = () => recorded(load(fixture("claudeAgent", "multi_turn")));
    const child = () => recorded(load(fixture("codex", "plan_questions")));
    const asks = (entry: Entry) => entry.frame?.method === "item/tool/requestUserInput";
    return {
      ...scenario("multi_turn", () => [], { driver: "claudeAgent" }),
      name: `delegated_question_${when}_turn`,
      // The delegating turn must still run when the task is asked for.
      // Its second turn answers late, so the first one's checkpoint is stored by then.
      rewrite: (entries) =>
        lingers(
          (entry) => entry === entries.findLast(({ label }) => label === "system"),
          undefined,
          2 * LINGER_MS,
        )(lingers(claudeResult, undefined, (when === "during" ? 6 : 3) * LINGER_MS)(entries)),
      also: {
        driver: "codex",
        recording: fixture("codex", "plan_questions"),
        ...(when === "after" ? { rewrite: lingers(asks, undefined, 8 * LINGER_MS) } : {}),
      },
      policy: READ_ONLY_NEVER_POLICY,
      nodeVaries: true,
      steps: (cwd) => [
        create("claudeAgent", "multi_turn", cwd, parent().model),
        send(1, parent().prompts[0]!),
        { waitTurn: { threadId: THREAD } },
        {
          command: {
            type: "delegated_task.request",
            commandId: "cmd:delegate",
            parentThreadId: THREAD,
            parentRunId: RUN_1,
            parentNodeId: "<rootNode>",
            task: child().prompts[0],
            modelSelection: { instanceId: "codex", model: child().model },
            runtimeMode: "full-access",
            interactionMode: "plan",
            completionWake: "settled_only",
            createdBy: "agent",
            creationSource: "mcp",
          },
        },
        ...(when === "during"
          ? [{ waitItem: { threadId: CHILD_THREAD, type: "user_input_request" } } as Step]
          : []),
        ran(1),
        ran(2),
        // The answer lets the child finish. The stopped parent is not told its result.
        {
          command: {
            type: "thread.stop",
            commandId: "cmd:stop",
            threadId: THREAD,
            stopDelegatedTasks: false,
          },
        },
        {
          respond: {
            threadId: CHILD_THREAD,
            commandId: "cmd:respond",
            createdBy: "user",
            creationSource: "web",
            answers: { schema_preference: "Strict schemas (Recommended)" },
          },
        },
        { waitRun: { threadId: CHILD_THREAD, ordinal: 1, status: "completed" } },
        { waitIdle: true },
        // Releases the parent's session first, so both servers close in one order.
        { command: { type: "thread.archive", commandId: "cmd:archive", threadId: THREAD } },
        { waitIdle: true },
      ],
    };
  }),
  // A child waiting on a question keeps its task open across a restart: the
  // question is now answered by message.
  {
    ...scenario("multi_turn", () => [], { driver: "claudeAgent" }),
    name: "delegated_question_restart",
    rewrite: lingers(claudeResult),
    also: { driver: "codex", recording: fixture("codex", "plan_questions") },
    policy: READ_ONLY_NEVER_POLICY,
    steps: (cwd) => {
      const parent = recorded(load(fixture("claudeAgent", "multi_turn")));
      const child = recorded(load(fixture("codex", "plan_questions")));
      return [
        create("claudeAgent", "multi_turn", cwd, parent.model),
        send(1, parent.prompts[0]!),
        { waitTurn: { threadId: THREAD } },
        {
          command: {
            type: "delegated_task.request",
            commandId: "cmd:delegate",
            parentThreadId: THREAD,
            parentRunId: RUN_1,
            parentNodeId: "<rootNode>",
            task: child.prompts[0],
            modelSelection: { instanceId: "codex", model: child.model },
            runtimeMode: "full-access",
            interactionMode: "plan",
            completionWake: "settled_only",
            createdBy: "agent",
            creationSource: "mcp",
          },
        },
        { waitItem: { threadId: CHILD_THREAD, type: "user_input_request" } },
        ran(1),
        { crash: true },
        { waitIdle: true },
      ];
    },
    takesOver: true,
  },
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
  // 1 of 10 Node runs stored the second turn's session update four events
  // later; Rust gave the other order in all 10.
  nodeVaries: true,
  rewrite: (entries) =>
    betweenTurns(
      { method: "thread/unsubscribe", optional: true },
      { method: "config/read", result: { config: {}, origins: {} } },
      { method: "thread/resume", result: started(entries) },
    )(entries),
};

/**
 * Stop, then a second message on the same thread. A session update lands before
 * one of two turn items: 10 Node runs split 6 and 4, and Rust gave the second
 * in all 10.
 */
const stoppedThenSent: Scenario = {
  ...scenario(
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
  ),
  nodeVaries: true,
};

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
  const { opening, lastId } = reopened(entries);
  return [
    ...before,
    ...opening,
    ...entries
      .slice(secondTurn)
      .map((entry) =>
        entry.frame?.id === entries[secondTurn]!.frame?.id
          ? { ...entry, frame: { ...entry.frame, id: lastId + 2 } }
          : entry,
      ),
  ];
}

/**
 * The recording's opening as a restarted server makes it: it resumes the
 * thread and asks for its goal, so later ids move up. `lastId` is the last
 * id of the first opening.
 */
function reopened(entries: ReadonlyArray<Entry>) {
  const opening = entries.slice(0, first(entries, "turn/start"));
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
  const again = [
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
  ];
  return { opening: again, lastId };
}

/**
 * The server is killed while the program asks a question. The next one resumes
 * the thread and sends the answer as a turn.
 */
const diesAsking = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
  const asked = first(entries, "item/tool/requestUserInput");
  const { opening, lastId } = reopened(entries);
  // The opening reads the configuration already, so only the turn follows.
  return [
    ...entries.slice(0, asked + 1),
    ...opening,
    ...turnAgain(entries, lastId + 1).slice(2),
    entries.at(-1)!,
  ];
};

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

/** The program never records the steer's message, so nobody knows it was read. */
const neverRecordsTheSteer = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> =>
  entries.filter(
    (entry) =>
      entry.type !== "emit_inbound" ||
      (entry.frame as { params?: { item?: { clientId?: unknown } } } | undefined)?.params?.item
        ?.clientId == null,
  );

/** The program's answer to the steer names no turn, so neither server takes it. */
const refusesTheSteer = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> =>
  neverRecordsTheSteer(entries).map((entry) =>
    entry.type === "emit_inbound" && entry.label === "turn/steer" && !entry.frame?.method
      ? ({ ...entry, frame: { id: entry.frame!.id, result: {} } } as unknown as Entry)
      : entry,
  );

const notified = ({ prompts, steers }: Recorded): ReadonlyArray<Step> => [
  send(1, prompts[0]!),
  { waitTurn: { threadId: THREAD } },
  launchNotice(steers[0]!.messageId),
  ran(1),
  { waitIdle: true },
];

/** A launch result the agent does not confirm runs again as the next turn. */
const notifiedAgain = (recordedTurn: Recorded): ReadonlyArray<Step> => [
  ...notified(recordedTurn).slice(0, -1),
  ran(2),
  { waitIdle: true },
];

/** There is nothing to compact yet, so no provider is asked. */
const emptyCompaction = () => [send(1, "/compact"), ran(1, "failed"), { waitIdle: true as const }];

/**
 * Claude's subagents in a chat with its own worktree get threads of their own. Its branch was
 * renamed since the chat stored it, so the new threads take the one checked out.
 */
const subagentThreads: Scenario = (() => {
  const name = "claude_background_subagent_lifecycle";
  const rewrite = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> =>
    entries.slice(0, first(entries, "result") + 1);
  return {
    name: "claude/subagent_threads",
    driver: "claudeAgent",
    recording: fixture("claudeAgent", name),
    rewrite,
    steps: (cwd) => {
      const { model, prompts } = recorded(load(fixture("claudeAgent", name), rewrite));
      return [
        create("claudeAgent", name, cwd, model, { branch: "renamed-since" }),
        send(1, prompts[0]!),
        ran(1),
        { waitIdle: true },
      ];
    },
  };
})();

/**
 * A background subagent is stopped while the turn that started it runs: Claude
 * is asked to stop the task and says how it ended.
 */
const stoppedSubagent: Scenario = (() => {
  const name = "claude_background_subagent_lifecycle";
  const rewrite = (entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> => {
    const result = first(entries, "result");
    const ended = entries.filter((entry) => {
      const frame = entry.frame as { subtype?: string; task_id?: string };
      return (
        frame?.task_id === "af44d5c14aa3ce867" &&
        (frame.subtype === "task_updated" || frame.subtype === "task_notification")
      );
    });
    return [
      ...entries.slice(0, result),
      {
        type: "expect_outbound",
        frame: { type: "query.stop_task", taskId: "af44d5c14aa3ce867" },
      } as Entry,
      ...ended,
      entries[result]!,
    ];
  };
  return {
    name: "claude/subagent_stop",
    driver: "claudeAgent",
    recording: fixture("claudeAgent", name),
    rewrite,
    // Node's settle races the events Claude sends about the stopped task.
    nodeVaries: true,
    steps: (cwd) => {
      const { model, prompts } = recorded(load(fixture("claudeAgent", name), rewrite));
      return [
        create("claudeAgent", name, cwd, model),
        send(1, prompts[0]!),
        // Its first message follows both launches.
        { waitItem: { threadId: THREAD, type: "assistant_message" } },
        {
          command: {
            type: "subagent.stop",
            commandId: "cmd:stop",
            threadId: THREAD,
            runId: RUN_1,
            subagentId: "node:provider:claudeAgent:native-item:task%3Aaf44d5c14aa3ce867",
          },
        },
        ran(1),
        { waitIdle: true },
      ];
    },
  };
})();

const scenarios: ReadonlyArray<Scenario> = [
  subagentThreads,
  stoppedSubagent,
  // Claude wakes itself when a background command reports.
  scenario(
    "claude_background_task_wake",
    ({ prompts }) => [
      send(1, prompts[0]!),
      ran(1),
      ran(2),
      { waitIdle: true },
      send(2, prompts[1]!),
      ran(3),
    ],
    { driver: "claudeAgent" },
  ),
  // Each prompt tells the agent it may send feedback, as the setting asks.
  { ...scenario("simple", turns), name: "agent_feedback", feedback: "auto" },
  {
    ...scenario("simple", turns, { driver: "claudeAgent" }),
    name: "claude/agent_feedback",
    feedback: "on-request",
  },
  { ...scenario("simple", emptyCompaction), name: "empty_compaction" },
  // The session's program started in the old folder, so the next turn gets a new one.
  {
    ...scenario(
      "claude_idle_resume",
      ({ prompts }) => [send(1, prompts[0]!), ran(1), { waitIdle: true }],
      { driver: "claudeAgent" },
    ),
    name: "claude/moved_worktree",
    steps: (cwd) => {
      const recording = recorded(load(fixture("claudeAgent", "claude_idle_resume")));
      return [
        create("claudeAgent", "claude_idle_resume", cwd, recording.model),
        send(1, recording.prompts[0]!),
        ran(1),
        { waitIdle: true },
        { moveWorktree: NodePath.join(NodePath.dirname(cwd), "moved") },
        send(2, recording.prompts[1]!),
        ran(2),
        { waitIdle: true },
      ];
    },
  },
  // A question asked before the restart is answered by message.
  {
    ...scenario(
      "plan_questions",
      ({ prompts }) => [
        send(1, prompts[0]!),
        { waitItem: { threadId: THREAD, type: "user_input_request" } },
        { crash: true },
        {
          respond: {
            threadId: THREAD,
            commandId: "cmd:respond",
            createdBy: "user",
            creationSource: "web",
            answers: { schema_preference: "Strict schemas (Recommended)" },
          },
        },
        ran(2),
      ],
      { plan: true, policy: READ_ONLY_NEVER_POLICY },
    ),
    name: "question_restart_answer",
    rewrite: diesAsking,
    takesOver: true,
  },
  {
    ...scenario("simple", emptyCompaction, { driver: "claudeAgent" }),
    name: "claude/empty_compaction",
  },
  {
    // Node tries again past the recording's end, so the message runs as a turn
    // of its own, which fails on the recording.
    ...scenario("message_steering", (turn) => [
      ...steered(turn),
      ran(2, "failed"),
      { waitIdle: true },
    ]),
    name: "steer_refused",
    rewrite: (entries) => refusesTheSteer(answersTheWakeAgain(entries)),
  },
  { ...scenario("message_steering", notified), name: "launch_notice" },
  {
    ...scenario("message_steering", notifiedAgain),
    name: "launch_notice_unread",
    rewrite: (entries) => neverRecordsTheSteer(answersTheWakeAgain(entries)),
  },
  {
    // The next turn fails on the recording, past which Node's retries ran.
    ...scenario("message_steering", (turn) => [
      ...notified(turn).slice(0, -1),
      ran(2, "failed"),
      { waitIdle: true },
    ]),
    name: "launch_notice_refused",
    rewrite: (entries) => refusesTheSteer(answersTheWakeAgain(entries)),
  },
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
function resumeFails(
  entries: ReadonlyArray<Entry>,
  answer: { result?: unknown; error?: unknown } = {
    error: { code: -32000, message: "no rollout found" },
  },
): ReadonlyArray<Entry> {
  const opened = started(entries) as { thread: { id: string } };
  const source = opened.thread.id;
  const moved = (entry: unknown) =>
    JSON.parse(JSON.stringify(entry).replaceAll(source, RESUMED_ELSEWHERE)) as Entry;
  const second = first(entries, "turn/start", first(entries, "turn/start") + 1);
  const rewritten = [...entries.slice(0, second), ...entries.slice(second).map(moved)];
  return betweenTurns(
    { method: "thread/unsubscribe", optional: true },
    { method: "config/read", result: { config: {}, origins: {} } },
    { method: "thread/resume", ...answer },
    { method: "config/read", result: { config: {}, origins: {} } },
    { method: "thread/start", result: moved(opened) },
    { method: "thread/inject_items" },
    { method: "thread/name/set" },
  )(rewritten);
}

const resumeFallback: Scenario = {
  ...scenario("multi_turn", between({ type: "thread.archive" }, { type: "thread.unarchive" })),
  name: "resume_fails_then_recovers",
  // 2 of 10 Node runs stored a session update after the handoff; Rust gave the
  // other order in all 10.
  nodeVaries: true,
  rewrite: (entries) => resumeFails(entries),
};

/** A reply that names no thread: waiting on it would leave the turn running. */
const resumeAnswersNothing: Scenario = {
  ...resumeFallback,
  name: "resume_answers_nothing_then_recovers",
  rewrite: (entries) => resumeFails(entries, { result: {} }),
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
    // 1 of 10 Node runs stored a session update before the attempt's; Rust gave
    // the other order in all 10.
    nodeVaries: true,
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
  resumeAnswersNothing,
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
        'thread-title.generate', 'provider-session.apply-thread-title',
        'provider-session.detach') LIMIT 1`,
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

/** `<rootNode>` stands for the root node of the run a command names. */
function withRootNode(dbPath: string, command: Record<string, unknown>) {
  if (command["parentNodeId"] !== "<rootNode>") return command;
  const [run] = query(
    dbPath,
    `SELECT json_extract(payload_json, '$.rootNodeId') AS node
     FROM orchestration_v2_projection_runs WHERE run_id = ?`,
    String(command["parentRunId"]),
  );
  return { ...command, parentNodeId: run?.["node"] };
}

/** One call's answer, as a line. An error's message is not among its fields. */
function keepAnswer(
  path: string,
  answer: { readonly success?: unknown; readonly failure?: object; readonly message?: string },
) {
  const kept =
    answer.failure === undefined
      ? answer
      : { failure: { ...JSON.parse(JSON.stringify(answer.failure)), message: answer.message } };
  NodeFS.appendFileSync(path, `${JSON.stringify(kept)}\n`);
}

async function runNode(
  scenario: Scenario,
  dbPath: string,
  folder: string,
  steps: ReadonlyArray<Step>,
  restarted = false,
) {
  let setup: Record<string, unknown> = {};
  NodeFS.rmSync(NodePath.join(folder, "node.calls.ndjson"), { force: true });
  const transcript = load(scenario.recording, scenario.rewrite);
  const context = {
    fake: fake!,
    dir: folder,
    record: (given: Record<string, unknown>) => {
      setup = given;
    },
    released: () => {},
    resumed: restarted,
    // Without Ocean's tools no prompt asks for feedback.
    mcp: scenario.feedback !== undefined,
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
      ...(scenario.feedback === undefined
        ? {}
        : { settings: { agentFeedback: { mode: scenario.feedback } } }),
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
  // The service an agent's thread calls go to, over the same server.
  const layerThreads = ThreadManagementService.layer.pipe(
    Layer.provide(ServerSettings.layerTest().pipe(Layer.orDie)),
    Layer.provide(CommandReceiptStore.layer.pipe(Layer.provide(databaseLayer(dbPath)))),
  );
  // Only reading a task is used, so the rest of the tool's services stand empty.
  const unused = <I, S>(tag: Context.Service<I, S>) => Layer.succeed(tag, {} as S);
  const layerMcp = OrchestratorMcpService.layer.pipe(
    Layer.provide(layerThreads),
    Layer.provide(ServerSettings.layerTest().pipe(Layer.orDie)),
    Layer.provide(NodeCrypto.layer),
    Layer.provide(
      Layer.mergeAll(
        unused(ThreadLaunchService.ThreadLaunchService),
        unused(GitVcsDriver.GitVcsDriver),
        unused(ProviderRegistry.ProviderRegistry),
        unused(ProviderAdapterRegistry.ProviderAdapterRegistryV2),
        unused(ScheduledTaskService.ScheduledTaskService),
        unused(ProjectService.ProjectService),
        unused(SecretRequests.SecretRequests),
        unused(RemoteDelegation.RemoteDelegation),
      ),
    ),
  );
  const agentScope = (threadId: string, providerInstanceId: string) =>
    ({
      environmentId: "env",
      capabilities: new Set(["orchestration"]),
      issuedAt: 0,
      requestNamespace: "probe",
      thread: { threadId, providerSessionId: "probe-session", providerInstanceId },
      client: undefined,
    }) as never;
  const taskStatus = Effect.fn("compareTurns.taskStatus")(function* (read: TaskRead) {
    const mcp = yield* OrchestratorMcpService.OrchestratorMcpService.pipe(
      Effect.provide(layerMcp as never),
    );
    const result = yield* (mcp as OrchestratorMcpService.OrchestratorMcpServiceShape).taskStatus(
      agentScope(read.parentThreadId, read.providerInstanceId),
      read.taskId as never,
    );
    // The engine gives the child's title and the tool writes the link.
    const { link, ...rest } = result as typeof result & { readonly link: string };
    const [, title, linked] = /^\[(.*)\]\(ocean-thread:\/\/v2\/env\/(.*)\)$/.exec(link) ?? [];
    return { ...rest, childThreadTitle: linked === rest.childThreadId ? title : link };
  });
  const answerTask = Effect.fn("compareTurns.answerTask")(function* (
    call: Extract<Step, { call: unknown }>["call"],
  ) {
    if ("status" in call) return yield* taskStatus(call.status);
    if ("cancel" in call) {
      const { cancel } = call;
      const mcp = yield* OrchestratorMcpService.OrchestratorMcpService.pipe(
        Effect.provide(layerMcp as never),
      );
      return yield* (mcp as OrchestratorMcpService.OrchestratorMcpServiceShape).cancelTask(
        agentScope(cancel.parentThreadId, cancel.providerInstanceId),
        {
          taskId: cancel.taskId,
          reason: cancel.reason,
          clientRequestId: cancel.requestKey,
        } as never,
      );
    }
    const wait = (call as Extract<typeof call, { awaitTask: unknown }>).awaitTask;
    if (!wait.ends) return { ...(yield* taskStatus(wait)), waitTimedOut: true };
    // Node's wait may answer before the result is stored with the parent; the
    // engine answered after it, so Node reads then too.
    const orchestrator = yield* OrchestratorV2;
    for (;;) {
      const { subagents } = yield* orchestrator.getThreadProjection(
        ThreadId.make(wait.parentThreadId),
      );
      if (subagents.some((task) => task.id === wait.taskId && task.result !== null)) break;
      yield* Effect.sleep("100 millis");
    }
    return yield* taskStatus(wait);
  });
  const program = Effect.gen(function* () {
    // The server starts this beside the orchestrator: it wakes a parent for its child's question.
    yield* (yield* DelegatedTaskQuestionReactor.DelegatedTaskQuestionReactor).start();
    const orchestrator = yield* OrchestratorV2;
    for (const step of steps) {
      if ("crash" in step) {
        // As if the server had been killed: nothing is shut down or written.
        process.exit(0);
      } else if ("command" in step) {
        yield* orchestrator
          .dispatch(withRootNode(dbPath, step.command) as never)
          .pipe(Effect.ignore);
      } else if ("call" in step) {
        const threads = yield* ThreadManagementService.ThreadManagementService.pipe(
          Effect.provide(layerThreads as never),
        );
        const call = step.call;
        const answered = yield* Effect.result(
          ("status" in call || "awaitTask" in call || "cancel" in call
            ? answerTask(call)
            : "send" in call
              ? threads.sendToThread(call.send as never).pipe(
                  Effect.map((sent) => ({
                    ...sent,
                    dispatch: { sequence: sent.dispatch.sequence },
                  })),
                )
              : "wait" in call
                ? threads.waitForThread(call.wait as never)
                : threads
                    .interruptThread(call.interrupt as never)
                    .pipe(
                      Effect.map((result) =>
                        "dispatch" in result
                          ? { ...result, dispatch: { sequence: result.dispatch.sequence } }
                          : result,
                      ),
                    )) as Effect.Effect<
            unknown,
            { readonly _tag: string; readonly message: string }
          >,
        );
        keepAnswer(
          NodePath.join(folder, "node.calls.ndjson"),
          answered._tag === "Success"
            ? { success: answered.success }
            : { failure: answered.failure, message: answered.failure.message },
        );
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
      } else if ("moveWorktree" in step) {
        makeRepository(step.moveWorktree);
        const db = new NodeSqlite.DatabaseSync(dbPath);
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.worktreePath', ?)",
        ).run(step.moveWorktree);
        db.close();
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
    program.pipe(
      Effect.provide(DelegatedTaskQuestionReactor.layer),
      Effect.provide(layer as never),
      Effect.scoped,
    ) as Effect.Effect<void>,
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
      others: numbered(rows.filter((row) => !session(row))),
      apart: numbered([...rows.filter((row) => !session(row)), ...rows.filter(session)]),
    };
  };
  const node = read(nodeDb);
  const rust = read(rustDb);
  const differ = node.inOrder !== rust.inOrder;
  return {
    moved: differ && node.apart === rust.apart,
    // Also where one run stored a session's news and the other's session stopped first.
    news: differ && node.others === rust.others,
  };
}

/**
 * One known difference, no wider: a turn's "ready" news and its checkpoint capture finish about
 * together, so either is stored first (Node's own runs do both: capture at 462 ms and at 752 ms),
 * and Rust captures slower. `moved` is Node's database with that news ahead of the captures in `which`.
 */
function captureOvertaken(nodeDb: string, moved: string, which: number): boolean | "none" {
  for (const suffix of ["", "-wal", "-shm"]) {
    NodeFS.rmSync(moved + suffix, { force: true });
    if (NodeFS.existsSync(nodeDb + suffix)) NodeFS.copyFileSync(nodeDb + suffix, moved + suffix);
  }
  const db = new NodeSqlite.DatabaseSync(moved);
  const events = db
    .prepare(
      `SELECT sequence, stream_id, stream_version, command_id, event_type, payload_json
       FROM orchestration_events ORDER BY sequence`,
    )
    .all();
  const captureOf = (at: number) => {
    const command = String(events[at]?.["command_id"] ?? "");
    return command.startsWith("command:effect:checkpoint.capture:") ? command : undefined;
  };
  // Each capture whose events the session's "ready" follows directly.
  const blocks: Array<{ first: number; news: number; command: string }> = [];
  for (let at = 0; at < events.length; at += 1) {
    const command = captureOf(at);
    if (command === undefined || captureOf(at - 1) === command) continue;
    let news = at;
    while (captureOf(news) === command) news += 1;
    const next = events[news];
    if (
      next?.["event_type"] === "provider-session.updated" &&
      next["stream_id"] === events[at]!["stream_id"] &&
      (JSON.parse(String(next["payload_json"])) as { status?: string }).status === "ready"
    ) {
      blocks.push({ first: at, news, command });
    }
  }
  if (which >= 1 << blocks.length) {
    db.close();
    return "none";
  }
  const place = db.prepare(
    "UPDATE orchestration_events SET sequence = ?, stream_version = ? WHERE sequence = ?",
  );
  db.exec("BEGIN");
  for (const [index, { first, news, command }] of blocks.entries()) {
    if ((which & (1 << index)) === 0) continue;
    const at = (row: number, column: string) => Number(events[row]![column]);
    place.run(-1, -1, at(news, "sequence"));
    for (let row = news - 1; row >= first; row -= 1) {
      place.run(at(row + 1, "sequence"), at(row + 1, "stream_version"), at(row, "sequence"));
    }
    place.run(at(first, "sequence"), at(first, "stream_version"), -1);
    db.prepare(
      `UPDATE orchestration_command_receipts SET result_sequence = result_sequence + 1
       WHERE command_id = ?`,
    ).run(command);
  }
  db.exec("COMMIT");
  db.close();
  return true;
}

/**
 * Chats whose own Node runs store a session's "ready" news in different places (`--orders`):
 * only there may Rust's place for it differ, with the same events otherwise.
 */
const NEWS_MOVES = new Set([
  "claude/restart_active",
  "claude/turn_interrupt_mid_tool",
  "claude/turn_interrupt_restart",
  "delegated_parent_stop",
  "delegated_status",
  "delegated_task",
  "delegated_two",
  "delegated_wake",
  "delegated_wake_steered",
]);

/**
 * Copies of both databases with Node's "ready" news where Rust stored it. A delegated child's
 * session stops soon after its turn, so one run can lose its last "ready": that one is taken out
 * of Rust's copy. The two copies must then match in full.
 */
function newsAsRust(nodeDb: string, rustDb: string, folder: string) {
  const open = (from: string, name: string) => {
    const to = NodePath.join(folder, name);
    for (const suffix of ["", "-wal", "-shm"]) {
      NodeFS.rmSync(to + suffix, { force: true });
      if (NodeFS.existsSync(from + suffix)) NodeFS.copyFileSync(from + suffix, to + suffix);
    }
    return { path: to, db: new NodeSqlite.DatabaseSync(to) };
  };
  const node = open(nodeDb, "node-news.sqlite");
  const rust = open(rustDb, "rust-news.sqlite");
  type Row = Record<string, unknown>;
  const read = (db: NodeSqlite.DatabaseSync) =>
    db
      .prepare(
        `SELECT sequence, stream_id, stream_version, command_id, event_type, payload_json
         FROM orchestration_events ORDER BY sequence`,
      )
      .all() as Row[];
  const ready = (row: Row) =>
    row["event_type"] === "provider-session.updated" &&
    (JSON.parse(String(row["payload_json"])) as { status?: string }).status === "ready";
  const newsOf = (rows: Row[], stream: unknown) =>
    rows.filter((row) => ready(row) && row["stream_id"] === stream);

  let rustRows = read(rust.db);
  const nodeRows = read(node.db);
  for (const stream of new Set(rustRows.map((row) => row["stream_id"]))) {
    const own = newsOf(rustRows, stream);
    if (!String(stream).startsWith("thread:delegated-task:")) continue;
    if (own.length !== newsOf(nodeRows, stream).length + 1) continue;
    const gone = own.at(-1)!;
    const at = Number(gone["sequence"]);
    rust.db.prepare("DELETE FROM orchestration_events WHERE sequence = ?").run(at);
    for (const row of rustRows.filter((entry) => Number(entry["sequence"]) > at)) {
      const version = Number(row["stream_version"]) - (row["stream_id"] === stream ? 1 : 0);
      rust.db
        .prepare(
          "UPDATE orchestration_events SET sequence = ?, stream_version = ? WHERE sequence = ?",
        )
        .run(Number(row["sequence"]) - 1, version, Number(row["sequence"]));
    }
    rust.db
      .prepare(
        `UPDATE orchestration_command_receipts SET result_sequence = result_sequence - 1
         WHERE result_sequence >= ?`,
      )
      .run(at);
    rust.db.exec(
      "UPDATE orchestration_v2_projection_metadata SET last_sequence = last_sequence - 1",
    );
    rustRows = read(rust.db);
  }

  // Node's events in Rust's order: news by its stream, everything else in turn.
  const others = nodeRows.filter((row) => !ready(row));
  const news = new Map<unknown, Row[]>();
  for (const row of nodeRows.filter(ready)) {
    news.set(row["stream_id"], [...(news.get(row["stream_id"]) ?? []), row]);
  }
  const ordered = rustRows.map((row) =>
    ready(row) ? news.get(row["stream_id"])?.shift() : others.shift(),
  );
  if (ordered.length === nodeRows.length && ordered.every((row) => row !== undefined)) {
    const sequences = nodeRows.map((row) => Number(row["sequence"]));
    const versions = new Map<unknown, number[]>();
    for (const row of nodeRows) {
      versions.set(row["stream_id"], [
        ...(versions.get(row["stream_id"]) ?? []),
        Number(row["stream_version"]),
      ]);
    }
    const place = node.db.prepare(
      "UPDATE orchestration_events SET sequence = ?, stream_version = ? WHERE sequence = ?",
    );
    node.db.exec("BEGIN");
    for (const [index, sequence] of sequences.entries()) {
      place.run(-sequence, -sequence, sequence);
      sequences[index] = sequence;
    }
    const last = new Map<unknown, { was: number; is: number }>();
    for (const [index, row] of ordered.entries()) {
      const was = Number(row!["sequence"]);
      place.run(sequences[index]!, versions.get(row!["stream_id"])!.shift()!, -was);
      const command = row!["command_id"];
      if (command !== null) {
        const found = last.get(command);
        last.set(command, {
          was: Math.max(found?.was ?? 0, was),
          is: Math.max(found?.is ?? 0, sequences[index]!),
        });
      }
    }
    // A receipt that pointed at its command's last event follows that event.
    const receipt = node.db.prepare(
      `UPDATE orchestration_command_receipts SET result_sequence = ?
       WHERE command_id = ? AND result_sequence = ?`,
    );
    for (const [command, { was, is }] of last) receipt.run(is, String(command), was);
    node.db.exec("COMMIT");
  }
  node.db.close();
  rust.db.close();
  return { node: node.path, rust: rust.path };
}

/**
 * Node's settle of a stopped subagent races the events Claude sends about it: it may read the
 * records before they are stored and write them a second time. Rust settles after them, so it
 * finds nothing left to end. A copy of Node's database without those writes, taken only when
 * every one of them repeats a record another event stored; otherwise nothing changes.
 */
function withoutSettleRepeats(nodeDb: string, folder: string): string {
  const to = NodePath.join(folder, "node-settled.sqlite");
  for (const suffix of ["", "-wal", "-shm"]) {
    NodeFS.rmSync(to + suffix, { force: true });
    if (NodeFS.existsSync(nodeDb + suffix)) NodeFS.copyFileSync(nodeDb + suffix, to + suffix);
  }
  const db = new NodeSqlite.DatabaseSync(to);
  const rows = db
    .prepare(
      `SELECT sequence, stream_id, stream_version, command_id, event_type, payload_json
       FROM orchestration_events ORDER BY sequence`,
    )
    .all() as Array<Record<string, unknown>>;
  const settles = (row: Record<string, unknown>) =>
    /:subagent\.stop:.*:background-work-settled$/u.test(String(row["command_id"]));
  // What a record says, apart from when it was written.
  const said = (row: Record<string, unknown>) => {
    const { updatedAt: _, ...record } = JSON.parse(String(row["payload_json"]));
    return JSON.stringify([row["stream_id"], row["event_type"], record]);
  };
  const stored = new Set(rows.filter((row) => !settles(row)).map(said));
  const repeats = rows.filter(settles);
  if (repeats.length > 0 && repeats.every((row) => stored.has(said(row)))) {
    const first = Number(repeats[0]!["sequence"]);
    db.exec("BEGIN");
    for (const row of repeats.toReversed()) {
      const sequence = Number(row["sequence"]);
      db.prepare("DELETE FROM orchestration_events WHERE sequence = ?").run(sequence);
      for (const later of db
        .prepare(
          "SELECT sequence, stream_id FROM orchestration_events WHERE sequence > ? ORDER BY sequence",
        )
        .all(sequence) as Array<Record<string, unknown>>) {
        db.prepare(
          `UPDATE orchestration_events SET sequence = sequence - 1,
             stream_version = stream_version - ? WHERE sequence = ?`,
        ).run(later["stream_id"] === row["stream_id"] ? 1 : 0, Number(later["sequence"]));
      }
      db.prepare(
        `UPDATE orchestration_command_receipts SET result_sequence = result_sequence - 1
         WHERE result_sequence >= ?`,
      ).run(sequence);
      db.exec("UPDATE orchestration_v2_projection_metadata SET last_sequence = last_sequence - 1");
    }
    // The settle's receipt then names the last event stored before it wrote.
    db.prepare(
      "UPDATE orchestration_command_receipts SET result_sequence = ? WHERE command_id = ?",
    ).run(first - 1, String(repeats[0]!["command_id"]));
    db.exec("COMMIT");
  }
  db.close();
  return to;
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
  NodeFS.rmSync(folder, { recursive: true, force: true });
  NodeFS.mkdirSync(folder, { recursive: true });
  let setup: Record<string, unknown> = {};
  // Node goes first: its run writes what the fake program plays for both.
  for (const side of ["node", "rust"] as const) {
    for (let again = 0; again < orders; again += 1) {
      // The last run's databases and the fake's own notes go; its script stays.
      for (const name of NodeFS.readdirSync(folder, { recursive: true, encoding: "utf8" })) {
        if (/\.sqlite(-shm|-wal)?$|\.state$|\.log\.ndjson$/.test(name)) {
          NodeFS.rmSync(NodePath.join(folder, name), { force: true });
        }
      }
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

const all = [...scenarios, ...handoffs, ...modelChanges, ...threadCalls, ...delegations];
if (listScenarios) {
  for (const { name } of all) console.log(name);
  process.exit(0);
}
const root = keep ?? NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "rust-turns-"));
NodeFS.mkdirSync(root, { recursive: true });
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

/**
 * Keeps what the killed Node server left: the database, the project folder and
 * the fake program's place in its recording. The result gives it to a server
 * that is to take over.
 */
function keepLeft(folder: string, nodeDb: string) {
  const kept = NodePath.join(folder, "left");
  const copy = (from: string, to: string) => {
    if (NodeFS.existsSync(from)) NodeFS.copyFileSync(from, to);
  };
  const database = ["", "-wal", "-shm"] as const;
  const programs = ["", "second"] as const;
  const notes = ["log.ndjson", "state"] as const;
  NodeFS.mkdirSync(NodePath.join(kept, "second"), { recursive: true });
  for (const suffix of database) copy(nodeDb + suffix, NodePath.join(kept, `left.sqlite${suffix}`));
  for (const program of programs) {
    for (const note of notes) {
      copy(
        NodePath.join(folder, program, `node.${note}`),
        NodePath.join(kept, program, `node.${note}`),
      );
    }
  }
  const repo = NodePath.join(folder, "repo");
  NodeFS.cpSync(repo, NodePath.join(kept, "repo"), { recursive: true });
  return (side: "node" | "rust", db: string) => {
    for (const suffix of database) copy(NodePath.join(kept, `left.sqlite${suffix}`), db + suffix);
    for (const program of programs) {
      for (const note of notes) {
        copy(
          NodePath.join(kept, program, `node.${note}`),
          NodePath.join(folder, program, `${side}.${note}`),
        );
      }
    }
    NodeFS.rmSync(repo, { recursive: true, force: true });
    NodeFS.cpSync(NodePath.join(kept, "repo"), repo, { recursive: true });
  };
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
      ...(scenario.feedback === undefined ? {} : { agentFeedback: scenario.feedback }),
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
/**
 * Times are masked above, which hides what they say of each other: here, which of a checkpoint
 * capture's times are the time the capture began. The chat shows a turn's length from them.
 */
function captureStamps(dbPath: string) {
  const rows = query(
    dbPath,
    `SELECT command_id, event_type, payload_json, occurred_at FROM orchestration_events
     WHERE command_id LIKE 'command:effect:checkpoint.capture:%' ORDER BY command_id, sequence`,
  );
  const began = new Map<unknown, string>();
  for (const row of rows) {
    if (row["event_type"] !== "checkpoint.captured") continue;
    const payload = JSON.parse(String(row["payload_json"])) as { capturedAt: string };
    // The run's own checkpoint is the capture's last.
    began.set(row["command_id"], payload.capturedAt);
  }
  return JSON.stringify(
    rows.map((row) => {
      const at = began.get(row["command_id"]);
      const payload = JSON.parse(String(row["payload_json"])) as Record<string, unknown>;
      const own = ["startedAt", "completedAt", "updatedAt"].filter((key) => payload[key] === at);
      return `${String(row["event_type"])}:${row["occurred_at"] === at ? "began" : "later"}:${own.join("+")}`;
    }),
  );
}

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
  const stamps = { node: captureStamps(nodeDb), rust: captureStamps(rustDb) };
  if (stamps.node !== stamps.rust) {
    problems.push(`capture times: node=${stamps.node} rust=${stamps.rust}`);
  }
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
  const answers = (path: string) => {
    if (!NodeFS.existsSync(path)) return [];
    const rename = numbering();
    return NodeFS.readFileSync(path, "utf8")
      .split("\n")
      .filter((line) => line.trim() !== "")
      .map((line) => rename(JSON.stringify(sorted(JSON.parse(line)))));
  };
  const nodeAnswers = answers(NodePath.join(folder, "node.calls.ndjson"));
  const rustAnswers = answers(NodePath.join(folder, "rust.calls.ndjson"));
  for (let index = 0; index < Math.max(nodeAnswers.length, rustAnswers.length); index += 1) {
    const [node = "", rust = ""] = [nodeAnswers[index], rustAnswers[index]];
    if (node === rust) continue;
    let at = 0;
    while (at < node.length && node[at] === rust[at]) at += 1;
    const from = Math.max(0, at - 160);
    problems.push(
      `call ${index}: node=…${node.slice(from, from + 500)} rust=…${rust.slice(from, from + 500)}`,
    );
    break;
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
    const left = scenario.takesOver === true ? keepLeft(folder, nodeDb) : undefined;
    const setup = await runNode(scenario, nodeDb, folder, survivors, killed >= 0);
    const nodeFiles = files(cwd);
    if (left === undefined) {
      makeRepository(cwd);
      if (killed >= 0) runRust(scenario, folder, setup, steps.slice(0, killed + 1));
    } else left("rust", rustDb);
    const rust = runRust(scenario, folder, setup, survivors);
    if (rust.status !== 0) problems.push(`chat_probe ${rust.status}: ${rust.stderr.slice(-2000)}`);
    else if (rust.stderr.trim() !== "") console.log(rust.stderr.slice(-1500));
    const rustFiles = files(cwd);
    const matches = (db: string, project: string) => {
      let found = differences(db, rustDb, folder, project, rustFiles);
      let how = "";
      if (
        found.problems.length > 0 &&
        scenario.name === "claude/subagent_stop" &&
        NodeFS.existsSync(rustDb)
      ) {
        const without = withoutSettleRepeats(db, folder);
        const next = differences(without, rustDb, folder, project, rustFiles);
        if (next.problems.length === 0) {
          found = next;
          how = " (known: Node's settle writes Claude's own end of the task again)";
        }
      }
      if (found.problems.length > 0 && NEWS_MOVES.has(scenario.name) && NodeFS.existsSync(rustDb)) {
        const same = newsAsRust(db, rustDb, folder);
        const next = differences(same.node, same.rust, folder, project, rustFiles);
        if (next.problems.length === 0) {
          found = next;
          how = " (known: only where the session's news sits)";
        }
      }
      return { found, how };
    };
    let found = differences(nodeDb, rustDb, folder, nodeFiles, rustFiles);
    if (found.problems.length > 0 && NodeFS.existsSync(rustDb)) {
      const moved = NodePath.join(folder, "node-moved.sqlite");
      for (let which = 1; found.problems.length > 0; which += 1) {
        if (captureOvertaken(nodeDb, moved, which) === "none") break;
        const next = differences(moved, rustDb, folder, nodeFiles, rustFiles);
        if (next.problems.length === 0) {
          found = next;
          matched = " (known: the session's news overtook the checkpoint capture)";
        }
      }
    }
    if (found.problems.length > 0) {
      const first = matches(nodeDb, nodeFiles);
      if (first.how !== "") {
        found = first.found;
        matched = first.how;
      }
    }
    // Where Node stores a session update varies between its own runs, more so
    // on a slow machine. Rust passes only if it matches one of them in full,
    // so anything Node never does still shows.
    const varies =
      found.problems.length > 0 &&
      (scenario.nodeVaries === true ||
        (NodeFS.existsSync(rustDb) && onlySessionPosition(nodeDb, rustDb).news));
    for (let again = 2; varies && found.problems.length > 0 && again <= RUNS; again++) {
      const nextDb = NodePath.join(folder, `node-${again}.sqlite`);
      if (left === undefined) {
        NodeFS.copyFileSync(base, nextDb);
        makeRepository(cwd);
      } else left("node", nextDb);
      await runNode(scenario, nextDb, folder, survivors, killed >= 0);
      const next = matches(nextDb, files(cwd));
      if (next.found.problems.length === 0) {
        found = next.found;
        matched = ` (Node run ${again} of its own orders)${next.how}`;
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
    const position = NodeFS.existsSync(rustDb) && onlySessionPosition(nodeDb, rustDb).moved;
    console.log(
      `DIFFER ${scenario.name}${position ? " (only where session updates sit among the events)" : ""}`,
    );
    for (const problem of problems.slice(0, 8)) console.log(`    ${problem.slice(0, 900)}`);
  }
}
console.log(`${exact}/${selected.length} chat scenarios exact`);
if (keep === undefined) NodeFS.rmSync(root, { recursive: true, force: true });
process.exit(exact === selected.length ? 0 : 1);
