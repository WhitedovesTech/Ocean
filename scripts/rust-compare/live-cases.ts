// Situations no recording holds: questions, plans, refused approvals, provider
// errors and a program that dies. Each is a recording with frames added and the
// orchestrator steps that answer them, so Node's real adapters and the Rust
// ones can be compared on them.
import type { ProviderReplayEntry, ProviderReplayTranscript } from "@ocean/contracts";
import { PROMPT_SUGGESTION_INSTRUCTION } from "../../packages/provider-core/src/server/promptSuggestion.ts";

import type { OrchestratorFixtureInput } from "../../apps/server/testkit/fixtures/shared.ts";

export interface LiveCase {
  readonly name: string;
  readonly driver: "codex" | "claudeAgent";
  /** The recording whose frames are edited, and whose model and policy apply. */
  readonly base: string;
  readonly input: () => OrchestratorFixtureInput;
  readonly script: (transcript: ProviderReplayTranscript) => ProviderReplayTranscript;
}

type Entry = ProviderReplayEntry;
type Frame = Record<string, any>;

const inbound = (label: string, frame: Frame): Entry =>
  ({ type: "emit_inbound", label, frame }) as Entry;
const outbound = (label: string, frame: Frame): Entry =>
  ({ type: "expect_outbound", label, frame }) as Entry;
const exit = (status: "success" | "error"): Entry => ({ type: "runtime_exit", status }) as Entry;

const frameOf = (entry: Entry): Frame =>
  entry.type === "runtime_exit" ? {} : (entry.frame as Frame);

/** The entries with `added` put before the first frame that matches. */
function before(
  transcript: ProviderReplayTranscript,
  matches: (frame: Frame) => boolean,
  added: ReadonlyArray<Entry>,
): ProviderReplayTranscript {
  const at = transcript.entries.findIndex((entry) => matches(frameOf(entry)));
  if (at < 0) throw new Error(`${transcript.scenario}: no frame to add the case before`);
  return {
    ...transcript,
    entries: [...transcript.entries.slice(0, at), ...added, ...transcript.entries.slice(at)],
  };
}

const PROMPT = "Respond with the following text: fixture simple ok";

const isAssistant = (frame: Frame) => frame.type === "assistant";

/** A tool call that asks before it runs, its permission request and the result. */
function claudeTool(input: {
  readonly id: string;
  readonly name: string;
  readonly toolInput: Frame;
  readonly options?: Frame;
  readonly result: string;
  readonly isError?: boolean;
}): Array<Entry> {
  return [
    inbound("assistant", {
      type: "assistant",
      parent_tool_use_id: null,
      uuid: `uuid-${input.id}`,
      message: {
        id: `msg_${input.id}`,
        type: "message",
        role: "assistant",
        model: "claude-sonnet-4-6",
        content: [{ type: "tool_use", id: input.id, name: input.name, input: input.toolInput }],
        stop_reason: "tool_use",
        usage: { input_tokens: 3, output_tokens: 7 },
      },
    }),
    inbound("permission.request", {
      type: "permission.request",
      toolName: input.name,
      input: input.toolInput,
      options: { toolUseID: input.id, ...input.options },
    }),
    outbound("permission.response", { type: "permission.response", result: {} }),
    inbound("user", {
      type: "user",
      parent_tool_use_id: null,
      uuid: `uuid-result-${input.id}`,
      message: {
        role: "user",
        content: [
          {
            type: "tool_result",
            tool_use_id: input.id,
            content: input.result,
            ...(input.isError ? { is_error: true } : {}),
          },
        ],
      },
    }),
  ];
}

/** A tool that runs without asking: its call and what it answered. */
function claudeAuto(id: string, name: string, toolInput: Frame, result: Frame): Array<Entry> {
  const [call, , , answer] = claudeTool({ id, name, toolInput, result: "done" });
  return [call!, { ...answer!, frame: { ...frameOf(answer!), tool_use_result: result } } as Entry];
}

/** A workflow launch, its progress and its end, within the recording's turn. */
function claudeWorkflow(...snapshots: ReadonlyArray<ReadonlyArray<Frame>>): Array<Entry> {
  const [call, answer] = claudeAuto(
    "toolu_workflow",
    "Workflow",
    { script: "review()" },
    {
      status: "async_launched",
      taskType: "local_workflow",
      runId: "run-1",
      transcriptDir: "/nowhere/subagents/workflows/run-1",
      scriptPath: "/nowhere/review.js",
    },
  );
  const task = { task_id: "w1", tool_use_id: "toolu_workflow" };
  const usage = { total_tokens: 1200, tool_uses: 3, duration_ms: 4000 };
  return [
    call!,
    inbound("system", {
      type: "system",
      subtype: "task_started",
      ...task,
      task_type: "local_workflow",
      workflow_name: "review",
      description: "Review the change",
      prompt: "review()",
      uuid: "uuid-workflow-started",
    }),
    answer!,
    ...snapshots.map((agents, index) =>
      inbound("system", {
        type: "system",
        subtype: "task_progress",
        ...task,
        description: "Scanning",
        usage,
        workflow_progress: [
          { type: "workflow_phase", index: 0, title: "Scan" },
          { type: "workflow_phase", index: 1, title: "Fix" },
          ...agents,
        ],
        uuid: `uuid-workflow-progress-${index}`,
      }),
    ),
    inbound("system", {
      type: "system",
      subtype: "task_notification",
      ...task,
      status: "completed",
      summary: "Nothing to fix",
      usage: { ...usage, total_tokens: 1500 },
      uuid: "uuid-workflow-done",
    }),
  ];
}

const todos = (...steps: ReadonlyArray<readonly [string, string]>) => ({
  todos: steps.map(([content, status]) => ({ content, status, activeForm: content })),
});

const listCase = (name: string, added: () => Array<Entry>): LiveCase => ({
  name,
  driver: "claudeAgent",
  base: "simple",
  input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
  script: (transcript) => before(transcript, isAssistant, added()),
});

/** A case whose Claude home holds skills, and whose prompt names them. */
const skillCase = (name: string, text: string): LiveCase => ({
  name,
  driver: "claudeAgent",
  base: "simple",
  input: () => ({ steps: [{ type: "message", text }] }),
  script: (transcript) => ({
    ...transcript,
    metadata: {
      ...transcript.metadata,
      claudeSkills: {
        tidy: "description: Tidies",
        "manual-one": "disable-model-invocation: true",
      },
    },
  }),
});

const PDF = [
  "%PDF-1.4",
  "1 0 obj <</Type /Catalog /Pages 2 0 R>> endobj",
  "2 0 obj <</Type /Pages /Kids [3 0 R] /Count 1>> endobj",
  "3 0 obj <</Type /Page /Parent 2 0 R>> endobj",
  "%%EOF",
].join("\n");

/** A captured window whose tree holds everything compaction drops. */
const WINDOW = {
  kind: "snap-shot" as const,
  capturedAt: "2026-01-01T00:00:00.000Z",
  appName: "Editor",
  windowTitle: "notes.txt \u2028 end",
  accessibility: {
    format: "element-tree" as const,
    coordinateSpace: "captured-image" as const,
    imageSize: { width: 100, height: 80 },
    truncated: true,
    root: {
      role: "window",
      name: "Editor",
      bounds: { x: 0, y: 0, width: 100, height: 80 },
      children: [
        {
          role: "group",
          bounds: null,
          children: [
            {
              role: "button",
              name: "Close",
              description: "close the WINDOW",
              bounds: { x: 1, y: 2, width: 3, height: 4 },
              actions: ["press"],
              children: [],
            },
            { role: "static_text", name: "Editor", bounds: null, children: [] },
            { role: "separator", bounds: null, children: [] },
            {
              role: "checkbox",
              name: "Wrap",
              value: "on",
              bounds: null,
              state: { checked: "on" as const, active: true },
              actions: ["press", "show"],
              children: [],
            },
          ],
        },
      ],
    },
  },
};

const ATTACHMENTS = [
  {
    type: "image" as const,
    id: "att-window",
    name: "shot.png",
    mimeType: "image/png",
    sizeBytes: 12,
    source: WINDOW,
  },
  {
    type: "file" as const,
    id: "att-pdf",
    name: "report.pdf",
    mimeType: "application/pdf",
    sizeBytes: PDF.length,
  },
  {
    type: "file" as const,
    id: "att-doc",
    name: "plan.docx",
    mimeType: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    sizeBytes: 3,
  },
  {
    type: "file" as const,
    id: "att-scan",
    name: "scan.pdf",
    mimeType: "application/pdf",
    sizeBytes: 8,
  },
  { type: "image" as const, id: "att-photo", name: "photo", mimeType: "image/jpeg", sizeBytes: 4 },
];

/** A prompt with files: what Claude takes inline and what stays a path. */
const attachmentCase = (name: string, text: string): LiveCase => ({
  name,
  driver: "claudeAgent",
  base: "simple",
  input: () => ({ steps: [{ type: "message", text, attachments: ATTACHMENTS }] }),
  script: (transcript) => ({
    ...transcript,
    metadata: {
      ...transcript.metadata,
      claudeSkills: { tidy: "description: Tidies" },
      attachmentFiles: {
        "att-window.png": "\x89PNG\r\n\x1a\n1234",
        "att-pdf.pdf": PDF,
        "att-doc.docx": "doc",
        "att-doc.docx-v37.txt": "extracted",
        "att-scan.pdf": "%PDF-1.4",
        "att-photo.jpg": "\xff\xd8\xff0",
      },
    },
  }),
});

const QUESTIONS = {
  questions: [
    {
      question: "Which colour?",
      header: "Colour",
      multiSelect: false,
      options: [
        { label: "Red", description: "The warm one", preview: "r" },
        { label: "Blue", description: "" },
      ],
    },
    {
      question: " Which sizes? ",
      header: "",
      multiSelect: true,
      options: [{ label: "S", description: "Small" }, { label: " " }, { label: "L" }],
    },
  ],
};

const approval = (
  name: string,
  decision: "accept" | "acceptForSession" | "decline" | "cancel",
): LiveCase => ({
  name,
  driver: "claudeAgent",
  base: "simple",
  input: () => ({
    runtimeMode: "approval-required",
    steps: [
      { type: "message", text: PROMPT },
      { type: "approve_next_runtime_request", decision },
    ],
  }),
  script: (transcript) =>
    before(
      transcript,
      isAssistant,
      claudeTool({
        id: "toolu_bash",
        name: "Bash",
        toolInput: { command: "rm -r build", description: "Remove the build folder" },
        options: {
          suggestions: [
            {
              type: "addRules",
              rules: [{ toolName: "Bash", ruleContent: "rm:*" }],
              behavior: "allow",
              destination: "localSettings",
            },
          ],
          decisionReason: "This command requires approval",
        },
        result: decision.startsWith("accept") ? "removed" : "not run",
        isError: !decision.startsWith("accept"),
      }),
    ),
});

const claudeCases: ReadonlyArray<LiveCase> = [
  {
    // Only with time passing: the command is moved aside after its grace.
    name: "claude_steer_moves",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({
      steps: [
        { type: "message", text: PROMPT },
        { type: "steer", text: "Also say hello.", targetRunIndex: 1 },
      ],
    }),
    script: (transcript) => {
      const [call, , , answer] = claudeTool({
        id: "toolu_sleep",
        name: "Bash",
        toolInput: { command: "sleep 60" },
        result: "Command running in background with ID: b1.",
      });
      const steered = before(transcript, (frame) => frame.type === "system", [
        outbound("prompt.offer:2", {
          type: "prompt.offer",
          message: {
            type: "user",
            message: { role: "user", content: "Also say hello." },
            parent_tool_use_id: null,
          },
        }),
      ]);
      return before(steered, isAssistant, [call!, { ...answer!, afterMs: 5_000 } as Entry]);
    },
  },
  {
    name: "claude_question",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({
      steps: [
        { type: "message", text: PROMPT },
        {
          type: "answer_next_user_input_request",
          answers: { "Which colour?": "Blue", "Which sizes?": ["S", "L"] },
        },
      ],
    }),
    script: (transcript) =>
      before(
        transcript,
        isAssistant,
        claudeTool({
          id: "toolu_question",
          name: "AskUserQuestion",
          toolInput: QUESTIONS,
          result: "answered",
        }),
      ),
  },
  {
    name: "claude_plan",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({ interactionMode: "plan", steps: [{ type: "message", text: PROMPT }] }),
    script: (transcript) =>
      before(
        transcript,
        isAssistant,
        claudeTool({
          id: "toolu_plan",
          name: "ExitPlanMode",
          toolInput: { plan: "# Plan\n\n1. Read the file.\n2. Change it." },
          result: "The plan was captured.",
          isError: true,
        }),
      ),
  },
  listCase("claude_withdrawn", () => {
    const [call, ask, , answer] = claudeTool({
      id: "toolu_bash",
      name: "Bash",
      toolInput: { command: "rm -r build" },
      result: "removed by a hook",
    });
    return [
      call!,
      ask!,
      inbound("control_cancel_request", {
        type: "control_cancel_request",
        request_id: "fake-request-1",
      }),
      answer!,
    ];
  }),
  {
    // Stopping a turn whose approval still waits.
    name: "claude_interrupt_approval",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({
      runtimeMode: "approval-required",
      steps: [
        { type: "message", text: PROMPT },
        { type: "interrupt", targetRunIndex: 1, waitForTurnItemType: "approval_request" },
      ],
    }),
    script: (transcript) => {
      const [call, ask] = claudeTool({
        id: "toolu_bash",
        name: "Bash",
        toolInput: { command: "rm -r build" },
        result: "not run",
      });
      const at = transcript.entries.findIndex((entry) => isAssistant(frameOf(entry)));
      return {
        ...transcript,
        entries: [
          ...transcript.entries.slice(0, at),
          call!,
          ask!,
          outbound("query.interrupt", { type: "query.interrupt" }),
          inbound("control_cancel_request", {
            type: "control_cancel_request",
            request_id: "fake-request-1",
          }),
          inbound("result", {
            type: "result",
            subtype: "error_during_execution",
            is_error: true,
            terminal_reason: "aborted_tools",
            errors: [],
            usage: {},
            modelUsage: {},
            uuid: "uuid-interrupted",
          }),
        ],
      };
    },
  },
  skillCase("claude_skill_opens", "$tidy the notes"),
  skillCase("claude_skills_named", "use $manual-one then $tidy the notes"),
  skillCase("claude_skill_goal", "/goal ship it with $tidy"),
  attachmentCase("claude_attachments", "Look at these"),
  attachmentCase("claude_attachments_skill", "look, then $tidy them"),
  {
    // The setting is on and Claude suggests the next prompt after its result.
    name: "claude_suggestion",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
    script: (transcript) => {
      const end = transcript.entries.findIndex((entry) => entry.type === "runtime_exit");
      const suggestions = ["  now run the tests  ", "Update on pull request #4: merged", "…"];
      return {
        ...transcript,
        metadata: { ...transcript.metadata, promptSuggestions: true },
        entries: [
          ...transcript.entries.slice(0, end),
          ...suggestions.map((suggestion) =>
            inbound("prompt_suggestion", { type: "prompt_suggestion", suggestion, uuid: "u-s" }),
          ),
          ...transcript.entries.slice(end),
        ],
      };
    },
  },
  {
    // Launch arguments Claude is given through the settings screen.
    name: "claude_launch_args",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
    script: (transcript) => ({
      ...transcript,
      metadata: {
        ...transcript.metadata,
        // `{dir}` is the scenario's own folder.
        launchArgs: `--settings "{dir}/launch-settings.json" --plugin-dir "{dir}/plugin one" --plugin-dir={dir}/two --add-dir {dir}/a {dir}/b --append-system-prompt-file "{dir}/prompt.txt" --append-system-prompt "--keep it short" --verbose`,
        scenarioFiles: {
          "launch-settings.json": `{ // kept\n "autoCompactEnabled": false, "env": { "ENABLE_TOOL_SEARCH": "auto" }, }`,
          "prompt.txt": "From the file.\n",
        },
      },
    }),
  },
  listCase("claude_workflow", () => claudeWorkflow([])),
  // Each member gets a thread of its own under the workflow's. Node's harness
  // wants every such thread to begin running.
  listCase("claude_workflow_members", () => {
    const scan = {
      type: "workflow_agent",
      index: 0,
      label: "Scan the change",
      phaseIndex: 0,
      phaseTitle: "Scan",
      agentId: "a1",
      model: "claude-haiku-4-5",
      attempt: 1,
      queuedAt: 1_790_000_000_000,
      startedAt: 1_790_000_001_000,
      promptPreview: "Look for bugs",
    };
    const fix = {
      type: "workflow_agent",
      index: 1,
      label: "Fix it",
      startedAt: 1_790_000_002_000,
    };
    return claudeWorkflow(
      [
        { ...scan, state: "start" },
        { ...fix, state: "progress" },
      ],
      [
        {
          ...scan,
          state: "done",
          tokens: 900,
          toolCalls: 2,
          durationMs: 1500,
          lastProgressAt: 1_790_000_003_000,
          resultPreview: "No bugs found",
        },
        {
          ...fix,
          state: "error",
          endedWithRun: "stopped",
          lastProgressAt: 1_790_000_004_000,
        },
      ],
    );
  }),
  listCase("claude_todos", () => [
    ...claudeAuto(
      "toolu_todo_1",
      "TodoWrite",
      todos(["Read", "in_progress"], ["Change", "pending"], ["  ", "pending"]),
      { oldTodos: [], newTodos: [] },
    ),
    ...claudeAuto("toolu_todo_2", "TodoWrite", todos(["Read", "completed"]), {
      oldTodos: [],
      newTodos: [],
    }),
  ]),
  listCase("claude_tasks", () => [
    ...claudeAuto(
      "toolu_task_1",
      "TaskCreate",
      { subject: "Read the file", description: "d" },
      { task: { id: "1", subject: "Read the file" } },
    ),
    ...claudeAuto(
      "toolu_task_2",
      "TaskCreate",
      { subject: "Change it", description: "d" },
      { task: { id: "2", subject: "Change it" } },
    ),
    ...claudeAuto(
      "toolu_task_3",
      "TaskUpdate",
      { taskId: "1", status: "completed" },
      { success: true, taskId: "1", updatedFields: ["status"] },
    ),
    ...claudeAuto(
      "toolu_task_4",
      "TaskUpdate",
      { taskId: "2", status: "deleted" },
      { success: true, taskId: "2", updatedFields: ["status"] },
    ),
  ]),
  approval("claude_approval_accept", "accept"),
  approval("claude_approval_session", "acceptForSession"),
  approval("claude_approval_decline", "decline"),
  approval("claude_approval_cancel", "cancel"),
  {
    name: "claude_process_exit",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
    script: (transcript) => {
      const at = transcript.entries.findIndex((entry) => isAssistant(frameOf(entry)));
      return { ...transcript, entries: [...transcript.entries.slice(0, at + 1), exit("error")] };
    },
  },
  {
    // The program dies under the first turn; the second resumes the session.
    name: "claude_crash_resume",
    driver: "claudeAgent",
    base: "multi_turn_restart",
    input: () => ({
      steps: [
        { type: "message", text: PROMPT },
        { type: "message", text: "Carry on." },
      ],
    }),
    script: (transcript) => {
      const died = transcript.entries.findIndex((entry) => entry.type === "runtime_exit");
      const first = transcript.entries
        .slice(0, died)
        .filter((entry) => !["result", "rate_limit_event"].includes(frameOf(entry).type));
      return {
        ...transcript,
        entries: [...first, exit("error"), ...transcript.entries.slice(died + 1)],
      };
    },
  },
  {
    name: "claude_api_retry",
    driver: "claudeAgent",
    base: "simple",
    input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
    script: (transcript) =>
      before(
        transcript,
        isAssistant,
        [1, 2].map((attempt) =>
          inbound("system", {
            type: "system",
            subtype: "api_retry",
            attempt,
            max_retries: 10,
            retry_delay_ms: 500 * attempt,
            error_status: 529,
            error: "overloaded_error",
            uuid: `uuid-retry-${attempt}`,
          }),
        ),
      ),
  },
];

const isMethod = (method: string) => (frame: Frame) => frame.method === method;

/** The thread and turn the recording's turn runs on. */
function codexTurn(transcript: ProviderReplayTranscript) {
  const started = transcript.entries.map(frameOf).find(isMethod("turn/started"));
  if (started === undefined) throw new Error(`${transcript.scenario}: no turn/started`);
  return { threadId: started.params.threadId, turnId: started.params.turn.id };
}

const codexError = (
  transcript: ProviderReplayTranscript,
  error: Frame,
  willRetry: boolean,
): Entry =>
  inbound("error", { method: "error", params: { ...codexTurn(transcript), error, willRetry } });

/** The recording with its turn ending as failed with `error`. */
function codexFails(transcript: ProviderReplayTranscript, error: Frame): ProviderReplayTranscript {
  return {
    ...transcript,
    entries: transcript.entries.map((entry) => {
      const frame = frameOf(entry);
      return entry.type === "emit_inbound" && frame.method === "turn/completed"
        ? {
            ...entry,
            frame: {
              ...frame,
              params: {
                ...frame.params,
                turn: { ...frame.params.turn, status: "failed", error },
              },
            },
          }
        : entry;
    }),
  };
}

const codexCase = (name: string, script: LiveCase["script"], base = "simple"): LiveCase => ({
  name,
  driver: "codex",
  base,
  input: () => ({ steps: [{ type: "message", text: PROMPT }] }),
  script,
});

const fails = (name: string, error: Frame): LiveCase =>
  codexCase(name, (transcript) =>
    codexFails(
      before(transcript, isMethod("turn/completed"), [codexError(transcript, error, false)]),
      error,
    ),
  );

/** A usage limit without a reset time sends Codex's client to ask for one. */
function codexAsksForReset(transcript: ProviderReplayTranscript): ProviderReplayTranscript {
  const sent = transcript.entries
    .map(frameOf)
    .filter((frame) => frame.method !== undefined && typeof frame.id === "number");
  const id = Math.max(...sent.map((frame) => frame.id as number)) + 1;
  const exchange = [
    outbound("account/rateLimits/read", { id, method: "account/rateLimits/read" }),
    inbound("account/rateLimits/read", {
      id,
      result: {
        rateLimits: {
          primary: { usedPercent: 100, windowDurationMins: 300, resetsAt: 4_000_000_000 },
          secondary: null,
        },
      },
    }),
  ];
  const end = transcript.entries.findIndex((entry) => entry.type === "runtime_exit");
  const at = end < 0 ? transcript.entries.length : end;
  return {
    ...transcript,
    entries: [...transcript.entries.slice(0, at), ...exchange, ...transcript.entries.slice(at)],
  };
}

const RETRY = {
  message: "Reconnecting... 2/5",
  codexErrorInfo: { responseStreamDisconnected: { httpStatusCode: null } },
  additionalDetails: "stream disconnected before completion",
};

/**
 * The turn fails with `error`, then Codex is asked to continue: `turn/start`
 * with no input, which answers with a new turn that completes.
 */
function codexContinues(
  transcript: ProviderReplayTranscript,
  error: Frame,
  willRetry = false,
): ProviderReplayTranscript {
  const start = transcript.entries.findIndex((entry) => frameOf(entry).method === "turn/start");
  const request = frameOf(transcript.entries[start]!);
  const reply = transcript.entries.find(
    (entry) => entry.type === "emit_inbound" && frameOf(entry).id === request.id,
  )!;
  const turnId = String(frameOf(reply).result.turn.id);
  const ids = transcript.entries
    .map(frameOf)
    .flatMap((frame) =>
      frame.method !== undefined && typeof frame.id === "number" ? [frame.id] : [],
    );
  const id = Math.max(...ids) + 1;
  // Codex's settings are read again before the new turn.
  const read = transcript.entries
    .slice(0, start)
    .findLast((entry) => frameOf(entry).method === "config/read")!;
  const readReply = transcript.entries.find(
    (entry) => entry.type === "emit_inbound" && frameOf(entry).id === frameOf(read).id,
  )!;
  const exchange = [read, readReply].map(
    (entry) => ({ ...entry, frame: { ...frameOf(entry), id } }) as Entry,
  );
  const end = transcript.entries.findIndex((entry) => entry.type === "runtime_exit");
  const again = transcript.entries.slice(start, end).map((entry) => {
    const renamed = JSON.parse(
      // Codex names the new turn's items afresh.
      JSON.stringify(entry).replaceAll(turnId, `${turnId}-retry`).replaceAll("msg_", "msg_retry_"),
    ) as Entry;
    const frame = frameOf(renamed);
    if (frame.method === "turn/start" && renamed.type === "expect_outbound") {
      return {
        ...renamed,
        frame: { ...frame, id: id + 1, params: { ...frame.params, input: [] } },
      } as Entry;
    }
    return frame.id === request.id
      ? ({ ...renamed, frame: { ...frame, id: id + 1 } } as Entry)
      : renamed;
  });
  const failed = codexFails(
    before(transcript, isMethod("turn/completed"), [codexError(transcript, error, willRetry)]),
    error,
  );
  const last = failed.entries.findIndex((entry) => entry.type === "runtime_exit");
  return {
    ...failed,
    entries: [
      ...failed.entries.slice(0, last),
      ...exchange,
      ...again,
      ...failed.entries.slice(last),
    ],
  };
}

/** Gives each request of ours the id the client will number it with. */
function renumbered(entries: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const ids = new Map<unknown, number>();
  let next = 1;
  return entries.map((entry) => {
    const frame = frameOf(entry);
    if (entry.type === "runtime_exit" || frame.id === undefined) return entry;
    if (entry.type === "expect_outbound") {
      ids.set(frame.id, next);
      return { ...entry, frame: { ...frame, id: next++ } } as Entry;
    }
    const id = frame.method === undefined ? ids.get(frame.id) : undefined;
    return id === undefined ? entry : ({ ...entry, frame: { ...frame, id } } as Entry);
  });
}

const goal = (threadId: string, objective: string, status: string) => ({
  threadId,
  objective,
  status,
  tokenBudget: null,
  tokensUsed: 12,
  timeUsedSeconds: 3,
  createdAt: 1_790_295_000,
  updatedAt: 1_790_295_000,
});

let asked = 0;
/** A request of ours and Codex's answer to it. */
function exchange(method: string, params: Frame, result: Frame): Array<Entry> {
  const id = `case-${asked++}`;
  return [outbound(method, { id, method, params }), inbound(method, { id, result })];
}

const goalUpdated = (threadId: string, objective: string, status: string): Entry =>
  inbound("thread/goal/updated", {
    method: "thread/goal/updated",
    params: { threadId, turnId: null, goal: goal(threadId, objective, status) },
  });

/** The recording up to the answer to its `thread/start`. */
function codexOpening(transcript: ProviderReplayTranscript) {
  const { entries } = transcript;
  const start = entries.findIndex((entry) => frameOf(entry).method === "thread/start");
  const id = frameOf(entries[start]!).id;
  const answer = entries.findIndex((entry, at) => at > start && frameOf(entry).id === id);
  const threadId = String(frameOf(entries[answer]!).result.thread.id);
  return { threadId, opening: entries.slice(0, answer + 1), rest: entries.slice(answer + 1) };
}

/** `/goal` typed as the thread's first message; Codex answers with `held`. */
const goalShows = (name: string, held: Frame | null): LiveCase => ({
  ...codexCase(name, (transcript) => {
    const { threadId, opening } = codexOpening(transcript);
    return {
      ...transcript,
      entries: renumbered([
        ...opening,
        ...exchange(
          "thread/goal/get",
          { threadId },
          {
            goal: held === null ? null : { ...held, threadId },
          },
        ),
        exit("success"),
      ]),
    };
  }),
  input: () => ({ steps: [{ type: "message", text: "/goal" }] }),
});

const OBJECTIVE = "keep the notes current";

/** `/goal <argument>` on a thread holding a goal with `status`. */
const goalCommand = (
  name: string,
  argument: string,
  status: string,
  then: (threadId: string) => ReadonlyArray<Entry>,
): LiveCase => ({
  ...codexCase(name, (transcript) => {
    const { threadId, opening } = codexOpening(transcript);
    return {
      ...transcript,
      entries: renumbered([
        ...opening,
        ...exchange("thread/goal/get", { threadId }, { goal: goal(threadId, OBJECTIVE, status) }),
        ...then(threadId),
        exit("success"),
      ]),
    };
  }),
  input: () => ({ steps: [{ type: "message", text: `/goal ${argument}`.trim() }] }),
});

/**
 * `/goal <objective>` on a new thread: the goal is set paused, the recording's
 * turn starts, the goal is activated and `then` follows the turn's end.
 */
function goalSet(
  transcript: ProviderReplayTranscript,
  then: (threadId: string, turn: ReadonlyArray<Entry>) => ReadonlyArray<Entry>,
): ProviderReplayTranscript {
  const { threadId, opening, rest } = codexOpening(transcript);
  const start = rest.findIndex((entry) => frameOf(entry).method === "turn/start");
  const request = frameOf(rest[start]!);
  const end = rest.findIndex((entry) => entry.type === "runtime_exit");
  const turn = rest.slice(start, end).map((entry) =>
    frameOf(entry).method === "turn/start" && entry.type === "expect_outbound"
      ? ({
          ...entry,
          frame: {
            ...request,
            params: {
              ...request.params,
              input: [
                {
                  type: "text",
                  text: `This thread's goal is already set. Do not call create_goal. Start working on it now: ${OBJECTIVE}`,
                },
              ],
            },
          },
        } as Entry)
      : entry,
  );
  const answered = turn.findIndex(
    (entry) => frameOf(entry).id === request.id && entry.type !== "expect_outbound",
  );
  const active = goal(threadId, OBJECTIVE, "active");
  return {
    ...transcript,
    entries: renumbered([
      ...opening,
      ...exchange("thread/goal/get", { threadId }, { goal: null }),
      ...exchange(
        "thread/goal/set",
        { threadId, objective: OBJECTIVE, status: "paused" },
        { goal: goal(threadId, OBJECTIVE, "paused") },
      ),
      // The name and config exchanges the recording makes before its turn.
      ...rest.slice(0, start),
      ...turn.slice(0, answered + 1),
      ...exchange("thread/goal/set", { threadId, status: "active" }, { goal: active }),
      goalUpdated(threadId, OBJECTIVE, "active"),
      ...then(threadId, turn.slice(answered + 1)),
      exit("success"),
    ]),
  };
}

const goalCase = (name: string, then: Parameters<typeof goalSet>[1]): LiveCase => ({
  ...codexCase(name, (transcript) => goalSet(transcript, then)),
  input: () => ({ steps: [{ type: "message", text: `/goal ${OBJECTIVE}` }] }),
});

/** The turn's frames again as the goal's next turn, which Codex starts itself. */
function goalContinues(turn: ReadonlyArray<Entry>): ReadonlyArray<Entry> {
  const started = turn.find((entry) => frameOf(entry).method === "turn/started")!;
  const turnId = String(frameOf(started).params.turn.id);
  return turn
    .slice(turn.indexOf(started))
    .map(
      (entry) =>
        JSON.parse(
          JSON.stringify(entry)
            .replaceAll(turnId, `${turnId}-next`)
            .replaceAll("msg_", "msg_next_"),
        ) as Entry,
    );
}

/** `/goal resume`: the recording's turn starts with no input. */
function goalResume(transcript: ProviderReplayTranscript): ProviderReplayTranscript {
  const { threadId, opening, rest } = codexOpening(transcript);
  const request = frameOf(rest.find((entry) => frameOf(entry).method === "turn/start")!);
  const end = rest.findIndex((entry) => entry.type === "runtime_exit");
  const turn = rest
    .slice(0, end)
    .map((entry) =>
      frameOf(entry).method === "turn/start" && entry.type === "expect_outbound"
        ? ({ ...entry, frame: { ...request, params: { ...request.params, input: [] } } } as Entry)
        : entry,
    );
  const answered = turn.findIndex(
    (entry) => entry.type !== "expect_outbound" && frameOf(entry).id === request.id,
  );
  return {
    ...transcript,
    entries: renumbered([
      ...opening,
      ...exchange("thread/goal/get", { threadId }, { goal: goal(threadId, OBJECTIVE, "paused") }),
      ...turn.slice(0, answered + 1),
      ...exchange(
        "thread/goal/set",
        { threadId, status: "active" },
        { goal: goal(threadId, OBJECTIVE, "active") },
      ),
      goalUpdated(threadId, OBJECTIVE, "active"),
      ...turn.slice(answered + 1),
      goalUpdated(threadId, OBJECTIVE, "complete"),
      exit("success"),
    ]),
  };
}

/**
 * A second thread forked from the recording's run: Codex copies the thread
 * through its turn and the copy runs the recording's turn again.
 */
function codexForked(transcript: ProviderReplayTranscript): ProviderReplayTranscript {
  const { threadId, opening, rest } = codexOpening(transcript);
  const forkId = `${threadId}-fork`;
  const turnId = codexTurn(transcript).turnId;
  const end = rest.findIndex((entry) => entry.type === "runtime_exit");
  const run = rest.slice(0, end);
  const start = run.findIndex((entry) => frameOf(entry).method === "config/read");
  const read = run.slice(start, start + 2);
  const again = run.slice(run.findIndex((entry) => frameOf(entry).method === "thread/name/set"));
  const renamed = (entry: Entry) =>
    JSON.parse(
      JSON.stringify(entry)
        .replaceAll(threadId, forkId)
        .replaceAll(turnId, `${turnId}-fork`)
        .replaceAll("msg_", "msg_fork_"),
    ) as Entry;
  const opened = frameOf(opening.at(-1)!);
  const startRequest = frameOf(opening.find((entry) => frameOf(entry).method === "thread/start")!);
  const offset = (entry: Entry) => {
    const frame = frameOf(entry);
    return typeof frame.id === "number"
      ? ({ ...entry, frame: { ...frame, id: frame.id + 100 } } as Entry)
      : entry;
  };
  return {
    ...transcript,
    entries: renumbered([
      ...opening,
      ...run,
      ...read.map(offset),
      ...exchange(
        "thread/fork",
        { ...startRequest.params, threadId, excludeTurns: true, lastTurnId: turnId },
        { ...opened.result, thread: { ...opened.result.thread, id: forkId } },
      ),
      ...again.map((entry) => offset(renamed(entry))),
      exit("success"),
    ]),
  };
}

const codexCases: ReadonlyArray<LiveCase> = [
  // Images go inline; audio and documents stay paths for a model that takes no sound.
  {
    ...codexCase("codex_attachments", (transcript) => ({
      ...transcript,
      metadata: {
        ...transcript.metadata,
        attachmentFiles: {
          "att-window.png": "\x89PNG\r\n\x1a\n1234",
          "att-pdf.pdf": PDF,
          "att-doc.docx": "doc",
          "att-doc.docx-v37.txt": "extracted",
          "att-scan.pdf": "%PDF-1.4",
          "att-photo.jpg": "\xff\xd8\xff0",
          "att-voice.mp3": "ID3\x03\x00\x00\x00\x00\x00\x00",
        },
      },
    })),
    input: () => ({
      steps: [
        {
          type: "message",
          text: "£review these",
          attachments: [
            ...ATTACHMENTS,
            {
              type: "file" as const,
              id: "att-voice",
              name: "voice.mp3",
              mimeType: "audio/mpeg",
              sizeBytes: 10,
            },
          ],
        },
      ],
    }),
  },
  // Run with --mcp: an Ocean tool offers to keep its approval for the project.
  {
    ...codexCase("codex_project_approval", (transcript) => {
      const request = {
        method: "mcpServer/elicitation/request",
        id: 900,
        params: {
          ...codexTurn(transcript),
          serverName: "ocean",
          message: "Allow ocean to run preview_open?",
          mode: "form",
          requestedSchema: { type: "object", properties: {} },
          _meta: {
            codex_approval_kind: "mcp_tool_call",
            tool_name: "preview_open",
            persist: ["always"],
          },
        },
      };
      return before(transcript, (frame) => frame.params?.item?.type === "agentMessage", [
        inbound(request.method, request),
        outbound(request.method, { id: 900, result: {} }),
      ]);
    }),
    input: () => ({
      runtimeMode: "approval-required",
      steps: [
        { type: "message", text: PROMPT },
        // Saving one takes a permission this harness does not give.
        { type: "approve_next_runtime_request", decision: "accept" },
      ],
    }),
  },
  // With suggestions on, Codex samples the thread once its turn completes.
  codexCase("codex_suggestion", (transcript) => {
    const { threadId, turnId } = codexTurn(transcript);
    const ids = transcript.entries
      .map(frameOf)
      .flatMap((frame) =>
        frame.method !== undefined && typeof frame.id === "number" ? [frame.id] : [],
      );
    const end = transcript.entries.findIndex((entry) => entry.type === "runtime_exit");
    const sample = exchange(
      "thread/sample",
      {
        threadId,
        expectedTurnId: turnId,
        turnTrigger: "automation",
        prompt: PROMPT_SUGGESTION_INSTRUCTION,
        effort: "low",
      },
      {
        text: "  Now add a test for it  ",
        responseId: "resp-1",
        inputTokens: 100,
        cachedInputTokens: 10,
        outputTokens: 5,
      },
    ).map(
      (entry) => ({ ...entry, frame: { ...frameOf(entry), id: Math.max(...ids) + 1 } }) as Entry,
    );
    return {
      ...transcript,
      metadata: { ...transcript.metadata, promptSuggestions: true },
      entries: [...transcript.entries.slice(0, end), ...sample, ...transcript.entries.slice(end)],
    };
  }),
  {
    ...codexCase("codex_fork", codexForked),
    input: () => ({
      steps: [
        { type: "message", text: PROMPT },
        { type: "fork", fromRunIndex: 1, text: PROMPT },
      ],
    }),
  },
  goalCommand("codex_goal_clear", "clear", "active", (threadId) =>
    exchange("thread/goal/clear", { threadId }, { cleared: true }),
  ),
  goalCommand("codex_goal_pause", "pause", "active", (threadId) =>
    exchange(
      "thread/goal/set",
      { threadId, status: "paused" },
      { goal: goal(threadId, OBJECTIVE, "paused") },
    ),
  ),
  {
    ...codexCase("codex_goal_resume", goalResume),
    input: () => ({ steps: [{ type: "message", text: "/goal resume" }] }),
  },
  // Codex starts a goal turn no run owns: it is paused and interrupted.
  goalCommand("codex_goal_orphan_turn", "", "active", (threadId) => {
    const turn = { id: "orphan-turn", items: [], itemsView: "notLoaded", error: null };
    return [
      inbound("turn/started", {
        method: "turn/started",
        params: {
          threadId,
          turn: { ...turn, status: "inProgress", startedAt: 1_790_295_400, completedAt: null },
        },
      }),
      ...exchange(
        "thread/goal/set",
        { threadId, status: "paused" },
        { goal: goal(threadId, OBJECTIVE, "paused") },
      ),
      ...exchange("turn/interrupt", { threadId, turnId: turn.id }, {}),
      inbound("turn/completed", {
        method: "turn/completed",
        params: {
          threadId,
          turn: { ...turn, status: "interrupted", startedAt: 1_790_295_400, completedAt: null },
        },
      }),
    ];
  }),
  // Stop pauses the goal before it interrupts the turn.
  {
    ...goalCase("codex_goal_interrupt", (threadId, turn) => {
      const reply = turn.findIndex((entry) => frameOf(entry).params?.item?.type === "agentMessage");
      const ended = frameOf(turn.find((entry) => frameOf(entry).method === "turn/completed")!);
      const turnId = ended.params.turn.id;
      const request = {
        method: "item/permissions/requestApproval",
        id: 900,
        params: {
          threadId,
          turnId,
          cwd: "/work",
          itemId: "permissions-1",
          startedAtMs: 1,
          reason: "needs it",
          permissions: { network: { enabled: true }, fileSystem: null },
        },
      };
      return [
        ...turn.slice(0, reply),
        inbound(request.method, request),
        ...exchange(
          "thread/goal/set",
          { threadId, status: "paused" },
          { goal: goal(threadId, OBJECTIVE, "paused") },
        ),
        ...exchange("turn/interrupt", { threadId, turnId }, {}),
        inbound("turn/completed", {
          ...ended,
          params: {
            ...ended.params,
            turn: { ...ended.params.turn, status: "interrupted", items: [] },
          },
        }),
      ];
    }),
    input: () => ({
      steps: [
        { type: "message", text: `/goal ${OBJECTIVE}` },
        { type: "interrupt", targetRunIndex: 1, waitForTurnItemType: "approval_request" },
      ],
    }),
  },
  goalShows("codex_goal_show", null),
  goalShows("codex_goal_show_held", goal("", OBJECTIVE, "usageLimited")),
  goalCase("codex_goal_completes", (threadId, turn) => [
    ...turn,
    goalUpdated(threadId, OBJECTIVE, "complete"),
  ]),
  goalCase("codex_goal_continues", (threadId, turn) => [
    ...turn,
    ...goalContinues(turn),
    goalUpdated(threadId, OBJECTIVE, "complete"),
  ]),
  goalCase("codex_goal_expires", (threadId, turn) => [
    ...turn,
    ...exchange(
      "thread/goal/set",
      { threadId, status: "paused" },
      { goal: goal(threadId, OBJECTIVE, "paused") },
    ),
  ]),
  codexCase("codex_capacity_retry", (transcript) =>
    codexContinues(transcript, {
      message: "Selected model is at capacity. Please try a different model.",
      codexErrorInfo: "serverOverloaded",
    }),
  ),
  {
    ...codexCase("codex_capacity_interrupt", (transcript) => {
      const error = {
        message: "Selected model is at capacity. Please try a different model.",
        codexErrorInfo: "serverOverloaded",
      };
      return codexFails(
        before(transcript, isMethod("turn/completed"), [codexError(transcript, error, false)]),
        error,
      );
    }),
    // Stopped while waiting to retry: Codex is told nothing more.
    input: () => ({
      steps: [
        { type: "message", text: PROMPT },
        { type: "interrupt", targetRunIndex: 1, waitForTurnItemType: "error" },
      ],
    }),
  },
  {
    ...codexCase("codex_permissions", (transcript) => {
      const request = {
        method: "item/permissions/requestApproval",
        id: 900,
        params: {
          ...codexTurn(transcript),
          cwd: "/work",
          itemId: "permissions-1",
          startedAtMs: 1,
          reason: "needs it",
          permissions: {
            network: { enabled: true },
            fileSystem: {
              read: ["/a"],
              write: null,
              entries: [{ access: "write", path: { type: "glob_pattern", pattern: "/b/**" } }],
            },
          },
        },
      };
      return before(transcript, (frame) => frame.params?.item?.type === "agentMessage", [
        inbound(request.method, request),
        outbound(request.method, { id: 900, result: {} }),
      ]);
    }),
    input: () => ({
      runtimeMode: "approval-required",
      steps: [
        { type: "message", text: PROMPT },
        { type: "approve_next_runtime_request", decision: "acceptForSession" },
      ],
    }),
  },
  codexCase("codex_usage_limit", (transcript) => {
    const error = {
      message: "You've hit your usage limit.",
      codexErrorInfo: "usageLimitExceeded",
      additionalDetails: null,
    };
    const failed = codexFails(
      before(transcript, isMethod("turn/completed"), [codexError(transcript, error, false)]),
      error,
    );
    return codexAsksForReset(failed);
  }),
  // A proxy stripped the allowance: only Codex's own words say when it resets.
  fails("codex_usage_limit_said", {
    message: "You've hit your usage limit. Try again at Nov 11th, 2030 3:37 PM.",
    codexErrorInfo: "other",
    additionalDetails: null,
  }),
  codexCase("codex_usage_limit_said_managed", (transcript) => {
    const error = {
      message: "You've hit your usage limit. Or try again at Nov 11th, 2030 3:37 PM.",
      codexErrorInfo: "usageLimitExceeded",
      additionalDetails: null,
    };
    return codexFails(
      before(transcript, isMethod("turn/completed"), [codexError(transcript, error, false)]),
      error,
    );
  }),
  fails("codex_provider_error", {
    message: "request failed",
    codexErrorInfo: { httpConnectionFailed: { httpStatusCode: 500 } },
    additionalDetails: "the server said no",
  }),
  fails("codex_bad_request", {
    message: "Invalid request: unknown model",
    codexErrorInfo: "badRequest",
    additionalDetails: null,
  }),
  codexCase("codex_retry_recovers", (transcript) =>
    before(transcript, (frame) => frame.params?.item?.type === "agentMessage", [
      codexError(transcript, RETRY, true),
    ]),
  ),
  codexCase("codex_retry_fails", (transcript) =>
    codexFails(
      before(transcript, isMethod("turn/completed"), [codexError(transcript, RETRY, true)]),
      { message: "stream disconnected before completion", codexErrorInfo: "other" },
    ),
  ),
  codexCase("codex_process_exit", (transcript) => {
    const at = transcript.entries.findIndex(
      (entry) => frameOf(entry).params?.item?.type === "agentMessage",
    );
    return { ...transcript, entries: [...transcript.entries.slice(0, at + 1), exit("error")] };
  }),
];

export const LIVE_CASES: ReadonlyArray<LiveCase> = [...claudeCases, ...codexCases];
