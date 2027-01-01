// A tool call the Rust server passes to a helper of itself: who is calling, what
// that server found its thread to be, and the answer as Node writes it.
import {
  EnvironmentId,
  ProviderInstanceId,
  ProviderInteractionMode,
  RuntimeMode,
  ThreadId,
  type OrchestrationV2ThreadShell,
} from "@ocean/contracts";
import * as Schema from "effect/Schema";

import type * as McpInvocationContext from "./McpInvocationContext.ts";

export const helperCallerFields = {
  environmentId: EnvironmentId,
  threadId: ThreadId,
  providerSessionId: Schema.String,
  providerInstanceId: ProviderInstanceId,
  requestNamespace: Schema.String,
  /** The tools' own refusals are worded in the helper, from this. */
  thread: Schema.Literals(["live", "idle", "gone"]),
  runtimeMode: RuntimeMode,
  interactionMode: ProviderInteractionMode,
};

type HelperCaller = Schema.Struct<typeof helperCallerFields>["Type"];

/** The arguments as the agent wrote them, keys in its order. */
export const helperToolArguments = Schema.fromJsonString(
  Schema.Record(Schema.String, Schema.Unknown),
);

/** The MCP answer exactly as Node's server would write it. */
export const helperToolAnswer = Schema.Union([
  Schema.Struct({ result: Schema.String }),
  Schema.Struct({ error: Schema.Struct({ code: Schema.Number, message: Schema.String }) }),
]);

/** The calling thread, as far as the access checks read it. */
export const helperCallerShell = (caller: HelperCaller) =>
  caller.thread === "gone"
    ? null
    : ({
        id: caller.threadId,
        providerInstanceId: caller.providerInstanceId,
        runtimeMode: caller.runtimeMode,
        interactionMode: caller.interactionMode,
        activeRunId: caller.thread === "live" ? "run:helper" : null,
        pendingBackgroundTasks: [],
        archivedAt: null,
        deletedAt: null,
      } as unknown as OrchestrationV2ThreadShell);

export const helperInvocation = (
  caller: HelperCaller,
  capabilities: ReadonlyArray<McpInvocationContext.McpCapability>,
): McpInvocationContext.McpInvocationScope => ({
  environmentId: caller.environmentId,
  capabilities: new Set(capabilities),
  issuedAt: 0,
  requestNamespace: caller.requestNamespace,
  thread: {
    threadId: caller.threadId,
    providerSessionId: caller.providerSessionId,
    providerInstanceId: caller.providerInstanceId,
  },
  client: undefined,
});
