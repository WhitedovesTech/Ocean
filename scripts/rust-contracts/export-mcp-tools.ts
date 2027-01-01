#!/usr/bin/env node
// Writes the Rust server's MCP tool catalog from Node's own tool definitions, so
// the names, descriptions and schemas models read are never copied by hand.
//
//   node scripts/rust-contracts/export-mcp-tools.ts
//
// One line per tool, in the order Node registers them, tab separated: who is
// offered it, the tool as `tools/list` sends it on MCP 2025-06-18, and, only
// where that differs, as it sends it on 2026-07-28.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone generator.
// oxlint-disable ocean/no-raw-mcp-registration -- It only reads what Node registered.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";
import { McpSchema, McpServer, type Tool } from "effect/ai";

import { advertisedJsonSchema } from "../../apps/server/src/mcp/advertisedJsonSchema.ts";
import * as McpHttpServer from "../../apps/server/src/mcp/McpHttpServer.ts";
import * as McpInvocationContext from "../../apps/server/src/mcp/McpInvocationContext.ts";
import { AttachmentToolkit } from "../../apps/server/src/mcp/toolkits/attachment/tools.ts";
import {
  DeviceScreenshotToolkit,
  DeviceStandardToolkit,
} from "../../apps/server/src/mcp/toolkits/device/tools.ts";
import { EnvironmentToolkit } from "../../apps/server/src/mcp/toolkits/environment/tools.ts";
import { FeedbackToolkit } from "../../apps/server/src/mcp/toolkits/feedback/tools.ts";
import {
  HtmlPreviewToolkit,
  HtmlRenderToolkit,
} from "../../apps/server/src/mcp/toolkits/html/tools.ts";
import { IssuesToolkit } from "../../apps/server/src/mcp/toolkits/issues/tools.ts";
import { MessageToolkit } from "../../apps/server/src/mcp/toolkits/message/tools.ts";
import { OrchestratorToolkit } from "../../apps/server/src/mcp/toolkits/orchestrator/tools.ts";
import {
  PreviewSnapshotToolkit,
  PreviewStandardToolkit,
} from "../../apps/server/src/mcp/toolkits/preview/tools.ts";
import { PreviewControlsToolkit } from "../../apps/server/src/mcp/toolkits/previewControls/tools.ts";
import { ProjectToolkit } from "../../apps/server/src/mcp/toolkits/project/tools.ts";
import { PullRequestsToolkit } from "../../apps/server/src/mcp/toolkits/pullRequests/tools.ts";
import { ThemeToolkit } from "../../apps/server/src/mcp/toolkits/theme/tools.ts";
import { ThreadToolkit } from "../../apps/server/src/mcp/toolkits/thread/tools.ts";
import { ToolSearchToolkit } from "../../apps/server/src/mcp/toolkits/toolSearch/tools.ts";
import { WorkflowToolkit } from "../../apps/server/src/mcp/toolkits/workflow/tools.ts";
import { WorktreeToolkit } from "../../apps/server/src/mcp/toolkits/worktree/tools.ts";
import { layerAdvertised } from "../../apps/server/testkit/AdvertisedTools.ts";

/** Who Node offers a tool to, by the check it registers. */
const GATES = new Map<unknown, string>([
  [undefined, "all"],
  [McpInvocationContext.hiddenFromSubagents, "not-subagent"],
  [McpInvocationContext.hiddenFromOutsideClients, "thread"],
  [McpInvocationContext.hiddenWithoutBackgroundWait, "background-wait"],
  [McpInvocationContext.hiddenFromThreads, "outside-client"],
  [McpInvocationContext.linkedCallersOnly, "linked"],
  [McpInvocationContext.hiddenWhileLinksOff, "links-on"],
  [McpInvocationContext.hiddenWhileThreadGroupsOff, "thread-groups"],
  [McpInvocationContext.hiddenWhileFeedbackOff, "feedback"],
  [McpInvocationContext.hiddenUnlessWorkflowEvents, "workflow-events"],
  [McpInvocationContext.hiddenWithoutForge, "forge"],
]);

const encodeTool = Schema.encodeSync(Schema.toCodecJson(McpSchema.Tool));

type Encoded = Record<string, unknown> & {
  readonly annotations?: { readonly title?: string };
  readonly outputSchema?: { readonly type?: unknown };
};

/** The tool in each protocol's shape. 2025-06-18 has no non-object output schema. */
function forms(tool: McpSchema.Tool): [string, string] {
  // Node names a tool from its annotations when it has no title of its own.
  const title = tool.title ?? tool.annotations?.title;
  const named = encodeTool(
    title === tool.title ? tool : new McpSchema.Tool({ ...tool, title }),
  ) as Encoded;
  const { outputSchema, ...rest } = named;
  const older =
    outputSchema !== undefined && outputSchema.type !== "object" ? (rest as Encoded) : named;
  return [JSON.stringify(older), JSON.stringify(named)];
}

const TOOLKITS = [
  AttachmentToolkit,
  DeviceScreenshotToolkit,
  DeviceStandardToolkit,
  EnvironmentToolkit,
  FeedbackToolkit,
  HtmlPreviewToolkit,
  HtmlRenderToolkit,
  IssuesToolkit,
  MessageToolkit,
  OrchestratorToolkit,
  PreviewSnapshotToolkit,
  PreviewStandardToolkit,
  PreviewControlsToolkit,
  ProjectToolkit,
  PullRequestsToolkit,
  ThemeToolkit,
  ThreadToolkit,
  ToolSearchToolkit,
  WorkflowToolkit,
  WorktreeToolkit,
];

/** What Node says about each argument of each tool when its value will not do. */
const argumentRules = Effect.gen(function* () {
  const tools: Record<string, Tool.Any> = Object.assign({}, ...TOOLKITS.map((kit) => kit.tools));
  const rules: Record<string, Record<string, Record<string, unknown>>> = {};
  for (const [name, tool] of Object.entries(tools)) {
    const decode = Schema.decodeUnknownEffect(
      Schema.toCodecJson(tool.parametersSchema) as unknown as Schema.Codec<unknown>,
      { errors: "all" },
    );
    /** The message about `property` when the arguments are `input`, if any. */
    const about = (input: Record<string, unknown>, property: string) =>
      decode(input).pipe(
        Effect.as(undefined),
        Effect.catch((error) => {
          const parts = error.message.split(/\n {2}at (\[[^\n]*\])\n?/);
          for (let index = 0; index + 1 < parts.length; index += 2) {
            if (parts[index + 1] === `["${property}"]`) return Effect.succeed(parts[index]);
          }
          return Effect.undefined;
        }),
      );
    const { properties, required } = advertisedJsonSchema(tool) as {
      properties?: Record<string, { type?: unknown; maxItems?: number }>;
      required?: ReadonlyArray<string>;
    };
    const rule: Record<string, Record<string, unknown>> = {};
    for (const [property, shape] of Object.entries(properties ?? {})) {
      const bad = shape.type === "object" ? 5 : { unexpected: true };
      rule[property] = {
        ...(required?.includes(property) ? { required: true } : {}),
        wrong: yield* about({ [property]: bad }, property),
        blank: yield* about({ [property]: "  " }, property),
        low: yield* about({ [property]: -1e15 }, property),
        high: yield* about({ [property]: 1e15 }, property),
        // A list's length limits are only reached by a list.
        short: yield* about({ [property]: shape.type === "array" ? [] : "" }, property),
        long: yield* about(
          {
            [property]:
              shape.type === "array"
                ? Array.from({ length: (shape.maxItems ?? 0) + 1 }, () => "x")
                : "x".repeat(100_000),
          },
          property,
        ),
      };
    }
    rules[name] = rule;
  }
  // A tool that returns its failure answers with the failure as JSON; one that
  // raises it answers with its message.
  const returned = Object.keys(tools).filter((name) => tools[name]!.failureMode === "return");
  return { returned, rules };
}) as Effect.Effect<{
  readonly returned: ReadonlyArray<string>;
  readonly rules: Record<string, Record<string, Record<string, unknown>>>;
}>;

const collect = Effect.gen(function* () {
  const server = yield* McpServer.McpServer;
  return server.tools.map(({ tool, annotations }) => {
    const check = Context.getOrUndefined(annotations, McpSchema.EnabledWhen);
    const gate = GATES.get(check);
    if (gate === undefined) throw new Error(`${tool.name} is offered by a check this script lacks`);
    const [older, newer] = forms(tool);
    return older === newer ? `${gate}\t${older}` : `${gate}\t${older}\t${newer}`;
  });
});

const lines = await Effect.runPromise(
  collect.pipe(
    Effect.provide(
      layerAdvertised(Layer.mergeAll(McpHttpServer.layerTools, McpHttpServer.layerToolSearch)),
    ),
    Effect.scoped,
    Effect.orDie,
  ),
);

const target = NodePath.resolve(import.meta.dirname, "../../rust/ocean-server/src/mcp/tools.tsv");
NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
NodeFS.writeFileSync(target, `${lines.join("\n")}\n`);
const behaviour = await Effect.runPromise(argumentRules);
NodeFS.writeFileSync(
  NodePath.join(NodePath.dirname(target), "arguments.json"),
  `${JSON.stringify(behaviour)}\n`,
);
console.log(`${lines.length} tools written to ${target}`);
process.exit(0);
