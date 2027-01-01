// The device service alone, run as a helper of the Rust server until that server
// has its own. It answers the same requests with the same schemas over stdio,
// and starts nothing else of this server. Permissions are checked before a
// request is passed here; the process listens on no port.
//
import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeRuntime from "@effect/platform-node/NodeRuntime";
import * as NodeServices from "@effect/platform-node/NodeServices";
import {
  DeviceError,
  DeviceHostId,
  DeviceId,
  RpcScopeAuthorization,
  ThreadId,
  WS_METHODS,
  WsRpcGroup,
} from "@ocean/contracts";
import * as NetService from "@ocean/shared/Net";
import * as Effect from "effect/Effect";
import * as Base64 from "effect/encoding/Base64";
import * as Layer from "effect/Layer";
import * as Path from "effect/Path";
import * as Schema from "effect/Schema";
import * as OtelEnvironment from "@ocean/shared/otelEnvironment";
import { DEFAULT_SIGNAL_EXPORT } from "@ocean/shared/observability";
import { FetchHttpClient } from "effect/http";
import * as Rpc from "effect/rpc/Rpc";
import * as RpcGroup from "effect/rpc/RpcGroup";
import * as RpcSerialization from "effect/rpc/RpcSerialization";
import * as RpcServer from "effect/rpc/RpcServer";

import * as ServerSecretStore from "../auth/ServerSecretStore.ts";
import {
  helperCallerFields,
  helperCallerShell,
  helperInvocation,
  helperToolAnswer,
  helperToolArguments,
} from "../mcp/helperToolCall.ts";
import * as ServerConfig from "../config.ts";
import * as ManagedPolicy from "../policy/ManagedPolicy.ts";
import * as SqlitePersistence from "../persistence/Sqlite.ts";
import * as ProcessRunner from "../processRunner.ts";
import type * as ThreadManagement from "../orchestration-v2/ThreadManagementService.ts";
import type * as ProjectService from "../project/ProjectService.ts";
import * as ServerSettings from "../serverSettings.ts";
import * as DeviceService from "./DeviceService.ts";

const HostRequest = Schema.Struct({ hostId: Schema.optionalKey(Schema.String) });

/** Where the running hub takes a proxied request, for the server's own proxy. */
const HubTarget = Rpc.make("worker.hub", {
  payload: Schema.Struct({
    ...HostRequest.fields,
    path: Schema.String,
    search: Schema.String,
  }),
  success: Schema.Union([
    Schema.Struct({ status: Schema.Literals(["not-running", "not-found"]) }),
    Schema.Struct({
      status: Schema.Literal("ready"),
      hostId: DeviceHostId,
      url: Schema.String,
      headers: Schema.Record(Schema.String, Schema.String),
      protocols: Schema.Array(Schema.String),
    }),
  ]),
});

const HubScreenshot = Rpc.make("worker.screenshot", {
  payload: Schema.Struct({ ...HostRequest.fields, deviceId: DeviceId }),
  success: Schema.Struct({ png: Schema.String }),
  error: DeviceError,
});

/** A thread holding a device, as far as `device_open` reads it. */
const Holder = Schema.Struct({
  id: ThreadId,
  title: Schema.String,
  activeRunId: Schema.NullOr(Schema.String),
  pendingBackgroundTasks: Schema.Array(Schema.Unknown),
});

/** One of the agent's device tools. */
const ToolCall = Rpc.make("worker.tool", {
  payload: Schema.Struct({
    name: Schema.String,
    arguments: helperToolArguments,
    caller: Schema.Struct(helperCallerFields),
    /** Whether this chat's agent may use devices. */
    deviceAccess: Schema.Boolean,
    workspaceRoot: Schema.optional(Schema.String),
    /** A holder that was deleted is left out. */
    holders: Schema.Array(Holder),
  }),
  success: helperToolAnswer,
});

const deviceRpcs = [...WsRpcGroup.requests.values()].filter(
  (rpc) => rpc._tag.startsWith("device.") || rpc._tag === WS_METHODS.subscribeDeviceState,
);
const DeviceWorkerGroup = RpcGroup.make(
  ...(deviceRpcs as ReadonlyArray<
    Extract<
      RpcGroup.Rpcs<typeof WsRpcGroup>,
      { readonly _tag: `device.${string}` | typeof WS_METHODS.subscribeDeviceState }
    >
  >),
  HubTarget,
  HubScreenshot,
  ToolCall,
);

const layerHandlers = DeviceWorkerGroup.toLayer(
  Effect.gen(function* () {
    const devices = yield* DeviceService.DeviceService;
    const threads = new Map<string, unknown>();
    const scope = yield* Effect.scope;
    const config = yield* ServerConfig.ServerConfig;
    // The MCP server is loaded at the first tool call: the device panel needs none of it.
    const tools = yield* Effect.cached(
      Effect.gen(function* () {
        const [McpHttpServer, threadModule, projectModule] = yield* Effect.promise(() =>
          Promise.all([
            import("../mcp/McpHttpServer.ts"),
            import("../orchestration-v2/ThreadManagementService.ts"),
            import("../project/ProjectService.ts"),
          ]),
        );
        const context = yield* Layer.buildWithScope(
          McpHttpServer.layerDeviceToolkit.pipe(
            Layer.provideMerge(McpHttpServer.layerInProcessMcpServer),
            Layer.provide(
              Layer.succeed(threadModule.ThreadManagementService, {
                getThreadShell: (id: string) => Effect.succeed(threads.get(id) ?? null),
              } as unknown as ThreadManagement.ThreadManagementService["Service"]),
            ),
            // The workspace folder comes with the call, on the thread.
            Layer.provide(
              Layer.succeed(projectModule.ProjectService, {
                getById: () => Effect.succeedNone,
              } as unknown as ProjectService.ProjectService["Service"]),
            ),
            Layer.provide(Layer.succeed(DeviceService.DeviceService, devices)),
            Layer.provide(Layer.succeed(ServerConfig.ServerConfig, config)),
          ),
          scope,
        );
        return yield* McpHttpServer.makeHelperToolCall.pipe(Effect.provide(context));
      }),
    );
    return {
      "worker.tool": Effect.fn("deviceWorker.tool")(function* (call) {
        for (const holder of call.holders) threads.set(holder.id, { ...holder, deletedAt: null });
        const shell = helperCallerShell(call.caller);
        threads.set(
          call.caller.threadId,
          shell === null ? null : { ...shell, worktreePath: call.workspaceRoot ?? null },
        );
        const answer = yield* (yield* tools)(
          { name: call.name, arguments: call.arguments },
          helperInvocation(
            call.caller,
            call.deviceAccess ? ["device", "orchestration"] : ["orchestration"],
          ),
        );
        return answer;
      }),
      [WS_METHODS.deviceConfigure]: (input) => devices.configure(input),
      [WS_METHODS.deviceTestHost]: (input) => devices.testHost(input),
      [WS_METHODS.deviceEasAccount]: (input) => devices.easAccount(input),
      [WS_METHODS.deviceSimlockIdentity]: (input) => devices.simlockIdentity(input),
      [WS_METHODS.deviceList]: (input) =>
        input.inspectOnly && !input.updateTool
          ? devices.inspect
          : input.updateTool
            ? devices.updateTool(input.updateTool)
            : input.retryHostId
              ? devices.retryHost(input.retryHostId)
              : devices.list,
      [WS_METHODS.deviceOpen]: (input, { headers }) =>
        devices.open(input, { workspaceRoot: headers["x-ocean-workspace-root"] }),
      [WS_METHODS.deviceClose]: (input) => devices.close(input),
      [WS_METHODS.deviceShutdown]: (input) => devices.shutdown(input),
      [WS_METHODS.deviceDetail]: (input) => devices.detail(input),
      [WS_METHODS.deviceAction]: (input) => devices.action(input),
      [WS_METHODS.subscribeDeviceState]: () => DeviceService.stateStream(devices),
      "worker.hub": Effect.fn("deviceWorker.hub")(function* ({ hostId, path, search }) {
        const ready = yield* devices.currentReadiness(
          hostId === undefined ? undefined : DeviceHostId.make(hostId),
        );
        if (!ready) return { status: "not-running" as const };
        const routed = ready.upstream
          ? yield* ready.upstream(path, new URLSearchParams(search))
          : undefined;
        if (routed === null) {
          // As the Node server's proxy: a host that ends devices itself may
          // still list a session it no longer routes.
          if (ready.devices.endsDevices) yield* devices.retryHost(ready.hostId).pipe(Effect.ignore);
          return { status: "not-found" as const };
        }
        return {
          status: "ready" as const,
          hostId: ready.hostId,
          url: routed?.url ?? `${ready.hub.origin}${path}${search ? `?${search}` : ""}`,
          headers:
            routed?.headers ??
            (ready.hub.token === undefined ? {} : { authorization: `Bearer ${ready.hub.token}` }),
          protocols: routed?.protocols ?? [],
        };
      }),
      "worker.screenshot": ({ hostId, deviceId }) =>
        devices
          .screenshot({
            hostId: hostId === undefined ? undefined : DeviceHostId.make(hostId),
            deviceId,
          })
          .pipe(Effect.map(({ png }) => ({ png: Base64.encode(png) }))),
    };
  }),
);

/** The paths a helper of the Rust server needs, and nothing that opens a port. */
export const layerWorkerConfig = (options: {
  readonly baseDir: string;
  readonly stateDir: string;
  readonly mode?: ServerConfig.RuntimeMode;
}) =>
  Layer.effect(
    ServerConfig.ServerConfig,
    Effect.gen(function* () {
      const path = yield* Path.Path;
      const derived = yield* ServerConfig.deriveServerPaths(options.baseDir, undefined);
      // The server that started this may keep its state outside `userdata`.
      const stateDir = options.stateDir;
      return ServerConfig.make({
        logLevel: "Error",
        traceMinLevel: "Info",
        traceTimingEnabled: false,
        traceBatchWindowMs: 200,
        traceMaxBytes: 10 * 1024 * 1024,
        traceMaxFiles: 10,
        otlpTracesUrl: undefined,
        otlpMetricsUrl: undefined,
        otlpLogsUrl: undefined,
        otlpTracesExport: DEFAULT_SIGNAL_EXPORT,
        otlpMetricsExport: DEFAULT_SIGNAL_EXPORT,
        otlpLogsExport: DEFAULT_SIGNAL_EXPORT,
        otelEnvironment: OtelEnvironment.none,
        cwd: process.cwd(),
        baseDir: options.baseDir,
        ...derived,
        stateDir,
        attachmentsDir: path.join(stateDir, "attachments"),
        browserArtifactsDir: path.join(stateDir, "browser-artifacts"),
        settingsPath: path.join(stateDir, "settings.json"),
        secretsDir: path.join(stateDir, "secrets"),
        logsDir: path.join(stateDir, "logs"),
        mode: options.mode ?? "web",
        autoBootstrapProjectFromCwd: false,
        logWebSocketEvents: false,
        tailscaleServeEnabled: false,
        tailscaleServePort: 443,
        port: 0,
        host: undefined,
        desktopBootstrapToken: undefined,
        desktopTelemetryFd: undefined,
        desktopTelemetryControlFd: undefined,
        desktopBrowserFd: undefined,
        desktopBrowserControlFd: undefined,
        resourceMonitorPath: undefined,
        staticDir: undefined,
        devUrl: undefined,
        devAllowedOrigins: [],
        noBrowser: true,
        startupPresentation: "browser",
      });
    }),
  );

/** Runs until the server that started it closes its standard input. */
export function runDeviceWorker(options: { readonly baseDir: string; readonly stateDir: string }) {
  // Anything logged goes to stderr; stdout is the protocol.
  console.log = console.error;
  console.info = console.error;
  console.debug = console.error;

  const layerSettings = ServerSettings.layer.pipe(
    Layer.provide(ServerSecretStore.layer),
    Layer.provideMerge(ManagedPolicy.layer),
    Layer.provideMerge(SqlitePersistence.layerMemory),
  );
  const layerDevices = DeviceService.layer.pipe(
    Layer.provideMerge(
      Layer.effectDiscard(
        Effect.gen(function* () {
          yield* (yield* ServerSettings.ServerSettingsService).start;
        }),
      ),
    ),
    Layer.provideMerge(layerSettings),
    Layer.provide(ProcessRunner.layer),
    Layer.provide(NetService.layer),
    Layer.provide(FetchHttpClient.layer),
    Layer.provideMerge(layerWorkerConfig(options)),
  );
  const server = RpcServer.layer(DeviceWorkerGroup, {
    disableTracing: true,
    disableFatalDefects: true,
  }).pipe(
    Layer.provide(layerHandlers),
    Layer.provide(Layer.succeed(RpcScopeAuthorization, (effect) => effect)),
    Layer.provide(RpcServer.layerProtocolStdio({ onStdinEnd: "interrupt" })),
    Layer.provide(RpcSerialization.layerNdjson),
    Layer.provide(layerDevices),
    Layer.provide(NodeCrypto.layer),
    Layer.provide(NodeServices.layer),
  );
  const parentGone = Effect.callback<void>((resume) => {
    const done = () => resume(Effect.void);
    process.stdin.once("end", done);
    process.stdin.once("close", done);
  });
  NodeRuntime.runMain(Effect.raceFirst(Layer.launch(server), parentGone));
}
