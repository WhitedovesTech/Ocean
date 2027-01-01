import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeRuntime from "@effect/platform-node/NodeRuntime";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  MessageId,
  NodeId,
  ProviderDriverKind,
  ProviderInstanceId,
  ProviderSessionId,
  RunAttemptId,
  RunId,
  ThreadId,
  type ModelSelection,
  type OrchestrationV2ProviderTurn,
  type ProviderReplayTranscript,
  type RuntimeMode,
} from "@ocean/contracts";
import {
  acpRequestError,
  defaultAcpInitializeResult,
  makeFakeAcpRuntime,
  type FakeAcpRuntimeController,
  type FakeAcpRuntimeOptions,
} from "@ocean/provider-acp/testing";
import * as IdAllocator from "@ocean/provider-core/server/IdAllocator";
import * as McpProviderSessions from "@ocean/provider-core/server/McpProviderSessions";
import type * as ProviderAdapter from "@ocean/provider-core/server/ProviderAdapter";
import * as AdapterHarness from "@ocean/provider-testing/adapterHarness";
import * as TestProviderHost from "@ocean/provider-testing/TestProviderHost";
import { readProviderReplayTranscript } from "@ocean/provider-testing/replayTranscript";
import { resolveSelfInvocation } from "@ocean/shared/nodeRuntime";
import * as Clock from "effect/Clock";
import * as Console from "effect/Console";
import * as DateTime from "effect/DateTime";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Layer from "effect/Layer";
import * as Path from "effect/Path";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import type * as EffectAcpSchema from "effect-acp/compat";

import { ORCHESTRATOR_REPLAY_FIXTURES } from "../../../testkit/fixtures/index.ts";
import { runReplayFixture } from "../../../testkit/ProviderReplayFixtures.ts";
import * as ProviderAdapterRegistry from "../ProviderAdapterRegistry.ts";
import { AcpRegistryOrchestratorReplayHarness } from "./AcpRegistryAdapter.testkit.ts";
import { makeAntigravityAdapter } from "./AntigravityAdapter.ts";
import { oceanMcpServerName } from "@ocean/provider-opencode/server/v2/adapter";
import {
  OPENCODE2_HTTP_PROTOCOL,
  OpenCode2OrchestratorReplayHarness,
  openCode2ReplayAdapter,
} from "./OpenCode2Adapter.testkit.ts";

const encodeJson = Schema.encodeSync(Schema.fromJsonString(Schema.Unknown));
const decodeJson = Schema.decodeUnknownSync(Schema.fromJsonString(Schema.Unknown));

class DumpError extends Schema.TaggedError<DumpError>()("DumpError", {
  detail: Schema.String,
}) {}

const AGY_DRIVER = ProviderDriverKind.make("antigravity");
const AGY_INSTANCE = ProviderInstanceId.make("antigravity-test");
const AGY_MODEL: ModelSelection = { instanceId: AGY_INSTANCE, model: "gemini-test-low" };
const AGY_SESSION_ID = "mock-session-1";
const END_TURN = { stopReason: "end_turn" as const };

const agyInit = () =>
  defaultAcpInitializeResult({
    agentInfo: { name: "Antigravity ACP Server", version: "1.5.11" },
    agentCapabilities: {
      loadSession: true,
      sessionCapabilities: { resume: {} },
      promptCapabilities: { image: true, audio: false, embeddedContext: true },
    },
  });

const agyStartResult = () => ({
  sessionId: AGY_SESSION_ID,
  initializeResult: agyInit(),
  sessionSetupResult: {
    sessionId: AGY_SESSION_ID,
    modes: {
      currentModeId: "default",
      availableModes: [
        { id: "default", name: "Default" },
        { id: "auto_edit", name: "Auto edit" },
        { id: "yolo", name: "YOLO" },
      ],
    },
    models: {
      currentModelId: "gemini-test-low",
      availableModels: [
        { modelId: "gemini-test-low", name: "Gemini Test Low" },
        { modelId: "gemini-test-high", name: "Gemini Test High" },
      ],
    },
    configOptions: [
      {
        id: "model",
        name: "Model",
        category: "model",
        type: "select" as const,
        currentValue: "gemini-test-low",
        options: [
          { value: "gemini-test-low", name: "Gemini Test Low" },
          { value: "gemini-test-high", name: "Gemini Test High" },
        ],
      },
    ],
  },
  modelConfigId: "model",
});

const AGY_SCENARIOS = [
  "text_reasoning",
  "tools_command_edit",
  "plan_and_update_steps",
  "approval_allow",
  "approval_deny",
  "approval_always_warning",
  "question_interaction",
  "question_elicitation",
  "interrupt",
  "resume",
  "quota_error",
  "sign_in_needed",
  "process_crash",
  "subagent_forwarded",
] as const;

type AgyScenario = (typeof AGY_SCENARIOS)[number];

interface HostCall {
  readonly method: string;
  readonly input: unknown;
  readonly result?: unknown;
}

const makePolicy = (
  runtimeMode: RuntimeMode,
  cwd: string,
): ProviderAdapter.ProviderAdapterRuntimePolicy => ({
  runtimeMode,
  interactionMode: "default",
  cwd,
  workspace: { folders: [], extraRoots: [] },
});

const agyRuntimeOptions = (scenario: AgyScenario): FakeAcpRuntimeOptions => {
  const start = agyStartResult();
  const emitUpdates = (
    ctrl: FakeAcpRuntimeController,
    updates: ReadonlyArray<EffectAcpSchema.SessionUpdate>,
  ) => Effect.forEach(updates, (update) => ctrl.emitSessionUpdate(update), { discard: true });

  const onPrompt: NonNullable<FakeAcpRuntimeOptions["onPrompt"]> = (_prompt, _opts, ctrl) => {
    switch (scenario) {
      case "text_reasoning":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "agent_thought_chunk",
            content: { type: "text", text: "Thinking carefully." },
          },
          {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "Hello " },
          },
          {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "world!" },
          },
        ]).pipe(Effect.as(END_TURN));

      case "tools_command_edit":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "tool_call",
            toolCallId: "tc-cmd-1",
            title: "run_command",
            kind: "execute",
            status: "in_progress",
            rawInput: { CommandLine: "echo hi", Cwd: "/workspace" },
          },
          {
            sessionUpdate: "tool_call_update",
            toolCallId: "tc-cmd-1",
            status: "completed",
            rawOutput: { output: "hi\n", exit_code: 0 },
          },
          {
            sessionUpdate: "tool_call",
            toolCallId: "tc-edit-1",
            title: "edit_file",
            kind: "edit",
            status: "in_progress",
            locations: [{ path: "/workspace/a.txt" }],
            content: [
              {
                type: "diff",
                path: "/workspace/a.txt",
                oldText: "old\n",
                newText: "new\n",
              },
            ],
          },
          {
            sessionUpdate: "tool_call_update",
            toolCallId: "tc-edit-1",
            status: "completed",
          },
        ]).pipe(Effect.as(END_TURN));

      case "plan_and_update_steps":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "plan",
            entries: [
              { content: "Inspect code", priority: "high", status: "completed" },
              { content: "Write patch", priority: "medium", status: "in_progress" },
            ],
          },
          {
            sessionUpdate: "tool_call",
            toolCallId: "tc-steps-1",
            title: "update_steps",
            kind: "other",
            status: "completed",
            rawInput: {
              steps: [
                { title: "Step one", status: "done" },
                { title: "Step two", status: "in_progress" },
              ],
            },
          },
        ]).pipe(Effect.as(END_TURN));

      case "approval_allow":
      case "approval_deny":
      case "approval_always_warning": {
        const options: ReadonlyArray<EffectAcpSchema.PermissionOption> =
          scenario === "approval_always_warning"
            ? [
                { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
                {
                  optionId: "allow_always",
                  name: "Allow always",
                  kind: "allow_always",
                  _meta: {
                    "agy.security.warning": {
                      title: "Wide access",
                      message: "Allows shell commands without prompting.",
                    },
                  },
                },
                { optionId: "reject_once", name: "Reject", kind: "reject_once" },
              ]
            : [
                { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
                { optionId: "reject_once", name: "Reject", kind: "reject_once" },
              ];
        return ctrl
          .requestPermission({
            sessionId: AGY_SESSION_ID,
            toolCall: {
              toolCallId: "tc-perm",
              title: "Run command",
              kind: "execute",
              status: "pending",
              rawInput: { CommandLine: "echo hi" },
            },
            options: [...options],
          })
          .pipe(Effect.as(END_TURN));
      }

      case "question_interaction":
        return ctrl
          .requestPermission({
            sessionId: AGY_SESSION_ID,
            toolCall: {
              toolCallId: "interaction_q1",
              title: "Which color?",
              status: "pending",
              rawInput: {},
            },
            options: [
              { optionId: "1", name: "Red", kind: "allow_once" },
              { optionId: "2", name: "Blue", kind: "allow_once" },
            ],
          })
          .pipe(Effect.as(END_TURN));

      case "question_elicitation":
        return ctrl
          .requestElicitation({
            sessionId: AGY_SESSION_ID,
            mode: "form",
            message: "Pick a color",
            requestedSchema: {
              type: "object",
              properties: {
                color: {
                  type: "string",
                  title: "Color",
                  oneOf: [
                    { const: "red", title: "Red" },
                    { const: "blue", title: "Blue" },
                  ],
                },
              },
              required: ["color"],
            },
          })
          .pipe(Effect.as(END_TURN));

      case "interrupt":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "Partial..." },
          },
        ]).pipe(
          Effect.andThen(Effect.sleep("10 seconds")),
          Effect.as({ stopReason: "cancelled" as const }),
        );

      case "resume":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "Resumed ok" },
          },
        ]).pipe(Effect.as(END_TURN));

      case "quota_error":
        return Effect.succeed({ stopReason: "refusal" as const });

      case "sign_in_needed":
        return acpRequestError({
          code: -32000,
          message: "Authentication required",
          method: "session/prompt",
        });

      case "process_crash":
        return Effect.die(new Error("Simulated ACP process crash"));

      case "subagent_forwarded":
        return emitUpdates(ctrl, [
          {
            sessionUpdate: "tool_call",
            toolCallId: "trajectory:4",
            title: "Running invoke_subagent",
            kind: "other",
            status: "in_progress",
          },
          {
            sessionUpdate: "tool_call_update",
            toolCallId: "trajectory:4",
            status: "completed",
            rawOutput: "Subagent finished.",
          },
        ]).pipe(Effect.as(END_TURN));
    }
  };

  const options: FakeAcpRuntimeOptions = {
    sessionId: AGY_SESSION_ID,
    initializeResult: start.initializeResult,
    modes: start.sessionSetupResult.modes,
    models: start.sessionSetupResult.models,
    configOptions: start.sessionSetupResult.configOptions,
    modelConfigId: "model",
    onPrompt,
  };
  return options;
};

const wrapRegistryWithTap = <E, R>(
  baseLayer: Layer.Layer<ProviderAdapterRegistry.ProviderAdapterRegistryV2, E, R>,
  captured: Array<unknown>,
  host: Array<HostCall>,
): Layer.Layer<ProviderAdapterRegistry.ProviderAdapterRegistryV2, E, R> =>
  Layer.effect(
    ProviderAdapterRegistry.ProviderAdapterRegistryV2,
    Effect.gen(function* () {
      const base = yield* ProviderAdapterRegistry.ProviderAdapterRegistryV2;
      const getTapped = Effect.fn("ProviderAdapterRegistry.getTapped")(function* (
        instanceId: Parameters<typeof base.get>[0],
      ) {
        const adapter = yield* base.get(instanceId);
        return {
          ...adapter,
          openSession: (openInput: Parameters<typeof adapter.openSession>[0]) => {
            host.push({ method: "openSession", input: openInput });
            return adapter.openSession(openInput).pipe(
              Effect.map((rt) => ({
                ...rt,
                events: rt.events.pipe(
                  Stream.tap((ev) =>
                    Effect.sync(() => {
                      captured.push(ev);
                    }),
                  ),
                ),
                ensureThread: (req: Parameters<typeof rt.ensureThread>[0]) =>
                  rt.ensureThread(req).pipe(
                    Effect.tap((result) =>
                      Effect.sync(() => {
                        host.push({ method: "ensureThread", input: req, result });
                      }),
                    ),
                  ),
                resumeThread: (req: Parameters<typeof rt.resumeThread>[0]) =>
                  rt.resumeThread(req).pipe(
                    Effect.tap((result) =>
                      Effect.sync(() => {
                        host.push({ method: "resumeThread", input: req, result });
                      }),
                    ),
                  ),
                startTurn: (req: Parameters<typeof rt.startTurn>[0]) => {
                  host.push({ method: "startTurn", input: req });
                  return rt.startTurn(req);
                },
                ...(rt.compactThread === undefined
                  ? {}
                  : {
                      compactThread: (req: Parameters<NonNullable<typeof rt.compactThread>>[0]) => {
                        host.push({ method: "compactThread", input: req });
                        return rt.compactThread!(req);
                      },
                    }),
                steerTurn: (req: Parameters<typeof rt.steerTurn>[0]) => {
                  host.push({ method: "steerTurn", input: req });
                  return rt.steerTurn(req);
                },
                rollbackThread: (req: Parameters<typeof rt.rollbackThread>[0]) => {
                  host.push({ method: "rollbackThread", input: req });
                  return rt.rollbackThread(req);
                },
                ...(rt.forkThread === undefined
                  ? {}
                  : {
                      forkThread: (req: Parameters<NonNullable<typeof rt.forkThread>>[0]) => {
                        host.push({ method: "forkThread", input: req });
                        return rt.forkThread!(req);
                      },
                    }),
                interruptTurn: (req: Parameters<typeof rt.interruptTurn>[0]) => {
                  host.push({ method: "interruptTurn", input: req });
                  return rt.interruptTurn(req);
                },
                respondToRuntimeRequest: (
                  req: Parameters<typeof rt.respondToRuntimeRequest>[0],
                ) => {
                  host.push({ method: "respondToRuntimeRequest", input: req });
                  return rt.respondToRuntimeRequest(req);
                },
                ...(rt.subscribeEvents
                  ? {
                      subscribeEvents: (
                        accept: Parameters<NonNullable<typeof rt.subscribeEvents>>[0],
                      ) =>
                        rt.subscribeEvents!(accept).pipe(
                          Effect.map((sub) => ({
                            ...sub,
                            events: sub.events.pipe(
                              Stream.tap((ev) =>
                                Effect.sync(() => {
                                  captured.push(ev);
                                }),
                              ),
                            ),
                          })),
                        ),
                    }
                  : {}),
              })),
            );
          },
        };
      });
      return { ...base, get: getTapped };
    }),
  ).pipe(Layer.provide(baseLayer));

const writeText = Effect.fn("writeText")(function* (outPath: string, text: string) {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  yield* fs.makeDirectory(path.dirname(outPath), { recursive: true });
  yield* fs.writeFileString(outPath, text);
});

const writeCapture = (outPath: string, payload: unknown) => writeText(outPath, encodeJson(payload));

const dumpAcpSuite = Effect.fn("dumpAcpSuite")(function* (outDir: string) {
  const path = yield* Path.Path;
  const fixtures = ORCHESTRATOR_REPLAY_FIXTURES.filter((fixture) =>
    fixture.providers.some((provider) => provider.driver === "acpRegistry"),
  );
  let count = 0;
  for (const fixture of fixtures) {
    const driver = fixture.providers.find((provider) => provider.driver === "acpRegistry");
    if (driver === undefined) continue;
    const captured: Array<unknown> = [];
    const host: Array<HostCall> = [];
    // The recording as replayed, which expects the runtime instructions.
    let replayed: ReadonlyArray<unknown> = [];
    const capturedAtMs = yield* Clock.currentTimeMillis;
    const wrapped = {
      ...AcpRegistryOrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        transcript: Parameters<
          typeof AcpRegistryOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<
          typeof AcpRegistryOrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[1],
      ) => {
        replayed = transcript.entries;
        return wrapRegistryWithTap(
          AcpRegistryOrchestratorReplayHarness.makeProviderAdapterRegistryLayer(transcript, opts),
          captured,
          host,
        );
      },
    };
    yield* runReplayFixture({
      fixtureName: fixture.name,
      buildInput: fixture.buildInput,
      driver,
      harness: wrapped,
    });
    yield* writeCapture(path.join(outDir, "acp", `${fixture.name}.json`), {
      capturedAtMs,
      events: decodeJson(encodeJson(captured)),
      host: decodeJson(encodeJson(host)),
    });
    const recording = path.join(outDir, "acp", fixture.name, "registry_transcript.ndjson");
    yield* writeText(recording, replayed.map((entry) => encodeJson(entry)).join("\n"));
    count += 1;
    yield* Console.log(`DUMP acp/${fixture.name} (${captured.length} events)`);
  }
  return count;
});

const dumpOpenCodeSuite = Effect.fn("dumpOpenCodeSuite")(function* (outDir: string) {
  const path = yield* Path.Path;
  const fixtures = ORCHESTRATOR_REPLAY_FIXTURES.filter(
    (fixture) =>
      fixture.name.startsWith("opencode2_") &&
      fixture.providers.some((provider) => provider.driver === "opencode"),
  );
  let count = 0;
  for (const fixture of fixtures) {
    const driver = fixture.providers.find((provider) => provider.driver === "opencode");
    if (driver === undefined) continue;
    const captured: Array<unknown> = [];
    const host: Array<HostCall> = [];
    const capturedAtMs = yield* Clock.currentTimeMillis;
    const wrapped = {
      ...OpenCode2OrchestratorReplayHarness,
      makeProviderAdapterRegistryLayer: (
        transcript: Parameters<
          typeof OpenCode2OrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[0],
        opts: Parameters<
          typeof OpenCode2OrchestratorReplayHarness.makeProviderAdapterRegistryLayer
        >[1],
      ) =>
        wrapRegistryWithTap(
          OpenCode2OrchestratorReplayHarness.makeProviderAdapterRegistryLayer(transcript, opts),
          captured,
          host,
        ),
    };
    yield* runReplayFixture({
      fixtureName: fixture.name,
      buildInput: fixture.buildInput,
      driver,
      harness: wrapped,
    });
    yield* writeCapture(path.join(outDir, "opencode", `${fixture.name}.json`), {
      capturedAtMs,
      events: decodeJson(encodeJson(captured)),
      host: decodeJson(encodeJson(host)),
    });
    count += 1;
    yield* Console.log(`DUMP opencode/${fixture.name} (${captured.length} events)`);
  }
  return count;
});

const dumpAntigravityScenario = Effect.fn("dumpAntigravityScenario")(function* (
  outDir: string,
  scenario: AgyScenario,
) {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  const selfInvocation = yield* resolveSelfInvocation();
  const captured: Array<unknown> = [];
  const host: Array<HostCall> = [];
  const capturedAtMs = yield* Clock.currentTimeMillis;
  const tmpDir = yield* fs.makeTempDirectoryScoped({ prefix: `ocean-agy-dump-${scenario}-` });
  const runtimeMode: RuntimeMode =
    scenario.startsWith("approval_") || scenario.startsWith("question_")
      ? "approval-required"
      : "full-access";
  const threadId = ThreadId.make(`thread-agy-${scenario}`);
  const policy = makePolicy(runtimeMode, tmpDir);

  const adapter = yield* makeAntigravityAdapter({
    instanceId: AGY_INSTANCE,
    selfInvocation,
    withProcess: (_stop, task) => task,
    defaultModel: Effect.succeed(AGY_MODEL.model),
    makeRuntime: (input) =>
      makeFakeAcpRuntime(agyRuntimeOptions(scenario)).pipe(
        Effect.map((fake) => fake.attach(input)),
      ),
  });

  const session = yield* adapter.openSession({
    providerSessionId: ProviderSessionId.make("ps-agy-test"),
    threadId,
    modelSelection: AGY_MODEL,
    runtimePolicy: policy,
  });

  const done = yield* Deferred.make<void>();
  let interrupted = false;
  let activeProviderThread: Parameters<typeof session.interruptTurn>[0]["providerThread"] | null =
    null;
  let activeProviderTurnId: Parameters<typeof session.interruptTurn>[0]["providerTurnId"] | null =
    null;
  yield* Effect.forkScoped(
    Stream.runForEach(session.events, (ev) =>
      Effect.gen(function* () {
        captured.push(ev);
        if (ev.type === "provider_thread.updated") {
          activeProviderThread = ev.providerThread;
        }
        if (ev.type === "provider_turn.updated" && ev.providerTurn.status === "running") {
          activeProviderTurnId = ev.providerTurn.id;
        }
        if (
          scenario === "interrupt" &&
          !interrupted &&
          ev.type === "turn_item.updated" &&
          ev.turnItem.type === "assistant_message" &&
          activeProviderThread !== null &&
          activeProviderTurnId !== null
        ) {
          interrupted = true;
          yield* session.interruptTurn({
            providerThread: activeProviderThread,
            providerTurnId: activeProviderTurnId,
          });
        }
        if (ev.type === "runtime_request.updated" && ev.runtimeRequest.status === "pending") {
          const decision: "accept" | "acceptForSession" | "decline" =
            scenario === "approval_deny"
              ? "decline"
              : scenario === "approval_always_warning"
                ? "acceptForSession"
                : "accept";
          const req: Parameters<typeof session.respondToRuntimeRequest>[0] =
            scenario === "question_interaction"
              ? {
                  requestId: ev.runtimeRequest.id,
                  answers: { interaction_q1: "2" },
                }
              : scenario === "question_elicitation"
                ? {
                    requestId: ev.runtimeRequest.id,
                    answers: { color: "blue" },
                  }
                : {
                    requestId: ev.runtimeRequest.id,
                    decision,
                  };
          host.push({ method: "respondToRuntimeRequest", input: req });
          yield* session.respondToRuntimeRequest(req);
        }
        if (ev.type === "turn.terminal") {
          yield* Deferred.succeed(done, undefined);
        }
      }),
    ),
  );

  const pThread = yield* session.ensureThread({
    threadId,
    title: `AGY ${scenario}`,
    modelSelection: AGY_MODEL,
    runtimePolicy: policy,
  });

  const now = yield* DateTime.now;
  yield* session
    .startTurn({
      appThread: AdapterHarness.appThread({
        threadId,
        modelSelection: AGY_MODEL,
        now,
        title: `AGY ${scenario}`,
        runtimeMode,
        interactionMode: "default",
        worktreePath: tmpDir,
        activeProviderThreadId: pThread.id,
      }),
      threadId,
      runId: RunId.make("run-agy-1"),
      attemptId: RunAttemptId.make("run-attempt-agy-1:1"),
      rootNodeId: NodeId.make("node-agy-root-1"),
      runOrdinal: 1,
      providerTurnOrdinal: 1,
      providerThread: pThread,
      message: {
        messageId: MessageId.make("msg-agy-1"),
        text: "Run scenario",
        attachments: [],
        createdBy: "user",
        creationSource: "web",
      },
      modelSelection: AGY_MODEL,
      runtimePolicy: policy,
    })
    .pipe(
      Effect.catch((error) =>
        Effect.sync(() => {
          captured.push({ type: "probe.start_turn_error", message: String(error) });
        }).pipe(Effect.andThen(Deferred.succeed(done, undefined))),
      ),
    );

  yield* Deferred.await(done).pipe(Effect.timeoutOption("5 seconds"));
  yield* writeCapture(path.join(outDir, "antigravity", `${scenario}.json`), {
    capturedAtMs,
    driver: AGY_DRIVER,
    events: decodeJson(encodeJson(captured)),
    host: decodeJson(encodeJson(host)),
  });
  yield* Console.log(`DUMP antigravity/${scenario} (${captured.length} events)`);
});

const dumpAntigravitySuite = Effect.fn("dumpAntigravitySuite")(function* (outDir: string) {
  for (const scenario of AGY_SCENARIOS) {
    yield* Effect.scoped(dumpAntigravityScenario(outDir, scenario));
  }
  return AGY_SCENARIOS.length;
});

const dumpOpenCodeFork = Effect.fn("dumpOpenCodeFork")(function* (outDir: string) {
  const path = yield* Path.Path;
  const transcriptPath = path.resolve(
    import.meta.dirname,
    "../../../testkit/fixtures/opencode2_fork/opencode_transcript.ndjson",
  );
  const transcript: ProviderReplayTranscript = yield* readProviderReplayTranscript(
    new URL(`file:///${transcriptPath.replaceAll("\\", "/")}`),
  );
  if (transcript.protocol !== OPENCODE2_HTTP_PROTOCOL) {
    return yield* new DumpError({ detail: `Unexpected protocol: ${transcript.protocol}` });
  }
  const forkTarget = ThreadId.make("thread-opencode-fork-dst");
  const forkServerName = yield* oceanMcpServerName(forkTarget);
  const adaptedEntries = transcript.entries.map((entry) => {
    if (
      entry.type === "expect_outbound" &&
      entry.label === "session.update" &&
      typeof entry.frame === "object" &&
      entry.frame !== null
    ) {
      const encoded = encodeJson(entry).replaceAll(
        "ocean-f74b9d2803b51629_*",
        `${forkServerName}_*`,
      );
      return decodeJson(encoded) as typeof entry;
    }
    return entry;
  });
  const tmpDir = "<work>";
  // External, as in the Node replay test and the Rust probe: no rules for an owned server.
  const adapter = yield* openCode2ReplayAdapter(adaptedEntries, { external: true });
  const captured: Array<unknown> = [];
  const capturedTurns: Array<OrchestrationV2ProviderTurn> = [];
  const capturedAtMs = yield* Clock.currentTimeMillis;
  const policy = makePolicy("full-access", tmpDir);
  const model: ModelSelection = {
    instanceId: ProviderInstanceId.make("opencode"),
    model: "opencode/big-pickle",
  };
  const threadId = ThreadId.make("thread-opencode-fork-src");
  const session = yield* adapter.openSession({
    providerSessionId: ProviderSessionId.make("ps-opencode-fork"),
    threadId,
    modelSelection: model,
    runtimePolicy: policy,
  });

  let turnDone = yield* Deferred.make<void>();
  yield* Effect.forkScoped(
    Stream.runForEach(session.events, (ev) =>
      Effect.gen(function* () {
        captured.push(ev);
        if (ev.type === "provider_turn.updated") {
          const idx = capturedTurns.findIndex((t) => t.id === ev.providerTurn.id);
          if (idx === -1) capturedTurns.push(ev.providerTurn);
          else capturedTurns[idx] = ev.providerTurn;
        }
        if (ev.type === "turn.terminal") {
          yield* Deferred.succeed(turnDone, undefined);
        }
      }),
    ),
  );

  const srcThread = yield* session.ensureThread({
    threadId,
    title: "spike fork",
    modelSelection: model,
    runtimePolicy: policy,
  });

  const now = yield* DateTime.now;
  const srcAppThread = AdapterHarness.appThread({
    threadId,
    modelSelection: model,
    now,
    title: "spike fork",
    runtimeMode: "full-access",
    interactionMode: "default",
    worktreePath: tmpDir,
    activeProviderThreadId: srcThread.id,
  });

  yield* session.startTurn({
    appThread: srcAppThread,
    threadId,
    runId: RunId.make("run-fork-1"),
    attemptId: RunAttemptId.make("run-attempt-fork-1:1"),
    rootNodeId: NodeId.make("node-fork-1"),
    runOrdinal: 1,
    providerTurnOrdinal: 1,
    providerThread: srcThread,
    message: {
      messageId: MessageId.make("msg-fork-1"),
      text: "Reply exactly ONE.",
      attachments: [],
      createdBy: "user",
      creationSource: "web",
    },
    modelSelection: model,
    runtimePolicy: policy,
  });
  yield* Deferred.await(turnDone);

  turnDone = yield* Deferred.make<void>();
  yield* session.startTurn({
    appThread: srcAppThread,
    threadId,
    runId: RunId.make("run-fork-2"),
    attemptId: RunAttemptId.make("run-attempt-fork-2:1"),
    rootNodeId: NodeId.make("node-fork-2"),
    runOrdinal: 2,
    providerTurnOrdinal: 2,
    providerThread: srcThread,
    message: {
      messageId: MessageId.make("msg-fork-2"),
      text: "Reply exactly TWO.",
      attachments: [],
      createdBy: "user",
      creationSource: "web",
    },
    modelSelection: model,
    runtimePolicy: policy,
  });
  yield* Deferred.await(turnDone);

  const turn1 = capturedTurns.find((turn) => turn.ordinal === 1);
  const forkedThread = yield* session.forkThread({
    sourceProviderThread: srcThread,
    ...(turn1 === undefined ? {} : { providerTurnId: turn1.id }),
    sourceProviderTurns: capturedTurns,
    targetThreadId: forkTarget,
    runtimePolicy: policy,
  });
  if (session.applyThreadTitle !== undefined) {
    yield* session.applyThreadTitle({ providerThread: forkedThread, title: "spike fork" });
  }

  turnDone = yield* Deferred.make<void>();
  yield* session.startTurn({
    appThread: {
      ...AdapterHarness.appThread({
        threadId: forkTarget,
        modelSelection: model,
        now,
        title: "spike fork",
        runtimeMode: "full-access",
        interactionMode: "default",
        worktreePath: tmpDir,
        activeProviderThreadId: forkedThread.id,
      }),
      titleRenamed: true,
    },
    threadId: forkTarget,
    runId: RunId.make("run-fork-3"),
    attemptId: RunAttemptId.make("run-attempt-fork-3:1"),
    rootNodeId: NodeId.make("node-fork-3"),
    runOrdinal: 3,
    providerTurnOrdinal: 1,
    providerThread: forkedThread,
    message: {
      messageId: MessageId.make("msg-fork-3"),
      text: "What did you reply last time? Answer in one word.",
      attachments: [],
      createdBy: "user",
      creationSource: "web",
    },
    modelSelection: model,
    runtimePolicy: policy,
  });
  yield* Deferred.await(turnDone);

  yield* writeCapture(path.join(outDir, "opencode", "opencode2_fork.json"), {
    capturedAtMs,
    events: decodeJson(encodeJson(captured)),
    forkedNativeId: forkedThread.nativeThreadRef?.nativeId ?? null,
  });
  yield* Console.log(`DUMP opencode/opencode2_fork (${captured.length} events)`);
});

const parseArgs = Effect.sync(() => {
  const argv = process.argv.slice(2);
  const flag = (name: string) => {
    const i = argv.indexOf(name);
    return i === -1 ? undefined : argv[i + 1];
  };
  return {
    outDir: flag("--out"),
    suite: flag("--suite") ?? "all",
  };
});

const hostLayer = Layer.mergeAll(
  TestProviderHost.layer(),
  IdAllocator.layer,
  McpProviderSessions.layer,
).pipe(Layer.provideMerge(Layer.mergeAll(NodeServices.layer, NodeCrypto.layer)));

const program = Effect.gen(function* () {
  const { outDir, suite } = yield* parseArgs;
  if (outDir === undefined) return yield* Effect.die(new Error("Pass --out <folder>"));
  if (suite === "acp" || suite === "all") {
    const n = yield* dumpAcpSuite(outDir);
    yield* Console.log(`ACP dumped: ${n}`);
  }
  if (suite === "antigravity" || suite === "all") {
    const n = yield* dumpAntigravitySuite(outDir);
    yield* Console.log(`Antigravity dumped: ${n}`);
  }
  if (suite === "opencode" || suite === "all") {
    const n = yield* dumpOpenCodeSuite(outDir);
    yield* Console.log(`OpenCode dumped: ${n}`);
  }
  if (suite === "opencode-fork" || suite === "all") {
    yield* Effect.scoped(dumpOpenCodeFork(outDir));
  }
}).pipe(Effect.provide(hostLayer));

NodeRuntime.runMain(program);
