// The Node browser as a helper of the Rust server: tabs, the pages and the tools that
// drive them, in the socket's own schemas. The Rust server decides who may ask; no
// database, settings or credential is read here.
// oxlint-disable effecttsgo/node-builtin-import -- A loopback HTTP server and a secret for it.
import * as EffectNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeHttpServer from "@effect/platform-node/NodeHttpServer";
import * as NodeRuntime from "@effect/platform-node/NodeRuntime";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as NodeStdio from "@effect/platform-node/NodeStdio";
import * as NodeHttp from "node:http";
import * as NodeCrypto from "node:crypto";

import {
  AuthEnvironmentScopes,
  EnvironmentId,
  HtmlPreviewTheme,
  ProviderInstanceId,
  ProviderInteractionMode,
  PreviewReportProfilesInput,
  RpcScopeAuthorization,
  RuntimeMode,
  ThreadId,
  WS_METHODS,
  WsRpcGroup,
  type OrchestrationV2ThreadShell,
} from "@ocean/contracts";
import * as McpProviderSessions from "@ocean/provider-core/server/McpProviderSessions";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Queue from "effect/Queue";
import * as Schema from "effect/Schema";
import * as Scope from "effect/Scope";
import * as Stdio from "effect/Stdio";
import * as Stream from "effect/Stream";
import { FetchHttpClient, HttpRouter, HttpServer } from "effect/http";
import * as Rpc from "effect/rpc/Rpc";
import * as RpcGroup from "effect/rpc/RpcGroup";
import * as RpcSerialization from "effect/rpc/RpcSerialization";
import * as RpcServer from "effect/rpc/RpcServer";

import * as EnvironmentAuth from "../auth/EnvironmentAuth.ts";
import * as SessionStore from "../auth/SessionStore.ts";
import type { RuntimeMode as ServerMode } from "../config.ts";
import { layerWorkerConfig } from "../device/deviceWorker.ts";
import * as ServerEnvironment from "../environment/ServerEnvironment.ts";
import * as McpHttpServer from "../mcp/McpHttpServer.ts";
import * as McpInvocationContext from "../mcp/McpInvocationContext.ts";
import * as PreviewAutomationBroker from "../mcp/PreviewAutomationBroker.ts";
import * as ThreadManagement from "../orchestration-v2/ThreadManagementService.ts";
import * as ThreadViewers from "../orchestration-v2/ThreadViewers.ts";
import * as DesktopBrowserChannel from "./DesktopBrowserChannel.ts";
import * as PreviewManager from "./Manager.ts";
import * as PreviewAgentActivity from "./PreviewAgentActivity.ts";
import * as PreviewBrowser from "./PreviewBrowser.ts";
import * as ServerBrowser from "./ServerBrowser.ts";
import * as ServerBrowserStream from "./ServerBrowserStream.ts";

/**
 * A line starting with this carries the desktop app's browser channel, which
 * the Rust server passes between the app's pipes and these, in order.
 */
const DESKTOP_LINE = "D";

/**
 * The Rust server's proof on a stream request it passes on, and the caller's
 * scopes, which it has checked.
 */
const STREAM_SECRET_HEADER = "x-ocean-helper-secret";
const STREAM_SCOPES_HEADER = "x-ocean-helper-scopes";

/** Where the screencast, upload and download routes listen, for the Rust server alone. */
const Stream_ = Rpc.make("worker.stream", {
  success: Schema.Struct({ port: Schema.Number, secret: Schema.String }),
});

/**
 * Who is calling a tool, and what the Rust server found its thread to be. The
 * tools' own refusals are worded here, from that.
 */
const Caller = Schema.Struct({
  environmentId: EnvironmentId,
  threadId: ThreadId,
  providerSessionId: Schema.String,
  providerInstanceId: ProviderInstanceId,
  requestNamespace: Schema.String,
  thread: Schema.Literals(["live", "idle", "gone"]),
  runtimeMode: RuntimeMode,
  interactionMode: ProviderInteractionMode,
  /** The latest viewer's theme, for a page preview to match. */
  theme: Schema.optional(HtmlPreviewTheme),
});

const ToolCall = Rpc.make("worker.tool", {
  payload: Schema.Struct({
    name: Schema.String,
    /** The arguments as the agent wrote them, keys in its order. */
    arguments: Schema.fromJsonString(Schema.Record(Schema.String, Schema.Unknown)),
    caller: Caller,
  }),
  /** The MCP answer exactly as Node's server would write it. */
  success: Schema.Union([
    Schema.Struct({ result: Schema.String }),
    Schema.Struct({ error: Schema.Struct({ code: Schema.Number, message: Schema.String }) }),
  ]),
});

const Turn = Rpc.make("worker.turn", {
  payload: Schema.Struct({ threadId: ThreadId, active: Schema.Boolean }),
});

/** The browser profiles one client reports; they count while it stays connected. */
const Profiles = Rpc.make("worker.profiles", {
  payload: Schema.Struct({
    connection: Schema.String,
    report: Schema.NullOr(PreviewReportProfilesInput),
  }),
});

/** Answered here as they are on the socket. */
const previewMethods: ReadonlyArray<string> = [
  WS_METHODS.previewOpen,
  WS_METHODS.previewResize,
  WS_METHODS.previewAdjust,
  WS_METHODS.previewClose,
  WS_METHODS.previewList,
  WS_METHODS.previewClearProfile,
  WS_METHODS.previewReportStatus,
  WS_METHODS.subscribePreviewEvents,
];
type PreviewMethod =
  | typeof WS_METHODS.previewOpen
  | typeof WS_METHODS.previewResize
  | typeof WS_METHODS.previewAdjust
  | typeof WS_METHODS.previewClose
  | typeof WS_METHODS.previewList
  | typeof WS_METHODS.previewClearProfile
  | typeof WS_METHODS.previewReportStatus
  | typeof WS_METHODS.subscribePreviewEvents;

const BrowserWorkerGroup = RpcGroup.make(
  ...([...WsRpcGroup.requests.values()].filter((rpc) =>
    previewMethods.includes(rpc._tag),
  ) as ReadonlyArray<Extract<RpcGroup.Rpcs<typeof WsRpcGroup>, { readonly _tag: PreviewMethod }>>),
  ToolCall,
  Turn,
  Profiles,
  Stream_,
);

const callerShell = (caller: typeof Caller.Type) =>
  caller.thread === "gone"
    ? null
    : ({
        id: caller.threadId,
        providerInstanceId: caller.providerInstanceId,
        runtimeMode: caller.runtimeMode,
        interactionMode: caller.interactionMode,
        activeRunId: caller.thread === "live" ? "run:browser-worker" : null,
        pendingBackgroundTasks: [],
        archivedAt: null,
        deletedAt: null,
      } as unknown as OrchestrationV2ThreadShell);

/** The threads of the calls being answered, as they were when each arrived. */
const callers = new Map<ThreadId, OrchestrationV2ThreadShell | null>();

/** Each calling thread's theme, as it was when the call arrived. */
const themes = new Map<string, HtmlPreviewTheme | undefined>();

const layerViewers = Layer.succeed(ThreadViewers.ThreadViewers, {
  previewTheme: (threadId: string) => themes.get(threadId),
} as unknown as ThreadViewers.ThreadViewers["Service"]);

const layerThreads = Layer.succeed(ThreadManagement.ThreadManagementService, {
  getThreadShell: (threadId: ThreadId) => Effect.succeed(callers.get(threadId) ?? null),
} as unknown as ThreadManagement.ThreadManagementService["Service"]);

const decodeScopes = Schema.decodeUnknownOption(AuthEnvironmentScopes);

/**
 * The stream routes' sign-in, already done by the Rust server: it ends the
 * connection itself when the session does.
 */
const sameSecret = (given: string | undefined, secret: string) => {
  const [a, b] = [Buffer.from(given ?? ""), Buffer.from(secret)];
  return a.length === b.length && NodeCrypto.timingSafeEqual(a, b);
};

const layerStreamAuth = (secret: string) =>
  Layer.merge(
    Layer.succeed(EnvironmentAuth.EnvironmentAuth, {
      authenticateWebSocketUpgrade: (request: { readonly headers: Record<string, string> }) => {
        const scopes = decodeScopes(request.headers[STREAM_SCOPES_HEADER]?.split(" ") ?? []);
        return sameSecret(request.headers[STREAM_SECRET_HEADER], secret) && Option.isSome(scopes)
          ? Effect.succeed({ sessionId: "proxied", scopes: scopes.value })
          : Effect.die("Only the Rust server may open a preview stream here.");
      },
    } as unknown as EnvironmentAuth.EnvironmentAuth["Service"]),
    Layer.succeed(SessionStore.SessionStore, {
      awaitInvalidation: () => Effect.never,
    } as unknown as SessionStore.SessionStore["Service"]),
  );

const layerHandlers = BrowserWorkerGroup.toLayer(
  Effect.gen(function* () {
    const previews = yield* PreviewManager.PreviewManager;
    const browser = yield* ServerBrowser.ServerBrowser;
    const activity = yield* PreviewAgentActivity.PreviewAgentActivity;
    const callTool = yield* McpHttpServer.makeHelperToolCall;
    const turns = new Map<ThreadId, Effect.Effect<void>>();
    const reporters = new Map<
      string,
      { readonly scope: Scope.Closeable; readonly report: ServerBrowser.ProfileReporter }
    >();
    const layerScope = yield* Effect.scope;
    const secret = NodeCrypto.randomBytes(32).toString("base64url");
    let port: number | undefined;
    // Listens once a client wants to see a tab.
    const listen = yield* Effect.cached(
      Layer.buildWithScope(
        HttpRouter.serve(ServerBrowserStream.routeLayer, {
          disableListenLog: true,
          disableLogger: true,
        }).pipe(
          Layer.provide(layerStreamAuth(secret)),
          Layer.provide(Layer.succeed(ServerBrowser.ServerBrowser, browser)),
          Layer.provideMerge(
            NodeHttpServer.layer(() => NodeHttp.createServer(), { host: "127.0.0.1", port: 0 }),
          ),
        ),
        layerScope,
      ).pipe(
        Effect.tap((context) =>
          Effect.sync(() => {
            const { address } = Context.get(context, HttpServer.HttpServer);
            if (address._tag === "InetAddressV4") port = address.port;
          }),
        ),
        Effect.orDie,
      ),
    );

    return {
      [WS_METHODS.previewOpen]: (input) => previews.open(input),
      [WS_METHODS.previewResize]: (input) => previews.resize(input),
      [WS_METHODS.previewAdjust]: (input) => previews.adjust(input),
      [WS_METHODS.previewClose]: (input) => previews.close(input),
      [WS_METHODS.previewList]: (input) => previews.list(input),
      [WS_METHODS.previewClearProfile]: (input) => browser.clearProfile(input.profileId),
      [WS_METHODS.previewReportStatus]: (input) => previews.reportStatus(input),
      [WS_METHODS.subscribePreviewEvents]: () => previews.events,
      "worker.tool": Effect.fn("browserWorker.tool")(function* ({ name, arguments: args, caller }) {
        callers.set(caller.threadId, callerShell(caller));
        themes.set(caller.threadId, caller.theme);
        const invocation: McpInvocationContext.McpInvocationScope = {
          environmentId: caller.environmentId,
          capabilities: new Set(["preview", "orchestration"] as const),
          issuedAt: 0,
          requestNamespace: caller.requestNamespace,
          thread: {
            threadId: caller.threadId,
            providerSessionId: caller.providerSessionId,
            providerInstanceId: caller.providerInstanceId,
          },
          client: undefined,
        };
        return yield* callTool({ name, arguments: args }, invocation);
      }),
      "worker.stream": Effect.fn("browserWorker.stream")(function* () {
        yield* listen;
        if (port === undefined) return yield* Effect.die("The preview stream has no port.");
        return { port, secret };
      }),
      "worker.turn": Effect.fn("browserWorker.turn")(function* ({ threadId, active }) {
        const end = turns.get(threadId);
        if (active && !end) turns.set(threadId, yield* activity.begin(threadId));
        if (!active && end) {
          turns.delete(threadId);
          yield* end;
        }
      }),
      "worker.profiles": Effect.fn("browserWorker.profiles")(function* ({ connection, report }) {
        let reporter = reporters.get(connection);
        if (report === null) {
          reporters.delete(connection);
          if (reporter) yield* Scope.close(reporter.scope, Exit.void);
          return;
        }
        if (!reporter) {
          const scope = yield* Scope.fork(layerScope);
          reporter = {
            scope,
            report: yield* browser.profileReporter.pipe(Scope.provide(scope)),
          };
          reporters.set(connection, reporter);
        }
        yield* reporter.report(report);
      }),
    };
  }),
);

const ownStdio = (desktop: Queue.Queue<Uint8Array>) =>
  Layer.effect(
    Stdio.Stdio,
    Effect.gen(function* () {
      const stdio = yield* Stdio.Stdio;
      const encoder = new TextEncoder();
      return Stdio.make({
        ...stdio,
        stdin: stdio.stdin.pipe(
          Stream.decodeText(),
          Stream.splitLines,
          Stream.filterEffect((line) =>
            line.startsWith(DESKTOP_LINE)
              ? Queue.offer(desktop, encoder.encode(`${line.slice(1)}\n`)).pipe(Effect.as(false))
              : Effect.succeed(true),
          ),
          Stream.map((line) => encoder.encode(`${line}\n`)),
        ),
      });
    }),
  ).pipe(Layer.provide(NodeStdio.layer));

const layerDesktop = (desktop: Queue.Queue<Uint8Array> | undefined) =>
  desktop === undefined
    ? DesktopBrowserChannel.layer
    : Layer.effect(
        DesktopBrowserChannel.DesktopBrowserChannel,
        DesktopBrowserChannel.makeFromInput(Stream.fromQueue(desktop), (line) =>
          Effect.sync(() => void process.stdout.write(`${DESKTOP_LINE}${line}`)),
        ),
      );

/** Runs until the server that started it closes its standard input. */
export function runBrowserWorker(options: {
  readonly baseDir: string;
  readonly stateDir: string;
  readonly environmentId: string;
  readonly mode: ServerMode;
  /** Whether a desktop app's browser is at the other end of this server. */
  readonly desktop: boolean;
}) {
  // Anything logged goes to stderr; stdout is the protocol.
  console.log = console.error;
  console.info = console.error;
  console.debug = console.error;

  const environmentId = EnvironmentId.make(options.environmentId);
  const desktop = options.desktop ? Effect.runSync(Queue.unbounded<Uint8Array>()) : undefined;
  const layerBrowser = Layer.mergeAll(
    McpHttpServer.layerPreviewToolkit,
    McpHttpServer.layerPreviewControlsRegistration,
    McpHttpServer.layerHtmlToolkit,
  ).pipe(
    Layer.provideMerge(McpHttpServer.layerInProcessMcpServer),
    Layer.provideMerge(ServerBrowser.layer),
    Layer.provideMerge(layerThreads),
    Layer.provideMerge(
      Layer.mergeAll(
        PreviewManager.layer,
        PreviewAutomationBroker.layer,
        PreviewBrowser.layer,
        PreviewAgentActivity.layer,
        layerViewers,
        McpProviderSessions.layer,
        layerDesktop(desktop),
        Layer.succeed(ServerEnvironment.ServerEnvironment, {
          getEnvironmentId: Effect.succeed(environmentId),
        } as unknown as ServerEnvironment.ServerEnvironment["Service"]),
      ),
    ),
    Layer.provideMerge(layerWorkerConfig(options)),
    Layer.provideMerge(
      Layer.mergeAll(FetchHttpClient.layer, EffectNodeCrypto.layer, NodeServices.layer),
    ),
  );
  const server = RpcServer.layer(BrowserWorkerGroup, {
    disableTracing: true,
    disableFatalDefects: true,
  }).pipe(
    Layer.provide(layerHandlers),
    Layer.provide(Layer.succeed(RpcScopeAuthorization, (effect) => effect)),
    Layer.provide(RpcServer.layerProtocolStdio({ onStdinEnd: "interrupt" })),
    Layer.provide(RpcSerialization.layerNdjson),
    Layer.provide(layerBrowser),
    Layer.provide(desktop ? ownStdio(desktop) : NodeStdio.layer),
  );
  const parentGone = Effect.callback<void>((resume) => {
    const done = () => resume(Effect.void);
    process.stdin.once("end", done);
    process.stdin.once("close", done);
  });
  NodeRuntime.runMain(Effect.raceFirst(Layer.launch(server), parentGone));
}
