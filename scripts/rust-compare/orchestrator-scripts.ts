// Command scripts for compare-orchestrator.ts. A step is one command, or a write
// that stands for what a provider or the effect worker would have stored.
import { OpenCode2ProviderCapabilities } from "../../packages/provider-opencode/src/server/capabilities.ts";
import { ClaudeProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterSupport.ts";
import { CodexProviderCapabilities } from "../../apps/server/src/orchestration-v2/Adapters/CodexAdapterSupport.ts";

const PROJECT_ID = "project:ocmp";
const PROJECT_ROOT = "/tmp/ocmp-repo";
/** A second project, rooted at a folder that exists. */
export const OTHER_PROJECT_ID = "project:ocmp:other";
export const OTHER_PROJECT_ROOT = import.meta.dirname;
const CODEX = { instanceId: "codex", model: "gpt-fixture" };
const CLAUDE = { instanceId: "claudeAgent", model: "claude-fixture" };

export interface ScriptContext {
  readonly read: (sql: string, ...params: Array<string | number>) => Array<Record<string, unknown>>;
  readonly now: string;
  readonly index: number;
}

export type Step =
  | {
      /** A function reads what the command must quote from the database. */
      readonly command:
        | Record<string, unknown>
        | ((context: ScriptContext) => Record<string, unknown>);
      /** Sent by an agent that may use at most these modes. */
      readonly limit?: {
        readonly runtimeMode: "approval-required" | "full-access";
        readonly interactionMode: "plan" | "default";
      };
      readonly advanceMs?: number;
    }
  | {
      readonly write: (context: ScriptContext) => {
        readonly events?: Array<Record<string, unknown>>;
        readonly effects?: Array<Record<string, unknown>>;
      };
      readonly advanceMs?: number;
    }
  | {
      /** A `ProviderEventIngestInput`, as a provider adapter's event arrives. */
      readonly ingest: (context: ScriptContext) => Record<string, unknown>;
      /** Waits for Node's background reaction to what this stored. */
      readonly settle?: boolean;
      readonly advanceMs?: number;
    };

export interface Script {
  readonly name: string;
  readonly steps: ReadonlyArray<Step>;
  /** The administrator's `limits.maxRuntimeMode`. */
  readonly maxRuntimeMode?: "approval-required" | "auto-accept-edits" | "auto";
  /** Provider instances this project turns off. */
  readonly disabledForProject?: ReadonlyArray<string>;
  /** Thread groups are on, as Settings → Labs turns them on. */
  readonly threadGroups?: boolean;
}

const create = (
  threadId: string,
  extra: Record<string, unknown> = {},
  commandId = `cmd:create:${threadId}`,
): Step => ({
  command: {
    type: "thread.create",
    commandId,
    threadId,
    projectId: PROJECT_ID,
    title: "New thread",
    modelSelection: CODEX,
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    createdBy: "user",
    creationSource: "web",
    ...extra,
  },
});

let messageCounter = 0;
const send = (
  threadId: string,
  text: string,
  extra: Record<string, unknown> = {},
  dispatchMode: Record<string, unknown> = { type: "start_immediately" },
): Step => {
  messageCounter += 1;
  return {
    command: {
      type: "message.dispatch",
      commandId: `cmd:send:${messageCounter}`,
      threadId,
      messageId: `message:ocmp:${messageCounter}`,
      text,
      attachments: [],
      dispatchMode,
      createdBy: "user",
      creationSource: "web",
      ...extra,
    },
  };
};

const queue = { type: "queue_after_active" };

const runIdOf = (threadId: string, ordinal: number) =>
  `run:thread:${encodeURIComponent(threadId)}:ordinal:${ordinal}`;

const attachment = (name: string) => ({
  type: "file",
  id: `attachment-ocmp-${name}`,
  name: `${name}.txt`,
  mimeType: "text/plain",
  sizeBytes: 4,
});

/** A command about the run with this ordinal. */
const queued = (
  threadId: string,
  type: string,
  ordinal: number,
  extra: () => Record<string, unknown> = () => ({}),
): Step => command(type, threadId, { runId: runIdOf(threadId, ordinal), ...extra() });

const limited = (
  step: Step,
  limit: { runtimeMode: "approval-required" | "full-access"; interactionMode: "plan" | "default" },
): Step => ({ ...(step as { command: Record<string, unknown> }), limit });

const holdQueue = (threadId: string): Step =>
  patchRuns(
    threadId,
    (run) => run["status"] === "queued",
    () => ({ queueHeld: true }),
  );

let commandCounter = 0;
const command = (type: string, threadId: string, extra: Record<string, unknown> = {}): Step => {
  commandCounter += 1;
  return {
    command: { type, commandId: `cmd:state:${commandCounter}`, threadId, ...extra },
  };
};

const fork = (
  sourceThreadId: string,
  targetThreadId: string,
  sourcePoint: Record<string, unknown>,
  extra: Record<string, unknown> = {},
): Step => {
  commandCounter += 1;
  return {
    command: {
      type: "thread.fork",
      commandId: `cmd:state:${commandCounter}`,
      sourceThreadId,
      targetThreadId,
      sourcePoint,
      createdBy: "user",
      creationSource: "web",
      ...extra,
    },
  };
};

const mergeBack = (
  sourceThreadId: string,
  targetThreadId: string,
  sourcePoint: Record<string, unknown>,
): Step => {
  commandCounter += 1;
  return {
    command: {
      type: "thread.merge_back",
      commandId: `cmd:state:${commandCounter}`,
      sourceThreadId,
      targetThreadId,
      sourcePoint,
      createdBy: "user",
      creationSource: "web",
    },
  };
};

const move = (threadId: string, expected: string | null, handoff: Record<string, unknown> | null) =>
  command("thread.handoff.update", threadId, { expected, handoff });
/** A provider that cannot change a session's runtime mode. */
const fixedMode = {
  ...CodexProviderCapabilities,
  sessions: { ...CodexProviderCapabilities.sessions, supportsRuntimeModeSwitchInSession: false },
};
const moveWorkspace = (threadId: string, change: Record<string, unknown>) =>
  command("thread.workspace.move", threadId, {
    projectId: PROJECT_ID,
    worktreePath: null,
    expectedProjectId: PROJECT_ID,
    expectedWorktreePath: null,
    ...change,
  });
const adopt = (threadId: string, projectId: string) =>
  command("thread.project.adopt-folder", threadId, { projectId });
const moveTo = {
  handoffId: "handoff:ocmp:1",
  environmentId: "environment:ocmp",
  label: "Studio",
};

const WORKTREE = "/tmp/ocmp-worktree";

/** A finished first run with a file checkpoint of the thread's worktree. */
const rewindable = (threadId: string, status: "ready" | "missing" = "ready"): Array<Step> => [
  create(threadId, { worktreePath: WORKTREE, branch: "topic" }),
  send(threadId, "Work"),
  ...streamingSteps(threadId),
  finishRun(threadId),
  checkpointed(threadId, status),
];

/** The checkpoint a thread's first run left. */
const checkpointed = (threadId: string, status: "ready" | "missing" = "ready"): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    const meta = { runId: ids.runId, providerInstanceId: "codex" };
    return {
      events: [
        event(context, "scope", "checkpoint-scope.created", threadId, {
          id: "checkpoint-scope:ocmp",
          threadId,
          runId: ids.runId,
          nodeId: ids.rootNodeId,
          parentScopeId: null,
          providerThreadId: ids.providerThreadId,
          kind: "root_run",
          ordinalWithinParent: 0,
          advancesAppRunCount: true,
          cwd: WORKTREE,
          createdAt: context.now,
        }),
        event(
          context,
          "checkpoint",
          "checkpoint.captured",
          threadId,
          {
            id: "checkpoint:ocmp:1",
            threadId,
            scopeId: "checkpoint-scope:ocmp",
            runId: ids.runId,
            nodeId: ids.rootNodeId,
            parentCheckpointId: null,
            ordinalWithinScope: 1,
            appRunOrdinal: 1,
            ref: "refs/ocean/ocmp/ordinal/1",
            status,
            files: [],
            capturedAt: context.now,
          },
          meta,
        ),
      ],
    };
  },
});

const rewind = (threadId: string, extra: Record<string, unknown> = {}) =>
  command("checkpoint.rollback", threadId, {
    checkpointId: "checkpoint:ocmp:1",
    scopeId: "checkpoint-scope:ocmp",
    ...extra,
  });

const pull = (number: number) => ({
  host: "github.com",
  repository: "acme/tool",
  number,
});
const pullUrl = (number: number) => `https://github.com/acme/tool/pull/${number}`;

const linkPull = (threadId: string, number: number, source = "manual") =>
  command("thread.pull-request.link", threadId, {
    ...pull(number),
    url: pullUrl(number),
    source,
  });

const watchPull = (
  threadId: string,
  number: number,
  watching: boolean,
  extra: Record<string, unknown> = {},
) => command("thread.pull-request.watch", threadId, { ...pull(number), watching, ...extra });

const storedWatch = (context: ScriptContext, threadId: string, number: number): Row =>
  (threadRow(context, threadId)["pullRequests"] as Row[]).find(
    (link) => link["number"] === number,
  )!["watch"] as Row;

/** What a read of a watched pull request reports, quoting the stored watch. */
const readWatch = (
  threadId: string,
  number: number,
  report: (watch: Row) => Record<string, unknown>,
): Step => {
  commandCounter += 1;
  const commandId = `cmd:state:${commandCounter}`;
  return {
    command: (context) => {
      const watch = storedWatch(context, threadId, number);
      return {
        type: "thread.pull-request-watch.sync",
        commandId,
        threadId,
        ...pull(number),
        startedAt: watch["startedAt"],
        ...report(watch),
      };
    },
  };
};

const snapshot = (state: "open" | "merged") => ({
  title: "Fix it",
  state,
  isDraft: false,
  headBranch: "topic",
  baseBranch: "main",
  updatedAt: null,
  syncedAt: "2026-06-01T12:00:00.000Z",
  checksState: "pending",
});

const deferred = {
  type: "defer_start",
  workspaceStrategy: { type: "worktree", baseRef: "main" },
};

const prepared = (threadId: string, step: string, ordinal: number, extra: Row = {}) =>
  command(`prepared-run.${step}`, threadId, { runId: runIdOf(threadId, ordinal), ...extra });

const preparationFailed = {
  failure: { class: "unknown", message: "No space left", code: null, retryable: true },
};

/** A task the thread's agent delegated, as `delegated_task.request` would leave it. */
/** Sets what the thread's session still runs in the background. */
const backgroundTasks = (threadId: string, tasks: ReadonlyArray<Row>): Step => ({
  write: (context) => ({
    events: payloads(context, "provider_threads", threadId).map((providerThread) =>
      event(context, "provider-thread", "provider-thread.updated", threadId, {
        ...providerThread,
        pendingBackgroundTasks: tasks,
        updatedAt: context.now,
      }),
    ),
  }),
});

/** An item of the latest run's tools. */
const toolItem = (threadId: string, name: string, status: string, fields: Row): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    return {
      events: [
        event(
          context,
          `item:${name}`,
          "turn-item.updated",
          threadId,
          {
            ...item(context, threadId, ids, name, 40, status, fields),
            nodeId: null,
            providerThreadId: null,
            providerTurnId: null,
          },
          { runId: ids.runId },
        ),
      ],
    };
  },
});

const nativeAgent = {
  type: "subagent",
  subagentId: "node:provider:codex:native-item:scout",
  origin: "provider_native",
  driver: "codex",
  providerInstanceId: "codex",
  childThreadId: null,
  prompt: "Look around",
  result: null,
};

/** A question the person answers with their next message. */
const openQuestion = (threadId: string): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    const meta = { runId: ids.runId };
    const nodeId = "node:provider:codex:native-item:ask";
    const requestId = "runtime-request:ocmp:ask";
    return {
      events: [
        event(
          context,
          "ask-node",
          "node.updated",
          threadId,
          {
            ...node(context, threadId, ids, "ask", "user_input_request", "waiting", {
              runtimeRequestId: requestId,
              providerTurnId: null,
            }),
          },
          meta,
        ),
        event(
          context,
          "ask-request",
          "runtime-request.updated",
          threadId,
          {
            id: requestId,
            nodeId,
            providerTurnId: null,
            nativeRequestRef: ref("ask"),
            kind: "user_input",
            status: "pending",
            responseCapability: { type: "message" },
            createdAt: context.now,
            resolvedAt: null,
          },
          meta,
        ),
        event(
          context,
          "ask-item",
          "turn-item.updated",
          threadId,
          {
            ...item(context, threadId, ids, "ask", 41, "waiting", {
              type: "user_input_request",
              requestId,
              questions: [
                {
                  id: "which",
                  header: "Which",
                  question: "Which one?",
                  options: [{ label: "A", description: "The first" }],
                },
              ],
            }),
            providerTurnId: null,
          },
          meta,
        ),
      ],
    };
  },
});

/** Makes the queued message a delegation's wake. */
const asWake = (threadId: string, ordinal: number, taskIds: ReadonlyArray<string>): Step => ({
  write: (context) => {
    const run = payloads(context, "runs", threadId).find((row) => row["ordinal"] === ordinal)!;
    const message = payloads(context, "messages", threadId).find(
      (row) => row["id"] === run["userMessageId"],
    )!;
    return {
      events: [
        event(context, "wake-message", "message.updated", threadId, {
          ...message,
          delegatedCompletion: {
            parentRunId: runIdOf(threadId, 1),
            generation: 1,
            taskIds,
          },
        }),
      ],
    };
  },
});

const delegatedTask = (
  threadId: string,
  status: string,
  extra: (context: ScriptContext) => Record<string, unknown> = () => ({}),
  taskId = "node:delegated:ocmp",
): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    return {
      events: [
        event(
          context,
          `task:${taskId}`,
          "subagent.updated",
          threadId,
          {
            id: taskId,
            threadId,
            runId: ids.runId,
            parentNodeId: ids.rootNodeId,
            origin: "app_owned",
            createdBy: "agent",
            driver: "codex",
            providerInstanceId: "codex",
            providerThreadId: null,
            childThreadId: null,
            nativeTaskRef: null,
            prompt: "Look around",
            title: null,
            model: "gpt-child",
            status,
            result: null,
            startedAt: context.now,
            completedAt: null,
            updatedAt: context.now,
            ...extra(context),
          },
          { runId: ids.runId },
        ),
      ],
    };
  },
});

/** The node and card a delegation leaves beside its task. */
const delegatedShow = (threadId: string, taskId = "node:delegated:ocmp"): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    const meta = { runId: ids.runId };
    return {
      events: [
        event(
          context,
          `node:${taskId}`,
          "node.updated",
          threadId,
          {
            ...node(context, threadId, ids, "delegated", "subagent", "running"),
            id: taskId,
            countsForRun: false,
            providerThreadId: null,
            providerTurnId: null,
            nativeItemRef: null,
          },
          meta,
        ),
        event(
          context,
          `card:${taskId}`,
          "turn-item.updated",
          threadId,
          {
            ...item(context, threadId, ids, "delegated", 40, "running", {
              type: "subagent",
              subagentId: taskId,
              origin: "app_owned",
              driver: "codex",
              providerInstanceId: "codex",
              childThreadId: null,
              prompt: "Look around",
              result: null,
            }),
            id: `turn-item:delegated:${taskId}`,
            nodeId: taskId,
          },
          meta,
        ),
      ],
    };
  },
});

const pendingDelivery = { state: "pending", observedByRunId: null };

/** The parent run owes a wake, its queued second run, for these tasks. */
const owedWake = (threadId: string, taskIds: ReadonlyArray<string>): Step =>
  patchRuns(
    threadId,
    (run) => run["ordinal"] === 1,
    (context) => ({
      delegatedCompletion: {
        disposition: "open",
        nextGeneration: 2,
        delivery: {
          generation: 1,
          messageId: payloads(context, "runs", threadId).find((run) => run["ordinal"] === 2)![
            "userMessageId"
          ],
          taskIds,
        },
      },
    }),
  );

const resolveDelivery = (
  threadId: string,
  action: "acknowledge" | "dispose",
  taskId: string,
  extra: Record<string, unknown> = {},
) =>
  command(`delegated_task.completion-delivery.${action}`, threadId, {
    parentThreadId: threadId,
    taskId,
    ...extra,
  });

const stopSubagent = (threadId: string, taskId: string): Step => {
  commandCounter += 1;
  const commandId = `cmd:state:${commandCounter}`;
  return {
    command: (context) => ({
      type: "subagent.stop",
      commandId,
      threadId,
      runId: running(context, threadId).runId,
      subagentId: taskId,
    }),
  };
};

/** A subagent Claude runs itself, on the turn of the thread's latest run. */
const claudeSubagent = (threadId: string, taskId: string, strength: string): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    const meta = { runId: ids.runId };
    return {
      events: [
        event(
          context,
          `turn:${taskId}`,
          "provider-turn.updated",
          threadId,
          providerTurn(context, ids, "running"),
          meta,
        ),
        event(
          context,
          `native:${taskId}`,
          "subagent.updated",
          threadId,
          {
            id: taskId,
            threadId,
            runId: ids.runId,
            parentNodeId: ids.rootNodeId,
            origin: "provider_native",
            createdBy: "agent",
            driver: "claudeAgent",
            providerInstanceId: "claudeAgent",
            providerThreadId: ids.providerThreadId,
            childThreadId: null,
            nativeTaskRef: { driver: "claudeAgent", nativeId: "task-1", strength },
            prompt: "Search",
            title: null,
            model: "claude-fixture",
            status: "running",
            result: null,
            startedAt: context.now,
            completedAt: null,
            updatedAt: context.now,
          },
          meta,
        ),
      ],
    };
  },
});

/** A native subagent of the running turn, with its node and row, and a thread of its own. */
const spawnedAgent = (
  lead: string,
  kid: string,
  name: string,
  extra: Row = {},
  row = true,
  // Set for an agent a subagent started: the thread whose run it all began in.
  under?: string,
): Step => ({
  write: (context) => {
    const ids = running(context, under ?? lead);
    const runless = under === undefined ? {} : { runId: null };
    const id = `node:provider:codex:native-item:${name}`;
    const meta = { ...(under === undefined ? { runId: ids.runId } : {}), nodeId: id };
    const own = (key: string, type: string, payload: Row) =>
      event(context, `${key}:${name}`, type, lead, payload, meta);
    return {
      events: [
        own("agent", "subagent.updated", {
          id,
          threadId: lead,
          runId: ids.runId,
          parentNodeId: ids.rootNodeId,
          origin: "provider_native",
          createdBy: "agent",
          driver: "codex",
          providerInstanceId: "codex",
          providerThreadId: ids.providerThreadId,
          childThreadId: kid,
          nativeTaskRef: ref(name),
          prompt: "Look around",
          title: "Scout",
          model: "gpt-child",
          status: "running",
          result: null,
          startedAt: context.now,
          completedAt: null,
          updatedAt: context.now,
          ...runless,
          ...extra,
        }),
        own(
          "agent-node",
          "node.updated",
          node(context, lead, ids, name, "subagent", "running", runless),
        ),
        ...(row
          ? [
              own(
                "agent-item",
                "turn-item.updated",
                item(context, lead, ids, name, 2, "running", {
                  ...runless,
                  type: "subagent",
                  subagentId: id,
                  origin: "provider_native",
                  driver: "codex",
                  providerInstanceId: "codex",
                  childThreadId: kid,
                  prompt: "Look around",
                  result: null,
                }),
              ),
            ]
          : []),
      ],
    };
  },
});

/** A subagent's thread has no run: only its root turn holds what it does. */
const childWork = (lead: string, kid: string): Step => ({
  write: (context) => {
    const ids = running(context, lead);
    const root = "node:provider:codex:native-item:kid-root";
    const at = { runId: null, nodeId: root, providerThreadId: null, providerTurnId: null };
    const theirs = (key: string, type: string, payload: Row) =>
      event(context, `kid:${key}`, type, kid, payload, { nodeId: root });
    const part = (name: string, ordinal: number, status: string, fields: Row) =>
      theirs(name, "turn-item.updated", {
        ...item(context, kid, ids, name, ordinal, status, fields),
        ...at,
      });
    return {
      events: [
        theirs("root", "node.updated", {
          ...node(context, kid, ids, "kid-root", "root_turn", "running"),
          runId: null,
          parentNodeId: null,
          rootNodeId: root,
          countsForRun: false,
          providerThreadId: null,
          providerTurnId: null,
        }),
        part("reading", 1, "running", { type: "command_execution", input: "ls" }),
        part("asked", 2, "completed", { type: "command_execution", input: "pwd" }),
        part("saying", 3, "running", {
          type: "assistant_message",
          messageId: "message:kid:saying",
          text: "Looking",
          streaming: true,
        }),
        theirs(
          "turn",
          "provider-turn.updated",
          providerTurn(context, ids, "running", {
            id: "turn:kid",
            providerThreadId: `provider-thread:${kid}`,
            nodeId: root,
            runAttemptId: null,
          }),
        ),
      ],
    };
  },
});

/** The server's card for a thread an agent created from its running run. */
const recordCreated = (
  parentThreadId: string,
  targetThreadId: string,
  targetRunId: string | null,
): Step => {
  commandCounter += 1;
  const commandId = `cmd:state:${commandCounter}`;
  return {
    command: (context) => {
      const ids = running(context, parentThreadId);
      return {
        type: "thread.created.record",
        commandId,
        parentThreadId,
        parentRunId: ids.runId,
        parentNodeId: ids.rootNodeId,
        targetThreadId,
        targetRunId,
      };
    },
  };
};

const wakePolicy = (parentThreadId: string, completionWake: string) =>
  command("delegated_task.wake-policy", parentThreadId, {
    parentThreadId,
    taskId: "node:delegated:ocmp",
    completionWake,
  });

const unresponsive = (threadId: string): Step => {
  commandCounter += 1;
  const commandId = `cmd:state:${commandCounter}`;
  return {
    command: (context) => ({
      type: "thread.interrupt.unresponsive",
      commandId,
      threadId,
      providerThreadId: running(context, threadId).providerThreadId,
      providerTurnId: TURN,
    }),
  };
};

/** The card a Stop leaves while its provider has not answered. */
const stopRequested = (threadId: string): Step => ({
  write: (context) => {
    const ids = running(context, threadId);
    return {
      events: [
        event(
          context,
          "stop",
          "turn-item.updated",
          threadId,
          item(context, threadId, ids, "stop", 9, "completed", {
            type: "run_interrupt_request",
            message: "Stop",
          }),
          { runId: ids.runId },
        ),
      ],
    };
  },
});

type Row = Record<string, unknown>;

const payloads = (context: ScriptContext, table: string, threadId: string): Row[] =>
  context
    .read(
      `SELECT payload_json FROM orchestration_v2_projection_${table} WHERE thread_id = ?`,
      threadId,
    )
    .map((row) => JSON.parse(row["payload_json"] as string) as Row);

const threadRow = (context: ScriptContext, threadId: string): Row =>
  payloads(context, "threads", threadId)[0]!;

const event = (
  context: ScriptContext,
  name: string,
  type: string,
  threadId: string,
  payload: Row,
  extra: Row = {},
): Row => ({
  id: `event:seed:${context.index}:${name}`,
  type,
  threadId,
  occurredAt: context.now,
  payload,
  ...extra,
});

/** Changes the stored thread, as a service that is not ported yet would. */
const patchThread = (
  threadId: string,
  patch: (context: ScriptContext) => Row,
  type = "thread.metadata-updated",
): Step => ({
  write: (context) => ({
    events: [
      event(context, "thread", type, threadId, {
        ...threadRow(context, threadId),
        ...patch(context),
        updatedAt: context.now,
      }),
    ],
  }),
});

const patchRuns = (
  threadId: string,
  choose: (run: Row) => boolean,
  patch: (context: ScriptContext, run: Row) => Row,
): Step => ({
  write: (context) => ({
    events: payloads(context, "runs", threadId)
      .filter(choose)
      .map((run) =>
        event(
          context,
          `run:${run["ordinal"]}`,
          "run.updated",
          threadId,
          { ...run, ...patch(context, run) },
          { runId: run["id"], providerInstanceId: run["providerInstanceId"] },
        ),
      ),
  }),
});

/**
 * The turn of the running run ends: run completed, provider thread bound to the
 * app thread. `capture` leaves its checkpoint capture pending.
 */
const finishRun = (threadId: string, capture = false): Step => ({
  write: (context) => {
    const run = payloads(context, "runs", threadId).find((row) => row["status"] === "starting")!;
    const providerThread = payloads(context, "provider_threads", threadId).find(
      (row) => row["id"] === run["providerThreadId"],
    )!;
    const meta = { runId: run["id"], providerInstanceId: run["providerInstanceId"] };
    return {
      events: [
        event(
          context,
          "run",
          "run.updated",
          threadId,
          { ...run, status: "completed", startedAt: context.now, completedAt: context.now },
          meta,
        ),
        event(
          context,
          "provider-thread",
          "provider-thread.updated",
          threadId,
          {
            ...providerThread,
            status: "idle",
            nativeThreadRef: {
              driver: providerThread["driver"],
              nativeId: `native:${threadId}`,
              strength: "strong",
            },
            updatedAt: context.now,
          },
          { providerInstanceId: run["providerInstanceId"] },
        ),
        event(context, "thread", "thread.metadata-updated", threadId, {
          ...threadRow(context, threadId),
          activeProviderThreadId: providerThread["id"],
          updatedAt: context.now,
        }),
      ],
      effects: capture
        ? [
            {
              id: `effect:checkpoint.capture:${run["id"]}`,
              commandId: "cmd:seed",
              threadId,
              request: {
                type: "checkpoint.capture",
                runId: run["id"],
                scopeId: "checkpoint-scope:seed",
              },
            },
          ]
        : [],
    };
  },
});

/** The run a script's send started, and the ids its provider would report on. */
const running = (context: ScriptContext, threadId: string, choose = (_: Row) => true) => {
  const run = payloads(context, "runs", threadId).findLast(choose)!;
  return {
    run,
    runId: run["id"] as string,
    attemptId: run["activeAttemptId"] as string,
    rootNodeId: run["rootNodeId"] as string,
    providerThreadId: run["providerThreadId"] as string,
  };
};

const SESSION = "provider-session:provider-instance:codex:shared";
const TURN = "provider-turn:provider:codex:native-turn:turn-1";

/** A provider event of the thread's latest run, as `RunExecutionService` routes it. */
const provider = (
  threadId: string,
  event: (context: ScriptContext, ids: ReturnType<typeof running>) => Row,
  advanceMs?: number,
  driver = "codex",
  choose?: (run: Row) => boolean,
): Step => ({
  ...(advanceMs === undefined ? {} : { advanceMs }),
  ingest: (context) => {
    const ids = running(context, threadId, choose);
    return {
      providerSessionId: SESSION,
      providerInstanceId: driver,
      threadId,
      runId: ids.runId,
      nodeId: ids.rootNodeId,
      event: { driver, ...event(context, ids) },
    };
  },
});

const ref = (nativeId: string) => ({ driver: "codex", nativeId, strength: "strong" });

const node = (
  context: ScriptContext,
  threadId: string,
  ids: ReturnType<typeof running>,
  name: string,
  kind: string,
  status: string,
  extra: Row = {},
): Row => ({
  id: `node:provider:codex:native-item:${name}`,
  threadId,
  runId: ids.runId,
  parentNodeId: ids.rootNodeId,
  rootNodeId: ids.rootNodeId,
  kind,
  status,
  countsForRun: true,
  providerThreadId: ids.providerThreadId,
  providerTurnId: TURN,
  nativeItemRef: ref(name),
  runtimeRequestId: null,
  checkpointScopeId: null,
  startedAt: "2026-06-01T12:00:10.000Z",
  completedAt: status === "completed" ? context.now : null,
  ...extra,
});

const item = (
  context: ScriptContext,
  threadId: string,
  ids: ReturnType<typeof running>,
  name: string,
  ordinal: number,
  status: string,
  fields: Row,
): Row => ({
  id: `turn-item:provider:codex:native-item:${name}`,
  threadId,
  runId: ids.runId,
  nodeId: `node:provider:codex:native-item:${name}`,
  providerThreadId: ids.providerThreadId,
  providerTurnId: TURN,
  nativeItemRef: ref(name),
  parentItemId: null,
  ordinal,
  status,
  title: null,
  startedAt: "2026-06-01T12:00:10.000Z",
  completedAt: status === "completed" ? context.now : null,
  updatedAt: context.now,
  ...fields,
});

const providerTurn = (
  context: ScriptContext,
  ids: ReturnType<typeof running>,
  status: string,
  extra: Row = {},
): Row => ({
  id: TURN,
  providerThreadId: ids.providerThreadId,
  nodeId: ids.rootNodeId,
  runAttemptId: ids.attemptId,
  nativeTurnRef: ref("turn-1"),
  ordinal: 1,
  status,
  startedAt: "2026-06-01T12:00:10.000Z",
  completedAt: status === "running" ? null : context.now,
  ...extra,
});

const todo = (threadId: string, ids: ReturnType<typeof running>, steps: Array<Row>): Row => ({
  id: "plan:ocmp:todo",
  threadId,
  runId: ids.runId,
  nodeId: ids.rootNodeId,
  status: "active",
  kind: "todo_list",
  steps,
});

const step = (id: string, status: string, text = id): Row => ({ id, text, status });

/** The running turn, not a queued one, ends in this failure, shown as its error row. */
const turnFailed = (threadId: string, failureClass: string, extra: Row = {}): Array<Step> => {
  const failure = {
    class: failureClass,
    message: "The turn failed",
    code: null,
    retryable: false,
    ...extra,
  };
  const active = (run: Row) => run["status"] !== "queued";
  return [
    provider(
      threadId,
      (context, ids) => ({
        type: "turn_item.updated",
        turnItem: item(context, threadId, ids, "failure", 9, "failed", {
          nodeId: ids.rootNodeId,
          type: "error",
          failure,
        }),
      }),
      undefined,
      "codex",
      active,
    ),
    provider(
      threadId,
      (_, ids) => ({
        type: "turn.terminal",
        providerThreadId: ids.providerThreadId,
        providerTurnId: TURN,
        runOrdinal: 1,
        status: "failed",
        failureItemOrdinal: 9,
        failure,
        threadDisposition: "reusable",
      }),
      undefined,
      "codex",
      active,
    ),
  ];
};

/** A turn that streams text, runs a command, asks approval, plans and ends. */
const streamingSteps = (threadId: string): Array<Step> => [
  provider(threadId, (context) => ({
    type: "provider_session.updated",
    providerSession: {
      id: SESSION,
      driver: "codex",
      providerInstanceId: "codex",
      status: "ready",
      cwd: "/tmp/ocmp-repo",
      model: "gpt-fixture",
      capabilities: CodexProviderCapabilities,
      createdAt: context.now,
      updatedAt: context.now,
      lastError: null,
    },
  })),
  provider(threadId, (context) => ({
    type: "provider_thread.updated",
    providerThread: {
      ...payloads(context, "provider_threads", threadId)[0]!,
      nativeThreadRef: ref("thread-native-1"),
      status: "active",
      updatedAt: context.now,
    },
  })),
  provider(threadId, (context, ids) => ({
    type: "provider_turn.updated",
    providerTurn: providerTurn(context, ids, "running"),
  })),
  provider(threadId, (context, ids) => ({
    type: "node.updated",
    node: node(context, threadId, ids, "reply", "assistant_message", "running"),
  })),
  // The adapter sends the same node again with the next delta: nothing to store.
  provider(threadId, (context, ids) => ({
    type: "node.updated",
    node: node(context, threadId, ids, "reply", "assistant_message", "running"),
  })),
  provider(threadId, (context, ids) => ({
    type: "turn_item.updated",
    turnItem: item(context, threadId, ids, "reply", 2, "running", {
      type: "assistant_message",
      messageId: "message:provider:codex:native-item:reply",
      text: "Hel",
      streaming: true,
    }),
  })),
  provider(threadId, (context, ids) => ({
    type: "message.updated",
    message: {
      createdBy: "agent",
      creationSource: "provider",
      id: "message:provider:codex:native-item:reply",
      threadId,
      runId: ids.runId,
      nodeId: "node:provider:codex:native-item:reply",
      role: "assistant",
      text: "Hello",
      attachments: [],
      streaming: true,
      createdAt: context.now,
      updatedAt: context.now,
    },
  })),
  provider(threadId, (context, ids) => ({
    type: "turn_item.updated",
    turnItem: item(context, threadId, ids, "think", 3, "completed", {
      type: "reasoning",
      text: "Thinking",
      streaming: false,
    }),
  })),
  provider(threadId, (context, ids) => ({
    type: "node.updated",
    node: node(context, threadId, ids, "ls", "tool_call", "running"),
  })),
  provider(threadId, (context, ids) => ({
    type: "turn_item.updated",
    turnItem: item(context, threadId, ids, "ls", 4, "running", {
      type: "command_execution",
      input: "ls",
    }),
  })),
  provider(threadId, () => ({
    type: "command_output.delta",
    threadId,
    itemId: "turn-item:provider:codex:native-item:ls",
    chunk: "a.txt\n",
  })),
  provider(threadId, (context, ids) => ({
    type: "node.updated",
    node: node(context, threadId, ids, "approve", "approval_request", "waiting", {
      runtimeRequestId: "runtime-request:ocmp:1",
    }),
  })),
  provider(threadId, (context) => ({
    type: "runtime_request.updated",
    runtimeRequest: {
      id: "runtime-request:ocmp:1",
      nodeId: "node:provider:codex:native-item:approve",
      providerTurnId: TURN,
      nativeRequestRef: ref("request-1"),
      kind: "command",
      status: "pending",
      responseCapability: { type: "live", providerSessionId: SESSION },
      createdAt: context.now,
      resolvedAt: null,
    },
  })),
  provider(threadId, (context, ids) => ({
    type: "turn_item.updated",
    turnItem: item(context, threadId, ids, "approve", 5, "waiting", {
      type: "approval_request",
      requestId: "runtime-request:ocmp:1",
      requestKind: "command",
      prompt: "rm -rf build",
    }),
  })),
  provider(threadId, (context, ids) => ({
    type: "plan.updated",
    plan: todo(threadId, ids, [step("a", "running"), step("b", "pending"), step("c", "pending")]),
  })),
  provider(
    threadId,
    (context, ids) => ({
      type: "plan.updated",
      plan: todo(threadId, ids, [
        step("a", "completed"),
        step("b", "running"),
        step("c", "pending"),
      ]),
    }),
    4000,
  ),
  provider(
    threadId,
    (context, ids) => ({
      type: "plan.updated",
      plan: todo(threadId, ids, [
        step("a", "completed"),
        step("b", "completed"),
        step("c", "completed", "c changed"),
      ]),
    }),
    2000,
  ),
  provider(threadId, () => ({
    type: "steer.updated",
    threadId,
    runId: "run:none",
    messageId: "message:none",
    status: "completed",
  })),
];

const steerInto = (threadId: string, ordinal: number) => ({
  type: "steer_active",
  targetRunId: runIdOf(threadId, ordinal),
});

const restartOf = (threadId: string, ordinal: number) => ({
  type: "restart_active",
  targetRunId: runIdOf(threadId, ordinal),
});

/** The run's provider session began it, as `ProviderTurnStartService` records. */
const beginRun = (threadId: string): Step =>
  patchRuns(
    threadId,
    (run) => run["status"] === "starting",
    (context) => ({ status: "running", startedAt: context.now }),
  );

const codexSession = (
  threadId: string,
  capabilities: unknown = CodexProviderCapabilities,
  driver = "codex",
): Step =>
  provider(
    threadId,
    (context) => ({
      type: "provider_session.updated",
      providerSession: {
        id: SESSION,
        driver,
        providerInstanceId: driver,
        status: "ready",
        cwd: "/tmp/ocmp-repo",
        model: "gpt-fixture",
        capabilities,
        createdAt: context.now,
        updatedAt: context.now,
        lastError: null,
      },
    }),
    undefined,
    driver,
  );

/** The provider turn of the running run begins. */
const codexTurn = (threadId: string, driver = "codex"): Step => ({
  ingest: (context) => {
    const run = payloads(context, "runs", threadId).find((row) => row["status"] === "running")!;
    const ids = {
      run,
      runId: run["id"] as string,
      attemptId: run["activeAttemptId"] as string,
      rootNodeId: run["rootNodeId"] as string,
      providerThreadId: run["providerThreadId"] as string,
    };
    return {
      providerSessionId: SESSION,
      providerInstanceId: driver,
      threadId,
      runId: ids.runId,
      nodeId: ids.rootNodeId,
      event: {
        driver,
        type: "provider_turn.updated",
        providerTurn: providerTurn(context, ids, "running"),
      },
    };
  },
  settle: true,
});

/** A steer the provider has not confirmed reading, as a live steer stores it. */
const unreadSteer = (threadId: string, messageId: string, text: string): Step => ({
  write: (context) => {
    const run = payloads(context, "runs", threadId).at(-1)!;
    const meta = {
      runId: run["id"],
      nodeId: run["rootNodeId"],
      providerInstanceId: run["providerInstanceId"],
    };
    const authored = { createdBy: "user", creationSource: "web" };
    return {
      events: [
        event(
          context,
          "steer-message",
          "message.updated",
          threadId,
          {
            ...authored,
            id: messageId,
            threadId,
            runId: run["id"],
            nodeId: run["rootNodeId"],
            role: "user",
            text,
            attachments: [],
            streaming: false,
            createdAt: context.now,
            updatedAt: context.now,
          },
          meta,
        ),
        event(
          context,
          "steer-item",
          "turn-item.updated",
          threadId,
          {
            ...authored,
            id: `turn-item:message:${encodeURIComponent(messageId)}`,
            threadId,
            runId: run["id"],
            nodeId: run["rootNodeId"],
            providerThreadId: run["providerThreadId"],
            providerTurnId: null,
            nativeItemRef: null,
            parentItemId: null,
            ordinal: 1_000_002,
            status: "pending",
            title: null,
            startedAt: context.now,
            completedAt: null,
            updatedAt: context.now,
            type: "user_message",
            messageId,
            inputIntent: "steer",
            text,
            attachments: [],
          },
          meta,
        ),
      ],
      effects: [
        {
          id: `effect:cmd:seed:provider-turn.steer:${messageId}`,
          commandId: "cmd:seed",
          threadId,
          request: {
            type: "provider-turn.steer",
            providerSessionId: SESSION,
            providerThreadId: run["providerThreadId"],
            providerTurnId: TURN,
            messageId,
            modelSelection: CODEX,
            steerFollowUpAfterRunOrdinal: 1,
          },
        },
      ],
    };
  },
});

const steeringScripts: ReadonlyArray<Script> = [
  {
    name: "steer-parked",
    steps: [
      create("thread:park"),
      send("thread:park", "Work"),
      send("thread:park", "Steer before it starts", {}, steerInto("thread:park", 1)),
      send("thread:park", "Auto while starting", { deliveryIntent: "auto" }),
      send("thread:park", "/compact", {}, steerInto("thread:park", 1)),
      send("thread:park", "Queued for later", {}, queue),
      command("queued-message.promote-to-steer", "thread:park", {
        queuedRunId: runIdOf("thread:park", 5),
        targetRunId: runIdOf("thread:park", 1),
      }),
      command("queued-message.promote-to-steer", "thread:park", {
        queuedRunId: runIdOf("thread:park", 1),
        targetRunId: runIdOf("thread:park", 1),
      }),
      codexSession("thread:park"),
      beginRun("thread:park"),
      // The turn begins, so the parked messages are promoted; no session is open here.
      codexTurn("thread:park"),
      send("thread:park", "Steer a turn whose process is gone", {}, steerInto("thread:park", 1)),
      send("thread:park", "Restart it", {}, restartOf("thread:park", 1)),
      send("thread:park", "/review", {}, steerInto("thread:park", 1)),
      command("queued-message.promote-to-steer", "thread:park", {
        queuedRunId: runIdOf("thread:park", 2),
        targetRunId: runIdOf("thread:park", 1),
      }),
    ],
  },
  {
    // A steer may name another model whatever the agent, and only Claude and
    // Codex ever give a message a turn of its own.
    name: "steer-another-model",
    steps: (() => {
      const first = { instanceId: "opencode", model: "openai/one" };
      const other = { instanceId: "opencode", model: "openai/two" };
      return [
        create("thread:open", { modelSelection: first }),
        send("thread:open", "Work", { modelSelection: first }),
        codexSession("thread:open", OpenCode2ProviderCapabilities, "opencode"),
        beginRun("thread:open"),
        codexTurn("thread:open", "opencode"),
        send(
          "thread:open",
          "With the other model",
          { modelSelection: other },
          steerInto("thread:open", 1),
        ),
        send("thread:open", "Queued one", { modelSelection: other }, queue),
        command("queued-message.promote-to-steer", "thread:open", {
          queuedRunId: runIdOf("thread:open", 2),
          targetRunId: runIdOf("thread:open", 1),
        }),
      ];
    })(),
  },
  {
    // A goal command never joins a turn: one that starts or ends goal work stops
    // the run and goes first, and the rest wait.
    name: "goal-commands",
    steps: (() => {
      const auto = { deliveryIntent: "auto" };
      const activeGoal = (threadId: string): Step => ({
        write: (context) => ({
          events: payloads(context, "provider_threads", threadId).map((providerThread) =>
            event(context, "goal", "provider-thread.updated", threadId, {
              ...providerThread,
              goal: { objective: "Ship it", status: "active" },
              updatedAt: context.now,
            }),
          ),
        }),
      });
      const working = (threadId: string): Step[] => [
        create(threadId),
        send(threadId, "Work"),
        codexSession(threadId),
        beginRun(threadId),
        codexTurn(threadId),
      ];
      return [
        ...working("thread:goal"),
        // Showing changes no goal work, so it only waits.
        send("thread:goal", "/goal", auto),
        send("thread:goal", "/goal pause", auto),
        // Only a goal command must run alone; a path that starts like one steers.
        send("thread:goal", "/goals/list.ts is stale", {}, steerInto("thread:goal", 1)),
        send("thread:goal", "/goal ship it", {}, steerInto("thread:goal", 1)),
        queued("thread:goal", "queued-run.edit", 3, () => ({ text: "/goal resume" })),
        command("queued-message.promote-to-steer", "thread:goal", {
          queuedRunId: runIdOf("thread:goal", 4),
          targetRunId: runIdOf("thread:goal", 1),
        }),
        ...working("thread:active"),
        activeGoal("thread:active"),
        // Ending a goal under way stops its run; a send that asked to queue never does.
        send("thread:active", "/goal clear", {}, queue),
        send("thread:active", "/goal pause", auto),
        command("queued-message.promote-to-steer", "thread:active", {
          queuedRunId: runIdOf("thread:active", 2),
          targetRunId: runIdOf("thread:active", 1),
        }),
        create("thread:claude", { modelSelection: CLAUDE }),
        send("thread:claude", "Work", { modelSelection: CLAUDE }),
        send("thread:claude", "/goal pause", { modelSelection: CLAUDE }, queue),
        send("thread:claude", "/goal resume", { modelSelection: CLAUDE, ...auto }),
        send("thread:claude", "/goal finish it", { modelSelection: CLAUDE, ...auto }),
        send("thread:claude", "/goalkeeper drills", { modelSelection: CLAUDE, ...auto }),
      ];
    })(),
  },
  {
    name: "restart-by-stop",
    steps: [
      create("thread:again", { modelSelection: CLAUDE }),
      send("thread:again", "Work", { modelSelection: CLAUDE }),
      send("thread:again", "Waiting", {}, queue),
      {
        write: (context) => ({
          events: [
            event(context, "session", "provider-session.attached", "thread:again", {
              id: payloads(context, "provider_threads", "thread:again")[0]!["providerSessionId"],
              driver: "claudeAgent",
              providerInstanceId: "claudeAgent",
              status: "ready",
              cwd: "/tmp/ocmp-repo",
              model: "claude-fixture",
              capabilities: ClaudeProviderCapabilities,
              createdAt: context.now,
              updatedAt: context.now,
              lastError: null,
            }),
          ],
        }),
      },
      beginRun("thread:again"),
      send(
        "thread:again",
        "Do this instead",
        { senderThreadId: "thread:sender" },
        restartOf("thread:again", 1),
      ),
      send("thread:again", "And again", { deliveryIntent: "restart" }),
    ],
  },
  {
    name: "unread-steer",
    steps: [
      create("thread:unread"),
      send("thread:unread", "Work"),
      send("thread:unread", "Queued first", {}, queue),
      codexSession("thread:unread"),
      unreadSteer("thread:unread", "message:ocmp:unread", "Also the tests"),
      patchRuns(
        "thread:unread",
        (run) => run["status"] === "starting",
        (context) => ({ status: "completed", startedAt: context.now, completedAt: context.now }),
      ),
      send("thread:unread", "Next"),
    ],
  },
];

/** An agent's `delegate_task` from the parent's running turn. */
const delegate = (
  name: string,
  extra: Record<string, unknown> = {},
  parent = "thread:parent",
): Step => ({
  command: (context) => {
    const ids = running(context, parent);
    return {
      type: "delegated_task.request",
      commandId: `cmd:delegate:${name}`,
      parentThreadId: parent,
      parentRunId: ids.runId,
      parentNodeId: ids.rootNodeId,
      task: `Do the ${name} work`,
      modelSelection: CODEX,
      runtimeMode: "full-access",
      interactionMode: "default",
      completionWake: "settled_only",
      createdBy: "agent",
      creationSource: "mcp",
      ...extra,
    };
  },
});

const CHILD = "thread:delegated-task:cmd%3Adelegate%3Afirst";

/** The first task has its result, as when its child's run ended. */
const reported: Step = {
  write: (context) => ({
    events: payloads(context, "subagents", "thread:parent")
      .slice(0, 1)
      .map((task) =>
        event(
          context,
          "reported",
          "subagent.updated",
          "thread:parent",
          { ...task, status: "completed", result: "Done.", completedAt: context.now },
          { runId: task["runId"], nodeId: task["id"] },
        ),
      ),
  }),
};

/** A message into the first task's child thread. */
const toChild = (name: string, extra: Record<string, unknown> = {}): Step =>
  send(CHILD, `More ${name} work`, extra, queue);

export const scripts: ReadonlyArray<Script> = [
  ...steeringScripts,
  {
    name: "create",
    steps: [
      create("thread:a"),
      // A repeat returns the first result; the same id for another thread is refused.
      create("thread:a"),
      create("thread:b", {}, "cmd:create:thread:a"),
      create("thread:a", {}, "cmd:create:again"),
      create("thread:a", {}, "cmd:create:again"),
      create("thread:c", {
        modelSelection: { ...CLAUDE, options: [{ id: "effort", value: "high" }] },
        runtimeMode: "approval-required",
        interactionMode: "plan",
        branch: "feature/x",
        worktreePath: "/tmp/ocmp-worktree",
        titleRenamed: true,
        title: "Named by hand",
        reviewPullRequest: {
          host: "github.com",
          repository: "example/repo",
          number: 7,
          url: "https://github.com/example/repo/pull/7",
        },
        group: "Experiments",
      }),
    ],
  },
  {
    name: "send-and-queue",
    steps: [
      create("thread:codex"),
      send("thread:codex", "Explain this project", { titleSeed: "Explain this project" }),
      // The run has not started its provider turn yet, so these wait.
      send("thread:codex", "Then add a test", {}, queue),
      send("thread:codex", "And run it", { deliveryIntent: "auto" }),
      send("thread:codex", "Later", { explicitQueue: true }, queue),
      send("thread:codex", "/compact", {}, queue),
      send(
        "thread:codex",
        "With another model",
        { modelSelection: { instanceId: "codex", model: "gpt-other" } },
        queue,
      ),
      send("thread:codex", "After the other model", {}, queue),
    ],
  },
  {
    name: "send-claude-worktree",
    steps: [
      create("thread:claude", { modelSelection: CLAUDE, worktreePath: "/tmp/ocmp-worktree" }),
      send("thread:claude", "Fix the bug", { modelSelection: CLAUDE, titleSeed: "Fix the bug" }),
      send("thread:claude", "Also the docs", {}, queue),
    ],
  },
  {
    name: "create-with-message",
    steps: [
      create("thread:initial", {
        initialMessage: {
          messageId: "message:ocmp:initial",
          text: "Start here",
          attachments: [],
          titleSeed: "Start here",
        },
      }),
      create("thread:deferred", {
        modelSelection: CLAUDE,
        initialMessage: {
          messageId: "message:ocmp:deferred",
          text: "Start in a worktree",
          attachments: [],
          workspaceStrategy: { type: "worktree", baseRef: "main", startFromOrigin: false },
        },
      }),
      send("thread:deferred", "While it prepares", {}, queue),
    ],
  },
  {
    name: "after-completion",
    steps: [
      create("thread:done"),
      send("thread:done", "First", { titleSeed: "First" }),
      finishRun("thread:done"),
      // The provider thread and session carry over to the next run.
      send("thread:done", "Second"),
      finishRun("thread:done"),
      send("thread:done", "Third, other model", {
        modelSelection: { instanceId: "codex", model: "gpt-other" },
      }),
      finishRun("thread:done"),
      send("thread:done", "Fourth, auto", { deliveryIntent: "auto" }),
      finishRun("thread:done"),
      send("thread:done", "Fifth, steer with nothing running", { deliveryIntent: "steer" }),
    ],
  },
  {
    name: "awaiting-capture",
    steps: [
      create("thread:capture"),
      send("thread:capture", "First"),
      finishRun("thread:capture", true),
      // The turn ended but its capture has not, so these still line up behind it.
      send("thread:capture", "Queued behind the capture", {}, queue),
      send("thread:capture", "Started behind the capture"),
    ],
  },
  {
    name: "held-queue",
    steps: [
      create("thread:held"),
      send("thread:held", "Work"),
      send("thread:held", "Queued one", {}, queue),
      send("thread:held", "Queued two", {}, queue),
      patchRuns(
        "thread:held",
        (run) => run["status"] === "queued",
        () => ({ queueHeld: true }),
      ),
      // An agent's message stays held behind the held queue; a provider's answer does not.
      send("thread:held", "From an agent", { createdBy: "agent", creationSource: "mcp" }, queue),
      send(
        "thread:held",
        "A provider answer",
        { createdBy: "agent", creationSource: "provider" },
        queue,
      ),
      // A message a person sends releases the hold.
      send("thread:held", "Person resumes", {}, queue),
    ],
  },
  {
    name: "shelved-threads",
    steps: [
      create("thread:settled"),
      patchThread(
        "thread:settled",
        (context) => ({ settledOverride: "settled", settledAt: context.now }),
        "thread.settled",
      ),
      send("thread:settled", "Wake up"),
      create("thread:kept"),
      patchThread("thread:kept", () => ({ settledOverride: "active" }), "thread.unsettled"),
      send("thread:kept", "Still active"),
      create("thread:snoozed"),
      patchThread(
        "thread:snoozed",
        (context) => ({ snoozedUntil: "2026-07-01T00:00:00.000Z", snoozedAt: context.now }),
        "thread.snoozed",
      ),
      send("thread:snoozed", "Scheduled, stays snoozed", { scheduledTaskId: "task:nightly" }),
      create("thread:snoozed-2"),
      patchThread(
        "thread:snoozed-2",
        (context) => ({ snoozedUntil: "2026-07-01T00:00:00.000Z", snoozedAt: context.now }),
        "thread.snoozed",
      ),
      send("thread:snoozed-2", "A person, ends the snooze"),
      create("thread:visited"),
      patchThread("thread:visited", (context) => ({ lastVisitedAt: context.now })),
      send("thread:visited", "/compact", { titleSeed: "compact" }),
      send("thread:visited", "Real prompt after compaction", {}, queue),
    ],
  },
  {
    name: "closed-threads",
    steps: [
      create("thread:archived"),
      patchThread("thread:archived", (context) => ({ archivedAt: context.now }), "thread.archived"),
      send("thread:archived", "Into the archive"),
      create("thread:moved"),
      patchThread("thread:moved", () => ({
        handoff: {
          state: "departed",
          handoffId: "handoff:ocmp",
          environmentId: "environment:other",
          label: "Laptop",
          threadId: "thread:elsewhere",
        },
      })),
      send("thread:moved", "Too late"),
      create("thread:child"),
      patchThread("thread:child", () => ({
        creationSource: "provider",
        lineage: {
          parentThreadId: "thread:moved",
          relationshipToParent: "subagent",
          rootThreadId: "thread:moved",
        },
      })),
      send("thread:child", "To a provider subagent"),
    ],
  },
  {
    name: "stream-and-complete",
    steps: [
      create("thread:stream"),
      send("thread:stream", "Do the work", { titleSeed: "Do the work" }),
      ...streamingSteps("thread:stream"),
      // Ending the turn cancels the approval nobody answered.
      provider("thread:stream", (_, ids) => ({
        type: "turn.terminal",
        providerThreadId: ids.providerThreadId,
        providerTurnId: TURN,
        runOrdinal: 1,
        status: "completed",
        failure: null,
        threadDisposition: "reusable",
      })),
      provider("thread:stream", (context, ids) => ({
        type: "provider_turn.updated",
        providerTurn: providerTurn(context, ids, "completed"),
      })),
    ],
  },
  {
    name: "stream-and-fail",
    steps: [
      create("thread:fail"),
      send("thread:fail", "Try it"),
      ...streamingSteps("thread:fail"),
      provider("thread:fail", (_, ids) => ({
        type: "turn.terminal",
        providerThreadId: ids.providerThreadId,
        providerTurnId: TURN,
        runOrdinal: 1,
        status: "failed",
        failureItemOrdinal: 9,
        failure: {
          class: "provider_error",
          message: "The provider broke",
          code: "boom",
          retryable: false,
        },
        threadDisposition: "broken",
      })),
    ],
  },
  {
    name: "native-subagent",
    steps: [
      create("thread:parent"),
      send("thread:parent", "Delegate"),
      provider("thread:parent", (context) => ({
        type: "app_thread.created",
        appThread: {
          ...threadRow(context, "thread:parent"),
          id: "thread:subagent:child",
          title: "Child",
          creationSource: "provider",
          createdBy: "agent",
          lineage: {
            parentThreadId: "thread:parent",
            relationshipToParent: "subagent",
            rootThreadId: "thread:parent",
          },
        },
      })),
      provider("thread:parent", (context, ids) => ({
        type: "subagent.updated",
        subagent: {
          id: "node:provider:codex:native-item:sub",
          threadId: "thread:parent",
          runId: ids.runId,
          parentNodeId: ids.rootNodeId,
          origin: "provider_native",
          createdBy: "agent",
          driver: "codex",
          providerInstanceId: "codex",
          providerThreadId: null,
          childThreadId: "thread:subagent:child",
          nativeTaskRef: null,
          prompt: "Look around",
          title: "Scout",
          model: "gpt-child",
          status: "running",
          result: null,
          startedAt: context.now,
          completedAt: null,
          updatedAt: context.now,
        },
      })),
      patchThread(
        "thread:subagent:child",
        () => ({ settledOverride: "settled", settledAt: "2026-06-01T11:00:00.000Z" }),
        "thread.settled",
      ),
      provider("thread:parent", (context, ids) => ({
        type: "subagent.updated",
        subagent: {
          id: "node:provider:codex:native-item:sub",
          threadId: "thread:parent",
          runId: ids.runId,
          parentNodeId: ids.rootNodeId,
          origin: "provider_native",
          createdBy: "agent",
          driver: "codex",
          providerInstanceId: "codex",
          providerThreadId: null,
          childThreadId: "thread:subagent:child",
          nativeTaskRef: null,
          prompt: "Look around",
          title: "Scout",
          model: "gpt-child",
          status: "running",
          progress: "Again",
          result: null,
          startedAt: context.now,
          completedAt: null,
          updatedAt: context.now,
        },
      })),
      provider("thread:parent", () => ({
        type: "thread_model_selection.updated",
        threadId: "thread:parent",
        instanceId: "codex",
        modelChange: { from: "gpt-fixture", to: "gpt-fallback" },
        changes: [],
      })),
    ],
  },
  {
    name: "thread-groups",
    threadGroups: true,
    steps: (() => {
      const icon = { kind: "monogram", text: "Ab", color: "blue" };
      const alpha = { id: "group-a", name: "Alpha" };
      const set = (group: unknown, expectedGroup?: unknown) =>
        command("thread.group.set", "thread:grouped", {
          group,
          ...(expectedGroup === undefined ? {} : { expectedGroup }),
        });
      return [
        create("thread:grouped"),
        set({ ...alpha, icon }),
        // Nothing changes.
        set({ ...alpha, icon }),
        set(alpha, { id: "group-b", name: "Beta" }),
        set(alpha, null),
        set({ ...alpha, icon: { kind: "monogram", text: "abc", color: "blue" } }),
        set({ ...alpha, icon: { kind: "monogram", text: "Ab", color: "red" } }, alpha),
        set(null, alpha),
        set(null, null),
        set(null),
      ];
    })(),
  },
  {
    name: "thread-state",
    steps: [
      create("thread:state", { worktreePath: "/tmp/ocmp-worktree" }),
      command("thread.pin", "thread:state"),
      command("thread.pin", "thread:state"),
      command("thread.pin.reorder", "thread:state", { orderKey: "a1" }),
      command("thread.unpin", "thread:state"),
      command("thread.pin.reorder", "thread:state", { orderKey: "a2" }),
      command("thread.active.reorder", "thread:state", { orderKey: "b1" }),
      command("thread.tag.set", "thread:state", { tag: "blue", tagged: true }),
      command("thread.tag.set", "thread:state", { tag: "blue", tagged: true }),
      command("thread.tag.set", "thread:state", { tag: "blue", tagged: false }),
      command("thread.group.set", "thread:state", { group: null }),
      command("thread.tool-overrides.set", "thread:state", { toolOverrides: {} }),
      command("thread.visit", "thread:state", {
        visitedAt: "2026-06-01T12:00:30.000Z",
        opened: true,
        searchQuery: "Deploy  Script",
      }),
      command("thread.visit", "thread:state", { visitedAt: "2026-06-01T11:00:00.000Z" }),
      command("thread.visit", "thread:state", { visitedAt: "not a date" }),
      command("thread.mark-unread", "thread:state"),
      command("thread.settle", "thread:state"),
      command("thread.settle", "thread:state"),
      command("thread.unsettle", "thread:state", { reason: "user" }),
      command("thread.snooze", "thread:state", { snoozedUntil: "2026-07-01T00:00:00.000Z" }),
      command("thread.snooze", "thread:state", { snoozedUntil: "2020-01-01T00:00:00.000Z" }),
      command("thread.unsnooze", "thread:state", { reason: "user" }),
      command("thread.auto-settle.set", "thread:state", { enabled: false }),
      command("thread.auto-settle.set", "thread:state", { enabled: true }),
      command("thread.runtime-mode.set", "thread:state", { runtimeMode: "approval-required" }),
      command("thread.interaction-mode.set", "thread:state", { interactionMode: "plan" }),
      command("thread.metadata.update", "thread:state", { title: "Renamed by hand" }),
      command("thread.metadata.update", "thread:state", { branch: "feature/y" }),
      command("thread.metadata.update", "thread:state", {
        branch: "feature/z",
        expectedBranch: "main",
      }),
      command("thread.archive", "thread:state"),
      command("thread.pin", "thread:state"),
      command("thread.archive", "thread:state"),
      command("thread.unarchive", "thread:state"),
      command("thread.unarchive", "thread:state"),
      command("thread.settle", "thread:missing"),
    ],
  },
  {
    name: "busy-thread-state",
    steps: [
      create("thread:busy"),
      send("thread:busy", "Keep working"),
      command("thread.settle", "thread:busy"),
      command("thread.snooze", "thread:busy", { snoozedUntil: "2026-07-01T00:00:00.000Z" }),
      command("thread.archive", "thread:busy"),
      command("thread.unarchive", "thread:busy"),
      command("thread.runtime-mode.set", "thread:busy", { runtimeMode: "approval-required" }),
      command("thread.tool-overrides.set", "thread:busy", { toolOverrides: {} }),
      command("thread.mark-unread", "thread:busy"),
    ],
  },
  {
    // Settling would end what the session still runs, so it is refused.
    name: "settle-background-work",
    steps: [
      create("thread:runs"),
      send("thread:runs", "Work"),
      finishRun("thread:runs"),
      backgroundTasks("thread:runs", [{ taskId: "job", kind: "background_task" }]),
      command("thread.settle", "thread:runs"),
      backgroundTasks("thread:runs", [{ taskId: "wait", kind: "command", awaited: true }]),
      command("thread.settle", "thread:runs"),
      backgroundTasks("thread:runs", []),
      toolItem("thread:runs", "scout", "running", nativeAgent),
      command("thread.settle", "thread:runs"),
      toolItem("thread:runs", "scout", "completed", nativeAgent),
      // A command nobody waits on does not hold.
      toolItem("thread:runs", "serve", "running", { type: "command_execution", input: "serve" }),
      backgroundTasks("thread:runs", [{ taskId: "watch", kind: "monitor" }]),
      command("thread.settle", "thread:runs"),
    ],
  },
  {
    // Settling ends the open question and the messages Ocean queued itself.
    name: "settle-ends-waiting",
    steps: [
      create("thread:waits"),
      send("thread:waits", "Work"),
      delegatedTask(
        "thread:waits",
        "completed",
        () => ({ completionDelivery: pendingDelivery, result: "Found it" }),
        "node:task:one",
      ),
      send("thread:waits", "Results are in", { createdBy: "system" }, queue),
      asWake("thread:waits", 2, ["node:task:one"]),
      owedWake("thread:waits", ["node:task:one"]),
      send("thread:waits", "From an agent", { createdBy: "agent", creationSource: "mcp" }, queue),
      send("thread:waits", "From a person", {}, queue),
      openQuestion("thread:waits"),
      finishRun("thread:waits"),
      command("thread.settle", "thread:waits"),
      queued("thread:waits", "queued-run.cancel", 4),
      command("thread.settle", "thread:waits"),
    ],
  },
  {
    // Stop on a thread that watches a pull request also ends the watch.
    name: "stop-watching",
    steps: [
      create("thread:watching"),
      send("thread:watching", "Work"),
      send("thread:watching", "Queued one", {}, queue),
      watchPull("thread:watching", 7, true, { link: { url: pullUrl(7), source: "agent" } }),
      command("thread.stop", "thread:watching"),
      watchPull("thread:watching", 7, true),
      command("thread.stop", "thread:watching"),
    ],
  },
  {
    // Stop reaches what the session still runs after its turn.
    name: "stop-background-work",
    steps: [
      create("thread:behind"),
      send("thread:behind", "Work"),
      finishRun("thread:behind"),
      backgroundTasks("thread:behind", [{ taskId: "serve", kind: "command" }]),
      toolItem("thread:behind", "serve", "running", { type: "command_execution", input: "serve" }),
      command("thread.stop", "thread:behind"),
      command("thread.stop", "thread:behind"),
    ],
  },
  {
    // A limit's recovery is armed for the run it stopped, and its resume goes
    // ahead only while that choice still stands and the reset has passed.
    name: "limit-resume",
    steps: (() => {
      const RESET = "2026-06-01T12:01:00.000Z";
      const thread = "thread:limit";
      const runId = (context: ScriptContext) => running(context, thread).runId;
      const arm = (commandId: string, recovery: (context: ScriptContext) => Row | null): Step => ({
        command: (context) => ({
          type: "thread.metadata.update",
          commandId,
          threadId: thread,
          limitRecovery: recovery(context),
        }),
      });
      const resume = (commandId: string, requestId: string, advanceMs?: number): Step => ({
        ...(advanceMs === undefined ? {} : { advanceMs }),
        command: () => ({
          type: "message.dispatch",
          commandId,
          threadId: thread,
          messageId: `message:${commandId}`,
          usageLimitContinuationOfRunId: runIdOf(thread, 1),
          usageLimitRecoveryRequestId: requestId,
          text: "Continue where you left off.",
          attachments: [],
          dispatchMode: { type: "start_immediately" },
          createdBy: "agent",
          creationSource: "server",
        }),
      });
      const choice = (extra: Row) => (context: ScriptContext) => ({
        runId: runId(context),
        resetAt: RESET,
        ...extra,
      });
      return [
        create(thread),
        send(thread, "Try it"),
        ...streamingSteps(thread),
        provider(thread, (_, ids) => ({
          type: "turn.terminal",
          providerThreadId: ids.providerThreadId,
          providerTurnId: TURN,
          runOrdinal: 1,
          status: "failed",
          failureItemOrdinal: 9,
          failure: {
            class: "usage_limit",
            message: "Limit reached",
            code: null,
            retryable: false,
            resetAt: RESET,
          },
          threadDisposition: "reusable",
        })),
        patchRuns(
          thread,
          () => true,
          (context) => ({ status: "failed", completedAt: context.now }),
        ),
        arm("cmd:limit:other", choice({ resetAt: "2026-06-01T12:02:00.000Z" })),
        arm("cmd:limit:arm", choice({ autoResume: true, snooze: true })),
        // A later update keeps what it does not name.
        arm("cmd:limit:again", choice({})),
        resume("limit-resume:stale", "cmd:limit:arm"),
        resume("limit-resume:early", "cmd:limit:again"),
        arm("cmd:limit:off", () => null),
        arm("cmd:limit:rearm", choice({ autoResume: true })),
        resume("limit-resume:due", "cmd:limit:rearm", 90_000),
      ];
    })(),
  },
  {
    // Stop keeps a limited run's reset for later, and drops a notice the provider buffered.
    name: "stop-limited",
    steps: [
      create("thread:limited"),
      send("thread:limited", "Try it"),
      ...streamingSteps("thread:limited"),
      provider("thread:limited", (_, ids) => ({
        type: "turn.terminal",
        providerThreadId: ids.providerThreadId,
        providerTurnId: TURN,
        runOrdinal: 1,
        status: "failed",
        failureItemOrdinal: 9,
        failure: {
          class: "usage_limit",
          message: "Limit reached",
          code: null,
          retryable: false,
          resetAt: "2026-06-01T15:00:00.000Z",
        },
        threadDisposition: "reusable",
      })),
      send(
        "thread:limited",
        "Background work finished.",
        {
          createdBy: "agent",
          creationSource: "provider",
          notification: {
            source: { kind: "background_task" },
            outcome: "updated",
            summary: "Background activity updated",
          },
        },
        queue,
      ),
      command("thread.stop", "thread:limited"),
    ],
  },
  {
    // A Stop with only background work left ends the subagent, its thread and theirs.
    name: "stop-native-subagent",
    steps: [
      create("thread:boss"),
      create("thread:hand"),
      create("thread:helper"),
      send("thread:boss", "Work"),
      spawnedAgent("thread:boss", "thread:hand", "outer"),
      childWork("thread:boss", "thread:hand"),
      // One the subagent started, recorded on its own thread with no run.
      spawnedAgent("thread:hand", "thread:helper", "inner", {}, true, "thread:boss"),
      {
        write: (context) => {
          const ids = running(context, "thread:boss");
          const turn = providerTurn(context, ids, "completed");
          const meta = { runId: ids.runId };
          return {
            events: [
              event(context, "boss-turn", "provider-turn.updated", "thread:boss", turn, meta),
            ],
          };
        },
      },
      finishRun("thread:boss"),
      command("thread.stop", "thread:boss"),
      {
        command: (context) => ({
          type: "thread.background-work.settle",
          commandId: "cmd:boss:settled",
          threadId: "thread:boss",
          providerThreadId: running(context, "thread:boss").providerThreadId,
          providerTurnId: TURN,
        }),
      },
      // An active record whose row is gone lost its end.
      create("thread:lost"),
      create("thread:orphan"),
      send("thread:lost", "Work"),
      spawnedAgent("thread:lost", "thread:orphan", "lost", {}, false),
      childWork("thread:lost", "thread:orphan"),
      finishRun("thread:lost"),
      command("thread.stop", "thread:lost"),
    ],
  },
  {
    // Claude's own events may not reach everything: the settle ends what is left.
    name: "stopped-subagent",
    steps: (() => {
      const stopped = (name: string, stoppedAt: string, status = "completed") =>
        command("thread.background-work.settle", "thread:lead", {
          providerThreadId: "provider-thread:gone",
          providerTurnId: TURN,
          subagent: {
            id: `node:provider:codex:native-item:${name}`,
            stoppedAt,
            outcome: { status, completedAt: "2026-06-01T12:30:00.000Z", result: "Found it" },
          },
        });
      return [
        create("thread:lead"),
        create("thread:kid"),
        send("thread:lead", "Work"),
        spawnedAgent("thread:lead", "thread:kid", "scout"),
        childWork("thread:lead", "thread:kid"),
        // Asked before the task started: a resumed task is left alone.
        stopped("scout", "2026-06-01T11:00:00.000Z"),
        stopped("nobody", "2026-06-02T00:00:00.000Z"),
        stopped("scout", "2026-06-02T00:00:00.000Z"),
        stopped("scout", "2026-06-02T00:00:00.000Z"),
        spawnedAgent("thread:lead", "thread:kid", "ours", { origin: "app_owned" }),
        stopped("ours", "2026-06-02T00:00:00.000Z", "cancelled"),
      ];
    })(),
  },
  {
    // Moving a chat into a worktree mid-turn queues what comes next with the move.
    name: "worktree-handoff",
    steps: (() => {
      const working = (threadId: string): Step[] => [
        create(threadId),
        send(threadId, "Work"),
        codexSession(threadId),
        beginRun(threadId),
        codexTurn(threadId),
      ];
      const move = (threadId: string, messageId: string, continuation: Record<string, unknown>) =>
        command("thread.metadata.update", threadId, {
          branch: "topic",
          worktreePath: OTHER_PROJECT_ROOT,
          expectedWorktreePath: null,
          continuation: { messageId, ...continuation },
        });
      return [
        ...working("thread:resume"),
        move("thread:resume", "message:ocmp:took", { resumeRunId: "run:other" }),
        move("thread:resume", "message:ocmp:resume", {
          resumeRunId: runIdOf("thread:resume", 1),
        }),
        ...working("thread:prompt"),
        move("thread:prompt", "message:ocmp:prompt", { text: "Continue in the new folder." }),
        create("thread:idle"),
        move("thread:idle", "message:ocmp:idle", { resumeRunId: runIdOf("thread:idle", 1) }),
      ];
    })(),
  },
  {
    // News a goal turn waits on joins it instead of queueing behind it.
    name: "goal-notices",
    steps: (() => {
      const activeGoal: Step = {
        write: (context) => ({
          events: payloads(context, "provider_threads", "thread:goal").map((providerThread) =>
            event(context, "goal", "provider-thread.updated", "thread:goal", {
              ...providerThread,
              goal: { objective: "Ship it", status: "active" },
              updatedAt: context.now,
            }),
          ),
        }),
      };
      const wake = {
        kind: "monitor",
        pullRequest: {
          host: "github.com",
          repository: "acme/tool",
          number: 1,
          watchStartedAt: "2026-06-01T11:00:00.000Z",
          headSha: null,
        },
      };
      const news = (source: Record<string, unknown>, summary: string) =>
        send(
          "thread:goal",
          summary,
          {
            createdBy: "agent",
            creationSource: "server",
            notification: { source, outcome: "completed", summary },
          },
          queue,
        );
      return [
        create("thread:goal"),
        send("thread:goal", "Work"),
        codexSession("thread:goal"),
        beginRun("thread:goal"),
        codexTurn("thread:goal"),
        news(wake, "Checks passed"),
        activeGoal,
        news(wake, "Review came in"),
        news({ kind: "monitor" }, "Something changed"),
      ];
    })(),
  },
  {
    // Deleting a thread frees what its tools stored, once no fork shows it.
    name: "delete-rendered",
    steps: (() => {
      const id = (digit: string, kind: string, thread = "thread-pages") =>
        `${thread}-${digit.repeat(8)}-1111-2222-3333-444444444444-${kind}`;
      const tool = (ordinal: number, toolName: string, output: unknown) =>
        provider("thread:pages", (context, ids) => ({
          type: "turn_item.updated",
          turnItem: item(context, "thread:pages", ids, `tool${ordinal}`, ordinal, "completed", {
            type: "dynamic_tool",
            toolName,
            input: {},
            output,
          }),
        }));
      const page = (attachmentId: string) => ({
        htmlRender: { attachmentId, title: "A page", height: 120 },
      });
      return [
        create("thread:pages"),
        send("thread:pages", "Show me"),
        ...streamingSteps("thread:pages"),
        tool(20, "ocean.html_render", page(id("a", "html"))),
        tool(21, "mcp__ocean__html_render", {
          content: [{ type: "text", text: JSON.stringify(page(id("b", "html"))) }],
        }),
        tool(22, "execute", page(id("c", "html"))),
        tool(23, "ocean.html_render", page(id("d", "html", "thread-other"))),
        tool(24, "html_render", { isError: true, structuredContent: page(id("e", "html")) }),
        tool(25, "shop.cart", {
          oceanMcpApp: {
            attachmentId: id("f", "json"),
            server: "shop",
            tool: "cart",
            resourceUri: "ui://shop/cart",
          },
        }),
        tool(26, "ocean.preview_recording_stop", {
          structuredContent: { id: id("9", "webm") },
        }),
        finishRun("thread:pages"),
        fork("thread:pages", "thread:kept", { type: "latest_stable" }),
        command("thread.delete", "thread:pages"),
        command("thread.delete", "thread:kept"),
      ];
    })(),
  },
  {
    // A long diff is cut short, and of the image bytes only those served are kept.
    name: "stored-tool-output",
    steps: (() => {
      const png = "A".repeat(100);
      const reported = (name: string, ordinal: number, fields: Row) =>
        provider("thread:output", (context, ids) => ({
          type: "turn_item.updated",
          turnItem: item(context, "thread:output", ids, name, ordinal, "completed", fields),
        }));
      const tool = (output: unknown, extra: Row = {}) => ({
        type: "dynamic_tool",
        toolName: "shot",
        input: {},
        output,
        ...extra,
      });
      return [
        create("thread:output"),
        send("thread:output", "Work"),
        ...streamingSteps("thread:output"),
        reported("edit", 20, {
          type: "file_change",
          fileName: "a.txt",
          diffStr: "é".repeat(20_000),
          oldStr: "short",
          newStr: "n".repeat(40_000),
        }),
        reported(
          "shot",
          21,
          tool({
            content: [
              { type: "image", mimeType: "image/png", data: png },
              { type: "image", source: { type: "base64", media_type: "image/svg+xml", data: png } },
              { type: "resource", mimeType: "image/png", blob: png },
              { type: "text", text: "made up" },
            ],
          }),
        ),
        reported(
          "view",
          22,
          tool(
            {
              content: [{ type: "image", mimeType: "image/png", data: png }],
              url: `data:image/png;base64,${png}`,
            },
            { viewedImagePath: "shot.png" },
          ),
        ),
      ];
    })(),
  },
  {
    // Ocean's own `/compact` of an idle Claude thread, and one that arrives after
    // the thread was settled, which is dropped.
    name: "idle-compaction",
    steps: (() => {
      const idle = {
        createdBy: "agent",
        creationSource: "server",
        idleCompaction: "beforeCacheExpires",
      };
      return [
        create("thread:idle", { modelSelection: CLAUDE, worktreePath: "/tmp/ocmp-worktree" }),
        send("thread:idle", "Fix the bug", { modelSelection: CLAUDE }),
        finishRun("thread:idle"),
        {
          write: (context: ScriptContext) => {
            const ids = running(context, "thread:idle");
            return {
              events: [
                event(context, "used", "provider-turn.updated", "thread:idle", {
                  id: "provider-turn:idle",
                  providerThreadId: ids.providerThreadId,
                  nodeId: ids.rootNodeId,
                  runAttemptId: ids.attemptId,
                  nativeTurnRef: { driver: "claudeAgent", nativeId: "turn-1", strength: "strong" },
                  ordinal: 1,
                  status: "completed",
                  startedAt: context.now,
                  completedAt: context.now,
                  tokenUsage: {
                    usedTokens: 250_000,
                    updatedAt: context.now,
                    promptCacheExpiresAt: "2026-06-01T12:05:00.000Z",
                  },
                }),
              ],
            };
          },
        },
        send("thread:idle", "/compact", idle),
        patchThread(
          "thread:idle",
          (context) => ({ settledOverride: "settled", settledAt: context.now }),
          "thread.settled",
        ),
        send("thread:idle", "/compact", idle),
      ];
    })(),
  },
  {
    name: "queue-editing",
    steps: [
      create("thread:q"),
      send("thread:q", "Work"),
      send("thread:q", "One", {}, queue),
      send("thread:q", "Two", {}, queue),
      send(
        "thread:q",
        "Three, with a file",
        { attachments: [attachment("a"), attachment("b")] },
        queue,
      ),
      queued("thread:q", "queued-run.reorder", 4, () => ({ beforeRunId: runIdOf("thread:q", 2) })),
      queued("thread:q", "queued-run.reorder", 4, () => ({ beforeRunId: runIdOf("thread:q", 2) })),
      queued("thread:q", "queued-run.reorder", 2, () => ({ beforeRunId: null })),
      queued("thread:q", "queued-run.reorder", 3, () => ({ beforeRunId: "run:none" })),
      queued("thread:q", "queued-run.reorder", 1, () => ({ beforeRunId: null })),
      queued("thread:q", "queued-run.edit", 4, () => ({
        text: "Three, one file",
        attachments: [attachment("b")],
      })),
      queued("thread:q", "queued-run.edit", 3, () => ({ text: "   " })),
      queued("thread:q", "queued-run.edit", 3, () => ({
        text: "Two, on another model",
        modelSelection: { instanceId: "codex", model: "gpt-other" },
      })),
      queued("thread:q", "queued-run.edit", 2, () => ({ text: "One, edited" })),
      queued("thread:q", "queued-run.cancel", 2),
      queued("thread:q", "queued-run.cancel", 2),
      queued("thread:q", "queued-run.cancel", 1),
      queued("thread:q", "queued-run.reorder", 3, () => ({ beforeRunId: null })),
    ],
  },
  {
    name: "approvals-and-questions",
    steps: [
      create("thread:ask"),
      send("thread:ask", "Work"),
      ...streamingSteps("thread:ask"),
      // Bind the session to the thread, as the turn's start would.
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:none",
        decision: "accept",
      }),
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:ocmp:1",
        decision: "decline",
        feedback: "Not that folder",
      }),
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:ocmp:1",
        decision: "accept",
      }),
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:ocmp:1",
        decision: "accept",
      }),
      provider("thread:ask", (context, ids) => ({
        type: "node.updated",
        node: node(context, "thread:ask", ids, "question", "user_input_request", "waiting", {
          runtimeRequestId: "runtime-request:ocmp:2",
        }),
      })),
      provider("thread:ask", (context) => ({
        type: "runtime_request.updated",
        runtimeRequest: {
          id: "runtime-request:ocmp:2",
          nodeId: "node:provider:codex:native-item:question",
          providerTurnId: TURN,
          nativeRequestRef: ref("request-2"),
          kind: "user_input",
          status: "pending",
          responseCapability: { type: "live", providerSessionId: SESSION },
          createdAt: context.now,
          resolvedAt: null,
        },
      })),
      provider("thread:ask", (context, ids) => ({
        type: "turn_item.updated",
        turnItem: item(context, "thread:ask", ids, "question", 8, "waiting", {
          type: "user_input_request",
          requestId: "runtime-request:ocmp:2",
          questions: [
            {
              id: "color",
              header: "Color",
              question: "Which color?",
              options: [{ label: "Red", description: "Warm", value: "r" }],
            },
          ],
        }),
      })),
      patchThread(
        "thread:ask",
        (context) => ({ snoozedUntil: "2026-07-01T00:00:00.000Z", snoozedAt: context.now }),
        "thread.snoozed",
      ),
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:ocmp:2",
        answers: { shade: "r" },
      }),
      command("runtime-request.respond", "thread:ask", {
        requestId: "runtime-request:ocmp:2",
        answers: { color: { answers: ["r"] } },
        createdBy: "user",
        creationSource: "web",
      }),
      command("runtime-request.respond", "thread:missing", {
        requestId: "runtime-request:ocmp:2",
        decision: "accept",
      }),
      // An answer that never reached the agent is said in the chat.
      command("runtime-request.delivery.fail", "thread:ask", {
        requestId: "runtime-request:ocmp:1",
      }),
      command("runtime-request.delivery.fail", "thread:ask", {
        requestId: "runtime-request:none",
      }),
    ],
  },
  {
    name: "queue-resume",
    // The queue is held whenever a run ends, so Node's background reaction, which
    // runs on the wall clock, finds nothing to start.
    steps: [
      create("thread:resume"),
      send("thread:resume", "First"),
      send("thread:resume", "Held one", {}, queue),
      send(
        "thread:resume",
        "Held two",
        { modelSelection: { instanceId: "codex", model: "gpt-other" } },
        queue,
      ),
      send("thread:resume", "Held three", { createdBy: "agent", creationSource: "mcp" }, queue),
      holdQueue("thread:resume"),
      // Releases the queue; nothing starts while the first run is live.
      command("queue.resume", "thread:resume"),
      holdQueue("thread:resume"),
      finishRun("thread:resume"),
      queued("thread:resume", "queued-run.start", 3),
      queued("thread:resume", "queued-run.start", 3),
      holdQueue("thread:resume"),
      finishRun("thread:resume"),
      command("queue.resume", "thread:resume"),
      command("queue.resume", "thread:resume"),
      holdQueue("thread:resume"),
      finishRun("thread:resume"),
      command("queue.resume", "thread:resume"),
      finishRun("thread:resume"),
      command("queue.resume", "thread:resume"),
    ],
  },
  {
    name: "managed-ceiling",
    maxRuntimeMode: "auto-accept-edits",
    steps: [
      // Above the ceiling: cannot be created, switched to, or run.
      create("thread:high"),
      create("thread:low", { runtimeMode: "approval-required" }),
      send("thread:low", "Fine"),
      command("thread.runtime-mode.set", "thread:low", { runtimeMode: "full-access" }),
      command("thread.pin", "thread:low"),
      // A thread stored above the ceiling: a user can still lower it.
      patchThread("thread:low", () => ({ runtimeMode: "full-access" })),
      send("thread:low", "Too high", {}, queue),
      send("thread:low", "Too high again", { commandId: "cmd:send:retried" }, queue),
      command("thread.pin", "thread:low"),
      command("thread.runtime-mode.set", "thread:low", { runtimeMode: "auto-accept-edits" }),
      send("thread:low", "Fine again", { commandId: "cmd:send:retried" }, queue),
      create("thread:initial-high", {
        initialMessage: { messageId: "message:ocmp:high", text: "Go", attachments: [] },
      }),
    ],
  },
  {
    name: "managed-ceiling-queue",
    maxRuntimeMode: "auto-accept-edits",
    steps: [
      create("thread:q", { runtimeMode: "approval-required" }),
      send("thread:q", "First"),
      send("thread:q", "Waiting", {}, queue),
      holdQueue("thread:q"),
      finishRun("thread:q"),
      patchThread("thread:q", () => ({ runtimeMode: "full-access" })),
      // Releasing the queue works; starting it waits for a lower mode.
      command("queue.resume", "thread:q"),
      command("thread.runtime-mode.set", "thread:q", { runtimeMode: "approval-required" }),
    ],
  },
  {
    name: "caller-limit",
    steps: [
      create("thread:high"),
      create("thread:plan", { runtimeMode: "approval-required", interactionMode: "plan" }),
      create("thread:build", { runtimeMode: "approval-required" }),
      ...[
        ["thread:high", "Refused by runtime mode"],
        ["thread:plan", "Allowed in plan mode"],
        ["thread:build", "Refused by interaction mode"],
      ].map(([threadId, text]) =>
        limited(send(threadId!, text!), {
          runtimeMode: "approval-required",
          interactionMode: "plan",
        }),
      ),
      limited(command("thread.pin", "thread:high"), {
        runtimeMode: "approval-required",
        interactionMode: "default",
      }),
      command("thread.pin", "thread:high"),
    ],
  },
  {
    name: "caller-limit-answer",
    steps: [
      create("thread:ask", { runtimeMode: "approval-required" }),
      send("thread:ask", "Work"),
      ...streamingSteps("thread:ask"),
      // The turn started with no modes recorded, so it counts as full access.
      limited(
        command("runtime-request.respond", "thread:ask", {
          requestId: "runtime-request:ocmp:1",
          decision: "accept",
        }),
        { runtimeMode: "approval-required", interactionMode: "default" },
      ),
      limited(
        command("runtime-request.respond", "thread:ask", {
          requestId: "runtime-request:ocmp:1",
          decision: "accept",
        }),
        { runtimeMode: "full-access", interactionMode: "default" },
      ),
    ],
  },
  {
    name: "disabled-provider",
    disabledForProject: ["claudeAgent"],
    steps: [
      create("thread:off", { modelSelection: CLAUDE }),
      send("thread:off", "First"),
      send("thread:off", "Queued on the disabled provider", {}, queue),
      holdQueue("thread:off"),
      finishRun("thread:off"),
      queued("thread:off", "queued-run.start", 2),
      // Resuming releases the queue, then holds it again.
      command("queue.resume", "thread:off"),
    ],
  },
  {
    name: "stop-before-start",
    steps: [
      create("thread:stop"),
      send("thread:stop", "Work"),
      send("thread:stop", "Queued one", {}, queue),
      send("thread:stop", "Queued two", {}, queue),
      command("run.interrupt", "thread:stop", { runId: "run:none" }),
      // Stop from the composer also holds the queue.
      command("run.interrupt", "thread:stop", {
        runId: runIdOf("thread:stop", 1),
        holdQueue: true,
      }),
      command("run.interrupt", "thread:stop", { runId: runIdOf("thread:stop", 1) }),
      command("run.interrupt", "thread:stop", {
        runId: runIdOf("thread:stop", 1),
        allowAlreadySettled: true,
      }),
      command("queue.resume", "thread:stop"),
      command("run.interrupt", "thread:stop", {
        runId: runIdOf("thread:stop", 2),
        reason: "Changed my mind",
        holdQueue: true,
      }),
      command("run.interrupt", "thread:stop", { runId: runIdOf("thread:stop", 3) }),
    ],
  },
  {
    name: "delete-subagent-parent",
    steps: [
      create("thread:parent"),
      send("thread:parent", "Delegate"),
      provider("thread:parent", (context) => ({
        type: "app_thread.created",
        appThread: {
          ...threadRow(context, "thread:parent"),
          id: "thread:subagent:child",
          title: "Child",
          creationSource: "provider",
          createdBy: "agent",
          lineage: {
            parentThreadId: "thread:parent",
            relationshipToParent: "subagent",
            rootThreadId: "thread:parent",
          },
        },
      })),
      provider("thread:parent", (context, ids) => ({
        type: "subagent.updated",
        subagent: {
          id: "node:provider:codex:native-item:sub",
          threadId: "thread:parent",
          runId: ids.runId,
          parentNodeId: ids.rootNodeId,
          origin: "provider_native",
          createdBy: "agent",
          driver: "codex",
          providerInstanceId: "codex",
          providerThreadId: null,
          childThreadId: "thread:subagent:child",
          nativeTaskRef: null,
          prompt: "Look around",
          title: "Scout",
          model: "gpt-child",
          status: "running",
          result: null,
          startedAt: context.now,
          completedAt: null,
          updatedAt: context.now,
        },
      })),
      patchThread(
        "thread:subagent:child",
        () => ({ settledOverride: "settled", settledAt: "2026-06-01T11:00:00.000Z" }),
        "thread.settled",
      ),
      provider("thread:parent", (context, ids) => ({
        type: "subagent.updated",
        subagent: {
          id: "node:provider:codex:native-item:sub",
          threadId: "thread:parent",
          runId: ids.runId,
          parentNodeId: ids.rootNodeId,
          origin: "provider_native",
          createdBy: "agent",
          driver: "codex",
          providerInstanceId: "codex",
          providerThreadId: null,
          childThreadId: "thread:subagent:child",
          nativeTaskRef: null,
          prompt: "Look around",
          title: "Scout",
          model: "gpt-child",
          status: "running",
          progress: "Again",
          result: null,
          startedAt: context.now,
          completedAt: null,
          updatedAt: context.now,
        },
      })),
      provider("thread:parent", () => ({
        type: "thread_model_selection.updated",
        threadId: "thread:parent",
        instanceId: "codex",
        modelChange: { from: "gpt-fixture", to: "gpt-fallback" },
        changes: [],
      })),
      command("thread.delete", "thread:parent"),
    ],
  },
  {
    name: "fork",
    steps: [
      create("thread:trunk", { worktreePath: "/tmp/ocmp-worktree", branch: "topic" }),
      command("thread.tag.set", "thread:trunk", { tag: "keep", tagged: true }),
      command("thread.pin", "thread:trunk"),
      fork("thread:trunk", "thread:early", { type: "latest_stable" }),
      send("thread:trunk", "Work"),
      fork("thread:trunk", "thread:busy", { type: "run", runId: runIdOf("thread:trunk", 1) }),
      fork("thread:trunk", "thread:side-early", { type: "latest_stable" }, { sideChat: true }),
      finishRun("thread:trunk"),
      fork("thread:trunk", "thread:whole", { type: "run", runId: runIdOf("thread:trunk", 1) }),
      fork("thread:trunk", "thread:whole", { type: "run", runId: runIdOf("thread:trunk", 1) }),
      fork("thread:trunk", "thread:none", { type: "run", runId: "run:none" }),
      patchRuns(
        "thread:trunk",
        () => true,
        () => ({ checkpointId: "checkpoint:ocmp:1" }),
      ),
      fork(
        "thread:trunk",
        "thread:latest",
        { type: "latest_stable" },
        { title: "Another way", createdBy: "agent", creationSource: "mcp" },
      ),
      fork("thread:trunk", "thread:side", { type: "latest_stable" }, { sideChat: true }),
      fork("thread:side", "thread:side-side", { type: "latest_stable" }, { sideChat: true }),
      fork("thread:whole", "thread:child", { type: "latest_stable" }),
      mergeBack("thread:trunk", "thread:whole", { type: "latest_stable" }),
      mergeBack("thread:whole", "thread:trunk", { type: "latest_stable" }),
      mergeBack("thread:side-early", "thread:trunk", { type: "latest_stable" }),
      fork("thread:missing", "thread:from-nothing", { type: "latest_stable" }),
      command("thread.archive", "thread:trunk"),
      command("thread.unarchive", "thread:trunk"),
      command("thread.delete", "thread:trunk"),
      // A deleted thread's response a live fork still shows can be forked again.
      fork("thread:trunk", "thread:again", { type: "run", runId: runIdOf("thread:trunk", 1) }),
      fork("thread:trunk", "thread:side-again", { type: "latest_stable" }, { sideChat: true }),
      command("thread.delete", "thread:whole"),
      command("thread.delete", "thread:latest"),
      command("thread.delete", "thread:again"),
      fork("thread:trunk", "thread:gone", { type: "run", runId: runIdOf("thread:trunk", 1) }),
    ],
  },
  {
    name: "fork-attachments",
    steps: [
      create("thread:files"),
      send("thread:files", "First", { attachments: [attachment("shared")] }),
      finishRun("thread:files"),
      fork("thread:files", "thread:copy", { type: "run", runId: runIdOf("thread:files", 1) }),
      send("thread:files", "Second", { attachments: [attachment("own")] }),
      // The fork still shows the first response and its file.
      command("thread.delete", "thread:files"),
      command("thread.delete", "thread:copy"),
    ],
  },
  {
    name: "switch-provider",
    steps: [
      create("thread:pick"),
      command("thread.model-selection.set", "thread:pick", {
        modelSelection: { instanceId: "codex", model: "gpt-other" },
      }),
      command("thread.model-selection.set", "thread:pick", { modelSelection: CLAUDE }),
      command("provider.switch", "thread:pick", { modelSelection: CODEX }),
      command("thread.model-selection.set", "thread:pick", {
        modelSelection: { instanceId: "nowhere", model: "none" },
      }),
      send("thread:pick", "Work"),
      command("thread.model-selection.set", "thread:pick", { modelSelection: CLAUDE }),
      command("thread.model-selection.set", "thread:pick", {
        modelSelection: { instanceId: "codex", model: "gpt-other" },
      }),
      ...streamingSteps("thread:pick"),
      command("provider.switch", "thread:pick", { modelSelection: CLAUDE }),
      command("thread.model-selection.set", "thread:pick", {
        modelSelection: { instanceId: "codex", model: "gpt-third" },
      }),
      finishRun("thread:pick"),
      command("thread.model-selection.set", "thread:pick", {
        modelSelection: { instanceId: "codex", model: "gpt-fourth" },
      }),
      command("provider.switch", "thread:pick", { modelSelection: CLAUDE }),
      command("thread.model-selection.set", "thread:pick", { modelSelection: CODEX }),
      command("thread.delete", "thread:pick"),
      command("provider.switch", "thread:pick", { modelSelection: CLAUDE }),
      command("provider.switch", "thread:missing", { modelSelection: CLAUDE }),
    ],
  },
  {
    name: "thread-move",
    steps: [
      create("thread:moving"),
      move("thread:moving", "pending", null),
      send("thread:moving", "Work"),
      move("thread:moving", null, { state: "departing", ...moveTo }),
      move("thread:moving", null, { state: "pending", ...moveTo }),
      move("thread:moving", null, { state: "pending", ...moveTo }),
      finishRun("thread:moving"),
      move("thread:moving", "pending", { state: "departing", ...moveTo }),
      send("thread:moving", "Too late"),
      move("thread:moving", "departing", { state: "departed", ...moveTo, threadId: "thread:far" }),
      send("thread:moving", "Too late again"),
      move("thread:moving", "departed", null),
      move("thread:moving", null, {
        state: "failed",
        ...moveTo,
        lastError: "The other machine is offline.",
      }),
      move("thread:moving", "failed", null),
      command("thread.link-origin.adopt", "thread:moving"),
      patchThread("thread:moving", () => ({
        linkOrigin: { sessionId: "session:ocmp", label: "Laptop" },
      })),
      command("thread.link-origin.adopt", "thread:moving"),
      command("thread.link-origin.adopt", "thread:moving"),
      command("thread.delete", "thread:moving"),
      move("thread:moving", null, { state: "pending", ...moveTo }),
    ],
  },
  {
    name: "workspace-move",
    steps: [
      create("thread:ws"),
      moveWorkspace("thread:ws", { expectedWorktreePath: "/tmp/ocmp-worktree" }),
      moveWorkspace("thread:ws", { expectedProjectId: OTHER_PROJECT_ID }),
      moveWorkspace("thread:ws", { worktreePath: "/tmp/ocmp-nowhere" }),
      moveWorkspace("thread:ws", { projectId: "project:ocmp:none" }),
      // The project's own folder does not exist on this machine.
      moveWorkspace("thread:ws", {}),
      moveWorkspace("thread:ws", { worktreePath: OTHER_PROJECT_ROOT }),
      moveWorkspace("thread:ws", {
        worktreePath: OTHER_PROJECT_ROOT,
        expectedWorktreePath: OTHER_PROJECT_ROOT,
      }),
      moveWorkspace("thread:ws", {
        projectId: OTHER_PROJECT_ID,
        expectedWorktreePath: OTHER_PROJECT_ROOT,
      }),
      move("thread:ws", null, { state: "pending", ...moveTo }),
      moveWorkspace("thread:ws", { expectedProjectId: OTHER_PROJECT_ID }),
      move("thread:ws", "pending", { state: "departing", ...moveTo }),
      moveWorkspace("thread:ws", { expectedProjectId: OTHER_PROJECT_ID }),
      create("thread:archived"),
      command("thread.archive", "thread:archived"),
      moveWorkspace("thread:archived", {}),
      create("thread:working"),
      send("thread:working", "Keep working"),
      moveWorkspace("thread:working", { worktreePath: OTHER_PROJECT_ROOT }),
      finishRun("thread:working", true),
      moveWorkspace("thread:working", { worktreePath: OTHER_PROJECT_ROOT }),
      command("thread.delete", "thread:working"),
      moveWorkspace("thread:working", {}),
    ],
  },
  {
    name: "adopt-folder",
    steps: [
      create("thread:adopt", { worktreePath: OTHER_PROJECT_ROOT, branch: "topic" }),
      adopt("thread:adopt", "project:ocmp:none"),
      adopt("thread:adopt", PROJECT_ID),
      adopt("thread:adopt", OTHER_PROJECT_ID),
      adopt("thread:adopt", OTHER_PROJECT_ID),
      create("thread:elsewhere"),
      adopt("thread:elsewhere", OTHER_PROJECT_ID),
      send("thread:elsewhere", "Keep working"),
      adopt("thread:elsewhere", PROJECT_ID),
      adopt("thread:missing", PROJECT_ID),
    ],
  },
  {
    // A live session ends when the workspace or what it was opened with changes.
    name: "session-ends",
    steps: [
      create("thread:attached"),
      send("thread:attached", "Work"),
      beginRun("thread:attached"),
      codexSession("thread:attached"),
      command("thread.metadata.update", "thread:attached", { worktreePath: OTHER_PROJECT_ROOT }),
      command("thread.metadata.update", "thread:attached", {
        worktreePath: OTHER_PROJECT_ROOT,
        expectedWorktreePath: null,
      }),
      create("thread:idle"),
      send("thread:idle", "Work"),
      codexSession("thread:idle"),
      finishRun("thread:idle"),
      command("thread.metadata.update", "thread:idle", { worktreePath: null }),
      command("thread.metadata.update", "thread:idle", { worktreePath: OTHER_PROJECT_ROOT }),
      create("thread:tools"),
      send("thread:tools", "Work"),
      codexSession("thread:tools"),
      finishRun("thread:tools"),
      command("thread.tool-overrides.set", "thread:tools", { toolOverrides: {} }),
      command("thread.tool-overrides.set", "thread:tools", {
        toolOverrides: { mcpServers: { "server:ocmp": false } },
      }),
      create("thread:moves"),
      send("thread:moves", "Work"),
      codexSession("thread:moves"),
      finishRun("thread:moves"),
      moveWorkspace("thread:moves", { worktreePath: OTHER_PROJECT_ROOT }),
      create("thread:modes"),
      send("thread:modes", "Work"),
      beginRun("thread:modes"),
      codexSession("thread:modes", fixedMode),
      command("thread.runtime-mode.set", "thread:modes", { runtimeMode: "approval-required" }),
      create("thread:quiet"),
      send("thread:quiet", "Work"),
      codexSession("thread:quiet", fixedMode),
      finishRun("thread:quiet"),
      command("thread.runtime-mode.set", "thread:quiet", { runtimeMode: "approval-required" }),
    ],
  },
  {
    name: "rewind-files",
    steps: [
      ...rewindable("thread:alone"),
      rewind("thread:alone"),
      rewind("thread:alone", { restoreFiles: true }),
      // A thread in the project folder does not reach the worktree.
      create("thread:elsewhere"),
      rewind("thread:alone", { restoreFiles: true }),
      // A thread working inside it does.
      create("thread:inside", { worktreePath: `${WORKTREE}/nested`, branch: "topic" }),
      rewind("thread:alone"),
      rewind("thread:alone", { restoreFiles: false }),
      command("thread.delete", "thread:inside"),
      rewind("thread:alone"),
      // So does another thread of the same worktree.
      create("thread:beside", { worktreePath: WORKTREE, branch: "topic" }),
      rewind("thread:alone"),
    ],
  },
  {
    // Side chats and subagents work in the thread's worktree: files go back only
    // once what they did there is over.
    name: "rewind-subagents",
    steps: [
      create("thread:chats", { worktreePath: WORKTREE, branch: "topic" }),
      create("thread:kid"),
      send("thread:chats", "Work"),
      ...streamingSteps("thread:chats"),
      spawnedAgent("thread:chats", "thread:kid", "scout"),
      finishRun("thread:chats"),
      checkpointed("thread:chats"),
      patchThread("thread:kid", () => ({
        worktreePath: WORKTREE,
        creationSource: "provider",
        lineage: {
          parentThreadId: "thread:chats",
          relationshipToParent: "subagent",
          rootThreadId: "thread:chats",
        },
        forkedFrom: {
          type: "node",
          threadId: "thread:chats",
          nodeId: "node:provider:codex:native-item:scout",
        },
      })),
      rewind("thread:chats", { restoreFiles: true }),
      command("thread.background-work.settle", "thread:chats", {
        providerThreadId: "provider-thread:gone",
        providerTurnId: TURN,
        subagent: {
          id: "node:provider:codex:native-item:scout",
          stoppedAt: "2026-06-02T00:00:00.000Z",
          outcome: {
            status: "completed",
            completedAt: "2026-06-01T12:30:00.000Z",
            result: "Found it",
          },
        },
      }),
      rewind("thread:chats", { restoreFiles: true }),
      // A side chat that only answered never touched the folder.
      fork("thread:chats", "thread:aside", { type: "latest_stable" }, { sideChat: true }),
      rewind("thread:chats", { restoreFiles: true }),
      // One that is at work there does.
      send("thread:aside", "Do it"),
      rewind("thread:chats", { restoreFiles: true }),
    ],
  },
  {
    name: "rewind-without-snapshot",
    steps: [
      ...rewindable("thread:lost", "missing"),
      rewind("thread:lost"),
      rewind("thread:lost", { restoreFiles: false }),
    ],
  },
  {
    name: "pull-requests",
    steps: [
      create("thread:pr", { branch: "topic" }),
      command("thread.pull-request.unlink", "thread:pr", pull(7)),
      command("thread.pull-request-link.sync", "thread:pr", {
        ...pull(7),
        snapshot: snapshot("open"),
        stack: null,
      }),
      patchThread("thread:pr", () => ({
        branchPullRequest: {
          projectId: PROJECT_ID,
          repository: "acme/tool",
          number: 1,
          url: pullUrl(1),
        },
      })),
      // The first link of the user's keeps the branch's pull request beside it.
      linkPull("thread:pr", 7),
      linkPull("thread:pr", 7),
      linkPull("thread:pr", 8, "agent"),
      command("thread.pull-request.link", "thread:pr", {
        ...pull(9),
        url: pullUrl(8),
        source: "agent",
      }),
      command("thread.pull-request-link.sync", "thread:pr", {
        ...pull(7),
        url: `${pullUrl(7)}/files`,
        snapshot: snapshot("merged"),
        stack: null,
      }),
      command("thread.pull-request.unlink", "thread:pr", pull(8)),
      linkPull("thread:pr", 8, "stack"),
      linkPull("thread:pr", 8, "created"),
      command("thread.pull-request.unlink", "thread:pr", pull(1)),
      command("thread.pull-request.unlink", "thread:pr", pull(7)),
      command("thread.issue.link", "thread:pr", {
        tracker: "github",
        host: "GitHub.com ",
        scope: "acme/tool",
        key: "12",
        projectId: PROJECT_ID,
        url: "https://github.com/acme/tool/issues/12",
        displayKey: "#12",
        title: "Broken",
        source: "manual",
      }),
      command("thread.issue.link", "thread:pr", {
        tracker: "github",
        host: "github.com",
        scope: "ACME/tool",
        key: "12",
        projectId: PROJECT_ID,
        url: "https://github.com/acme/tool/issues/12",
        displayKey: "#12",
        title: "Again",
        source: "agent",
      }),
      command("thread.issue.unlink", "thread:pr", {
        tracker: "github",
        host: "github.com",
        scope: "acme/tool",
        key: "12",
      }),
      command("thread.issue.unlink", "thread:pr", {
        tracker: "github",
        host: "github.com",
        scope: "acme/tool",
        key: "12",
      }),
      command("thread.title.regeneration.complete", "thread:pr", {
        requestId: "cmd:none",
        title: "Not asked",
      }),
      patchThread("thread:pr", (context) => ({
        titleRegeneration: { requestId: "cmd:title", startedAt: context.now },
      })),
      command("thread.title.regeneration.complete", "thread:pr", {
        requestId: "cmd:title",
        title: "Fix the tool",
        outcome: { status: "renamed" },
      }),
      command("thread.pull-request.sync", "thread:pr", {
        projectId: PROJECT_ID,
        snapshotSequence: 1000,
        expected: {
          workspaceRoot: PROJECT_ROOT,
          branch: "topic",
          worktreePath: null,
          linkedPullRequest: null,
          branchPullRequest: {
            projectId: PROJECT_ID,
            repository: "acme/tool",
            number: 1,
            url: pullUrl(1),
          },
        },
        branchPullRequest: null,
        linkedPullRequest: {
          projectId: PROJECT_ID,
          repository: "acme/tool",
          number: 3,
          url: pullUrl(3),
        },
      }),
      // The thread is no longer what discovery read.
      command("thread.pull-request.sync", "thread:pr", {
        projectId: PROJECT_ID,
        snapshotSequence: 1000,
        expected: {
          workspaceRoot: PROJECT_ROOT,
          branch: "other",
          worktreePath: null,
          linkedPullRequest: null,
          branchPullRequest: null,
        },
        branchPullRequest: null,
      }),
      command("thread.archive", "thread:pr"),
      command("thread.pull-request.sync", "thread:pr", {
        projectId: PROJECT_ID,
        snapshotSequence: 1000,
        expected: {
          workspaceRoot: PROJECT_ROOT,
          branch: "topic",
          worktreePath: null,
          linkedPullRequest: null,
          branchPullRequest: null,
        },
        branchPullRequest: null,
      }),
      linkPull("thread:pr", 4),
      command("thread.delete", "thread:pr"),
      linkPull("thread:pr", 5),
    ],
  },
  {
    // Old data: the single link's address names another pull request than it does.
    name: "pull-legacy-address",
    steps: (() => {
      const stored = patchThread("thread:old", () => ({
        linkedPullRequest: {
          projectId: PROJECT_ID,
          repository: "acme/tool",
          number: 3,
          url: pullUrl(9),
        },
      }));
      return [
        create("thread:old", { branch: "topic" }),
        stored,
        linkPull("thread:old", 4),
        linkPull("thread:old", 3),
        stored,
        command("thread.pull-request.unlink", "thread:old", pull(3)),
      ];
    })(),
  },
  {
    name: "pull-watch",
    steps: [
      create("thread:watch"),
      watchPull("thread:watch", 7, true),
      watchPull("thread:watch", 7, true, {
        link: { url: pullUrl(7), source: "agent" },
        checksPending: true,
      }),
      watchPull("thread:watch", 7, true),
      watchPull("thread:watch", 7, true, { until: "merged" }),
      command("thread.pull-request-watch.checks-reopen", "thread:watch", { afterPush: true }),
      command("thread.pull-request-watch.checks-reopen", "thread:watch"),
      // A read that began before the push is turned down.
      readWatch("thread:watch", 7, (watch) => ({ watch: { ...watch, headSha: "abc" } })),
      readWatch("thread:watch", 7, (watch) => ({
        watch: { ...watch, headSha: "abc", passed: true, checksPending: false },
        pushedAtBefore: watch["pushedAt"],
      })),
      command("thread.pull-request-watch.checks-reopen", "thread:watch"),
      watchPull("thread:watch", 7, false),
      watchPull("thread:watch", 7, false),
      watchPull("thread:watch", 7, true, { expectedEndedWatch: null }),
      watchPull("thread:watch", 7, true),
      readWatch("thread:watch", 7, (watch) => ({
        watch: null,
        endedWatch: { ...watch, headSha: "def" },
        pushedAtBefore: watch["pushedAt"],
      })),
      linkPull("thread:watch", 9),
      watchPull("thread:watch", 9, true),
      command("thread.pull-request.unlink", "thread:watch", pull(9)),
      watchPull("thread:watch", 9, true),
      command("thread.settle", "thread:watch"),
      watchPull("thread:watch", 7, true),
      watchPull("thread:watch", 7, false),
    ],
  },
  {
    name: "prepared-run",
    steps: [
      create("thread:prep"),
      send("thread:prep", "Work", {}, deferred),
      prepared("thread:prep", "progress", 1, { phase: "worktree" }),
      prepared("thread:prep", "progress", 1, { phase: "setup" }),
      prepared("thread:prep", "release", 1),
      prepared("thread:prep", "release", 1),
      prepared("thread:prep", "progress", 1, { phase: "setup" }),
      prepared("thread:prep", "retry", 1),
      create("thread:broke"),
      send("thread:broke", "Work", {}, deferred),
      send("thread:broke", "Next", {}, queue),
      holdQueue("thread:broke"),
      prepared("thread:broke", "fail", 1, preparationFailed),
      prepared("thread:broke", "fail", 1, preparationFailed),
      prepared("thread:broke", "retry", 1),
      prepared("thread:broke", "retry", 1),
      prepared("thread:broke", "release", 1),
      create("thread:stopped"),
      send("thread:stopped", "Work", {}, deferred),
      command("run.interrupt", "thread:stopped", { runId: runIdOf("thread:stopped", 1) }),
      prepared("thread:stopped", "retry", 1),
      command("thread.archive", "thread:stopped"),
      prepared("thread:stopped", "retry", 1),
      prepared("thread:missing", "release", 1),
    ],
  },
  {
    name: "server-records",
    steps: [
      create("thread:boss"),
      create("thread:made"),
      send("thread:boss", "Work"),
      send("thread:made", "Elsewhere"),
      command("thread.created.record", "thread:boss", {
        threadId: undefined,
        parentThreadId: "thread:boss",
        parentRunId: runIdOf("thread:boss", 1),
        parentNodeId: "node:none",
        targetThreadId: "thread:made",
        targetRunId: null,
      }),
      recordCreated("thread:boss", "thread:made", null),
      recordCreated("thread:boss", "thread:made", runIdOf("thread:made", 1)),
      recordCreated("thread:boss", "thread:made", runIdOf("thread:boss", 1)),
      recordCreated("thread:boss", "thread:nowhere", null),
      delegatedTask("thread:boss", "running"),
      wakePolicy("thread:boss", "settled_only"),
      wakePolicy("thread:boss", "settled_only"),
      wakePolicy("thread:boss", "always"),
      command("delegated_task.wake-policy", "thread:boss", {
        parentThreadId: "thread:boss",
        taskId: "node:none",
        completionWake: "always",
      }),
      ...streamingSteps("thread:boss"),
      unresponsive("thread:boss"),
      stopRequested("thread:boss"),
      unresponsive("thread:boss"),
      unresponsive("thread:boss"),
    ],
  },
  {
    name: "delegated-delivery",
    steps: [
      create("thread:lead"),
      send("thread:lead", "Work"),
      delegatedTask("thread:lead", "running"),
      // Nothing to hold back while the task still runs.
      resolveDelivery("thread:lead", "acknowledge", "node:delegated:ocmp", {
        observedByRunId: null,
      }),
      resolveDelivery("thread:lead", "acknowledge", "node:delegated:ocmp", {
        observedByRunId: runIdOf("thread:lead", 1),
      }),
      resolveDelivery("thread:lead", "acknowledge", "node:delegated:ocmp", {
        observedByRunId: runIdOf("thread:lead", 1),
      }),
      resolveDelivery("thread:lead", "dispose", "node:delegated:ocmp"),
      resolveDelivery("thread:lead", "acknowledge", "node:delegated:ocmp", {
        observedByRunId: runIdOf("thread:lead", 1),
      }),
      resolveDelivery("thread:lead", "dispose", "node:none"),
      send("thread:lead", "Results are in", {}, queue),
      delegatedTask(
        "thread:lead",
        "completed",
        () => ({ completionDelivery: pendingDelivery, result: "Found it" }),
        "node:task:one",
      ),
      delegatedTask(
        "thread:lead",
        "failed",
        () => ({
          completionDelivery: pendingDelivery,
          childThreadId: "thread:child",
          title: "  Second\n look ",
          result: "x".repeat(17_000),
        }),
        "node:task:two",
      ),
      delegatedTask(
        "thread:lead",
        "completed",
        () => ({ completionDelivery: pendingDelivery, result: "Short" }),
        "node:task:three",
      ),
      owedWake("thread:lead", ["node:task:one", "node:task:two", "node:task:three"]),
      // The wake now names the two that are left.
      resolveDelivery("thread:lead", "dispose", "node:task:one"),
      resolveDelivery("thread:lead", "dispose", "node:task:two"),
      // Nothing left to say: the queued wake is cancelled.
      resolveDelivery("thread:lead", "dispose", "node:task:three"),
      resolveDelivery("thread:lead", "dispose", "node:task:three"),
    ],
  },
  {
    name: "wait-over",
    steps: [
      create("thread:over"),
      send("thread:over", "Work"),
      delegatedTask("thread:over", "completed", () => ({
        completionDelivery: pendingDelivery,
        result: "Found it",
      })),
      finishRun("thread:over"),
      // Nobody is woken for a run that was stopped, so the result is dropped.
      patchRuns(
        "thread:over",
        () => true,
        () => ({
          delegatedCompletion: { disposition: "stopped", nextGeneration: 1, delivery: null },
        }),
      ),
      resolveDelivery("thread:over", "acknowledge", "node:delegated:ocmp", {
        observedByRunId: null,
      }),
    ],
  },
  {
    name: "archive-with-results",
    steps: [
      create("thread:done"),
      send("thread:done", "Work"),
      delegatedTask("thread:done", "completed", () => ({
        completionDelivery: pendingDelivery,
        result: "Found it",
      })),
      finishRun("thread:done"),
      command("thread.archive", "thread:done"),
    ],
  },
  {
    name: "cancel-a-wake",
    steps: (() => {
      // The queued message with ordinal 2 is the wake that carries these results.
      const carries = (threadId: string, taskIds: ReadonlyArray<string>): Step[] => [
        owedWake(threadId, taskIds),
        {
          write: (context) => {
            const wake = payloads(context, "runs", threadId).find((run) => run["ordinal"] === 2)!;
            const message = payloads(context, "messages", threadId).find(
              (row) => row["id"] === wake["userMessageId"],
            )!;
            return {
              events: [
                event(context, "wake", "message.updated", threadId, {
                  ...message,
                  delegatedCompletion: {
                    parentRunId: runIdOf(threadId, 1),
                    generation: 1,
                    taskIds,
                  },
                }),
              ],
            };
          },
        },
      ];
      const waiting = (threadId: string): Step[] => [
        create(threadId),
        send(threadId, "Work"),
        send(threadId, "Results are in", {}, queue),
        ...["node:task:one", "node:task:two"].map((taskId) =>
          delegatedTask(
            threadId,
            "completed",
            () => ({ completionDelivery: pendingDelivery, result: "Found it" }),
            taskId,
          ),
        ),
      ];
      return [
        // Only the carried result is dropped; the other is still owed.
        ...waiting("thread:lead"),
        ...carries("thread:lead", ["node:task:one"]),
        queued("thread:lead", "queued-run.cancel", 2),
        // With nothing left to say the cohort closes.
        ...waiting("thread:both"),
        ...carries("thread:both", ["node:task:one", "node:task:two"]),
        queued("thread:both", "queued-run.cancel", 2),
      ];
    })(),
  },
  {
    name: "subagent-stop",
    steps: [
      create("thread:chief"),
      send("thread:chief", "Work"),
      delegatedTask("thread:chief", "running", () => ({ childThreadId: "thread:helper" })),
      delegatedShow("thread:chief"),
      // Its child thread has not been made: nothing runs, so the task ends here.
      stopSubagent("thread:chief", "node:delegated:ocmp"),
      stopSubagent("thread:chief", "node:delegated:ocmp"),
      create("thread:busy"),
      send("thread:busy", "Child work"),
      delegatedTask(
        "thread:chief",
        "running",
        () => ({ childThreadId: "thread:busy" }),
        "node:task:bound",
      ),
      patchRuns(
        "thread:busy",
        () => true,
        () => ({ delegatedTaskId: "node:task:bound" }),
      ),
      // The child's own run settles this one.
      stopSubagent("thread:chief", "node:task:bound"),
      delegatedTask("thread:chief", "running", () => ({}), "node:task:loose"),
      stopSubagent("thread:chief", "node:task:loose"),
      stopSubagent("thread:chief", "node:none"),
      create("thread:claude", { modelSelection: CLAUDE }),
      send("thread:claude", "Work"),
      claudeSubagent("thread:claude", "node:native:weak", "weak"),
      stopSubagent("thread:claude", "node:native:weak"),
      claudeSubagent("thread:claude", "node:native:strong", "strong"),
      stopSubagent("thread:claude", "node:native:strong"),
      stopSubagent("thread:claude", "node:native:strong"),
    ],
  },
  {
    name: "delete",
    steps: [
      create("thread:gone"),
      send("thread:gone", "Work", { attachments: [attachment("first")] }),
      send("thread:gone", "Queued", { attachments: [attachment("second")] }, queue),
      command("thread.delete", "thread:gone", { onlyIfUnused: true }),
      command("thread.delete", "thread:gone"),
      command("thread.delete", "thread:gone"),
      command("thread.archive", "thread:gone"),
      send("thread:gone", "Too late"),
      create("thread:unused"),
      command("thread.delete", "thread:unused", { onlyIfUnused: true }),
      command("thread.delete", "thread:missing"),
    ],
  },
  {
    name: "delete-live",
    steps: [
      create("thread:live"),
      send("thread:live", "Work", { attachments: [attachment("asked")] }),
      ...streamingSteps("thread:live"),
      command("thread.delete", "thread:live"),
    ],
  },
  {
    name: "delete-finished",
    steps: [
      create("thread:done"),
      send("thread:done", "Work", { attachments: [attachment("kept")] }),
      finishRun("thread:done", true),
      command("thread.delete", "thread:done"),
    ],
  },
  {
    name: "thread-stop",
    steps: [
      create("thread:halt"),
      // Nothing has run: Stop has nothing to record.
      command("thread.stop", "thread:halt"),
      send("thread:halt", "Work"),
      send("thread:halt", "Queued", {}, queue),
      command("thread.stop", "thread:halt", { reason: "Enough" }),
      command("thread.stop", "thread:halt"),
      command("queue.resume", "thread:halt"),
      finishRun("thread:halt"),
      // The turn ended by itself: the record still stops a late tool call.
      command("thread.stop", "thread:halt", { stoppedBy: { threadId: "thread:sender" } }),
      command("thread.stop", "thread:halt"),
      command("thread.stop", "thread:missing"),
    ],
  },
  {
    name: "rewind-refusals",
    steps: [
      create("thread:back"),
      command("checkpoint.rollback", "thread:back", {
        checkpointId: "checkpoint:none",
        scopeId: "checkpoint-scope:none",
        restoreFiles: false,
      }),
      send("thread:back", "Work"),
      command("checkpoint.rollback", "thread:back", {
        checkpointId: "checkpoint:none",
        scopeId: "checkpoint-scope:none",
        restoreFiles: false,
      }),
      patchThread("thread:back", () => ({ rollbackRequestId: "cmd:rewind" })),
      command("checkpoint.rollback.fail", "thread:back", {
        requestId: "cmd:other",
        message: "Not this one",
      }),
      command("checkpoint.rollback.fail", "thread:back", {
        requestId: "cmd:rewind",
        message: "The provider could not rewind",
      }),
    ],
  },
  {
    // The turn ends while the client still shows it running.
    name: "after-the-end",
    steps: [
      create("thread:late"),
      send("thread:late", "Work"),
      finishRun("thread:late", true),
      // The capture is still pending, so the run reads as waiting.
      command("run.interrupt", "thread:late", { runId: runIdOf("thread:late", 1) }),
      send("thread:late", "Steer while capturing", {}, steerInto("thread:late", 1)),
      create("thread:over"),
      send("thread:over", "Work"),
      finishRun("thread:over"),
      command("run.interrupt", "thread:over", { runId: runIdOf("thread:over", 1) }),
      command("run.interrupt", "thread:over", {
        runId: runIdOf("thread:over", 1),
        allowAlreadySettled: true,
      }),
      send("thread:over", "Steer after the end", {}, steerInto("thread:over", 1)),
      finishRun("thread:over"),
      send("thread:over", "Restart after the end", {}, restartOf("thread:over", 2)),
      finishRun("thread:over"),
      send("thread:over", "Steer by intent", { deliveryIntent: "steer" }),
    ],
  },
  {
    name: "stop-preparing",
    steps: [
      create("thread:prep", {
        initialMessage: {
          messageId: "message:ocmp:prep",
          text: "Start in a worktree",
          attachments: [],
          workspaceStrategy: { type: "worktree", baseRef: "main", startFromOrigin: false },
        },
      }),
      command("run.interrupt", "thread:prep", { runId: runIdOf("thread:prep", 1) }),
      send("thread:prep", "After the stopped setup"),
    ],
  },
  {
    name: "delegate",
    steps: [
      create("thread:parent"),
      send("thread:parent", "Split this up"),
      delegate("first"),
      delegate("titled", {
        title: "Second look",
        modelSelection: CLAUDE,
        completionWake: "always",
      }),
      delegate("long", {
        task: `${"Read every file and say what each one is for. ".repeat(3)}\u{1F469}\u200D\u{1F4BB}`,
      }),
      delegate("unknown-provider", { modelSelection: { instanceId: "nope", model: "x" } }),
      delegate("unknown-run", { parentRunId: "run:none" }),
      delegate("unknown-node", { parentNodeId: "node:none" }),
      delegate("first"),
    ],
  },
  {
    name: "delegate-follow-up",
    steps: [
      create("thread:parent"),
      send("thread:parent", "Split this up"),
      delegate("first"),
      toChild("early"),
      reported,
      toChild("asked"),
      toChild("again"),
      toChild("self", { createdBy: "agent", creationSource: "mcp", senderThreadId: CHILD }),
    ],
  },
  {
    name: "delegate-after-the-turn",
    steps: [
      create("thread:parent"),
      send("thread:parent", "Answer"),
      finishRun("thread:parent"),
      delegate("late"),
    ],
  },
  {
    name: "delegate-from-a-background-subagent",
    steps: (() => {
      const pending = (kind: string): Step => ({
        write: (context) => ({
          events: payloads(context, "provider_threads", "thread:parent").map((providerThread) =>
            event(context, `pending-${kind}`, "provider-thread.updated", "thread:parent", {
              ...providerThread,
              pendingBackgroundTasks: [{ taskId: "native:task", kind }],
              updatedAt: context.now,
            }),
          ),
        }),
      });
      return [
        create("thread:parent"),
        send("thread:parent", "Answer"),
        finishRun("thread:parent"),
        // Only a subagent delegates on after its turn; a command cannot.
        pending("command"),
        delegate("while-a-command-runs"),
        pending("subagent"),
        delegate("lingering"),
        send("thread:parent", "Next"),
        delegate("from-the-old-run", { parentRunId: "run:thread:thread%3Aparent:ordinal:1" }),
      ];
    })(),
  },
  {
    name: "continuing-delegated-runs",
    steps: (() => {
      const tagged = (threadId: string): Step =>
        patchRuns(
          threadId,
          (run) => run["ordinal"] === 1,
          () => ({ delegatedTaskId: "node:delegated-task:cmd%3Aearlier" }),
        );
      const working = (threadId: string): Step[] => [
        create(threadId),
        send(threadId, "Work"),
        codexSession(threadId),
        beginRun(threadId),
        codexTurn(threadId),
        tagged(threadId),
      ];
      const itself = (threadId: string) => ({
        createdBy: "agent",
        creationSource: "mcp",
        senderThreadId: threadId,
      });
      // A restart stored `status` on the run, with the work it cancelled.
      const cut = (threadId: string, ordinal: number, patch: Row): Step =>
        patchRuns(
          threadId,
          (run) => run["ordinal"] === ordinal,
          (context) => ({ completedAt: context.now, ...patch }),
        );
      const resume = (threadId: string, ordinal: number) =>
        send(
          threadId,
          "Continue",
          {
            createdBy: "agent",
            creationSource: "server",
            restartContinuationOfRunId: runIdOf(threadId, ordinal),
          },
          queue,
        );
      return [
        // A note the running agent sends itself belongs to its task.
        ...working("thread:note"),
        send("thread:note", "Note to self", itself("thread:note"), queue),
        // A run a restart cut is continued for the same task.
        ...working("thread:cut"),
        cut("thread:cut", 1, { status: "cancelled" }),
        resume("thread:cut", 1),
        // A steer the turn never read is placed again, still for the task.
        ...working("thread:steer"),
        send(
          "thread:steer",
          "Also this",
          { messageId: "message:ocmp:unread" },
          steerInto("thread:steer", 1),
        ),
        cut("thread:steer", 1, { status: "completed" }),
        send(
          "thread:steer",
          "Also this",
          {
            messageId: "message:ocmp:unread",
            steerFollowUpOfRunId: runIdOf("thread:steer", 1),
          },
          queue,
        ),
        // A run that only lost background work hands on to the run that started it.
        create("thread:lost"),
        send("thread:lost", "Work"),
        tagged("thread:lost"),
        finishRun("thread:lost"),
        send("thread:lost", "More"),
        cut("thread:lost", 2, {
          status: "completed",
          startedAt: "2026-01-01T00:00:00.000Z",
          restartCancelledBackgroundWork: [
            { kind: "subagent", label: "Look", runId: runIdOf("thread:lost", 1) },
          ],
        }),
        resume("thread:lost", 2),
      ];
    })(),
  },
  {
    // A steer reaches an ended run before the queue started; it runs ahead.
    name: "steer-past-a-waiting-queue",
    steps: [
      create("thread:past"),
      send("thread:past", "Try it"),
      send("thread:past", "Queued one", {}, queue),
      finishRun("thread:past"),
      send(
        "thread:past",
        "Too late to steer",
        {},
        { type: "steer_active", targetRunId: runIdOf("thread:past", 1) },
      ),
    ],
  },
  {
    // A failure holds the queue except for news the provider buffered, which starts.
    name: "held-queue-lets-buffered-news-through",
    steps: [
      create("thread:wake"),
      send("thread:wake", "Try it"),
      ...streamingSteps("thread:wake"),
      send("thread:wake", "Queued one", {}, queue),
      send(
        "thread:wake",
        "Background work finished.",
        {
          createdBy: "agent",
          creationSource: "provider",
          notification: {
            source: { kind: "background_task" },
            outcome: "updated",
            summary: "Background activity updated",
          },
        },
        queue,
      ),
      ...turnFailed("thread:wake", "provider_error"),
      patchRuns(
        "thread:wake",
        (run) => run["status"] !== "queued",
        (context) => ({ status: "failed", completedAt: context.now }),
      ),
      send("thread:wake", "Next"),
    ],
  },
  {
    // A fork still waiting for its parent's context starts at once, worktree or not.
    name: "deferred-start-on-a-fork",
    steps: [
      create("thread:stem"),
      send("thread:stem", "Work"),
      finishRun("thread:stem"),
      fork("thread:stem", "thread:leaf", { type: "run", runId: runIdOf("thread:stem", 1) }),
      send("thread:leaf", "In a worktree", {}, deferred),
    ],
  },
  {
    // The fork's context was not delivered yet when its queue starts.
    name: "queue-starts-on-a-fresh-fork",
    steps: [
      create("thread:base"),
      send("thread:base", "Work"),
      finishRun("thread:base"),
      ...[
        ["thread:offshoot", CODEX],
        ["thread:elsewhere", CLAUDE],
      ].flatMap(([threadId, modelSelection]) => [
        fork("thread:base", threadId as string, {
          type: "run",
          runId: runIdOf("thread:base", 1),
        }),
        send(threadId as string, "First"),
        send(threadId as string, "Second", { modelSelection }, queue),
        finishRun(threadId as string),
        send(threadId as string, "Third"),
      ]),
    ],
  },
  {
    name: "refusals",
    steps: [
      send("thread:missing", "Nobody home"),
      send("thread:missing", "Nobody home"),
      create("thread:long"),
      send("thread:long", "x".repeat(120_001)),
      send("thread:long", "Short enough"),
    ],
  },
];
