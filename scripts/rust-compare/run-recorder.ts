// Records what Node's orchestrator does in a replay run, for compare-runs.ts:
// the inputs of each step and every commit, in order. Nothing of Node is
// changed or copied: services are wrapped as their layers are built.
// oxlint-disable effecttsgo/any-unknown-in-error-context, ocean/prefer-effect-fn, effecttsgo/effect-fn-opportunity, effecttsgo/global-json-in-effect -- Standalone CLI comparison harness that wraps services of any shape.
import {
  OrchestrationV2Checkpoint,
  OrchestrationV2DomainEvent,
  OrchestrationV2Notification,
  OrchestrationV2ProviderSession,
  OrchestrationV2ProviderThread,
} from "@ocean/contracts";
import * as Context from "effect/Context";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";

import { ProviderAdapterEvent } from "../../packages/provider-core/src/server/ProviderAdapter.ts";
import * as CommandReceiptStore from "../../apps/server/src/orchestration-v2/CommandReceiptStore.ts";
import * as CheckpointService from "../../apps/server/src/orchestration-v2/CheckpointService.ts";
import * as CheckpointCaptureService from "../../apps/server/src/orchestration-v2/CheckpointCaptureService.ts";
import * as CheckpointRollbackService from "../../apps/server/src/orchestration-v2/CheckpointRollbackService.ts";
import * as EventSink from "../../apps/server/src/orchestration-v2/EventSink.ts";
import * as Orchestrator from "../../apps/server/src/orchestration-v2/Orchestrator.ts";
import * as ProviderEventIngestor from "../../apps/server/src/orchestration-v2/ProviderEventIngestor.ts";
import * as ProviderSessionManager from "../../apps/server/src/orchestration-v2/ProviderSessionManager.ts";
import * as ProviderTurnStartService from "../../apps/server/src/orchestration-v2/ProviderTurnStartService.ts";
import * as RuntimePolicy from "../../apps/server/src/orchestration-v2/RuntimePolicy.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";

/** Who is writing: set by a tap around a service call, inherited by its fibers. */
export interface Marker {
  /** Its place among the entries, which its commits name. */
  id?: number;
  readonly kind:
    | "command"
    /** An event a run's loop read from its provider session, before any routing. */
    | "event"
    | "ingest"
    | "turnStart"
    | "sessionOpen"
    | "checkpointCapture"
    | "rollback";
  data: Record<string, unknown>;
}

export interface Commit {
  readonly kind: "commit";
  /** The kind of the step writing, or `server` for a write no tap surrounds. */
  readonly origin: Marker["kind"] | "server" | "sessionManager" | "finalize";
  readonly marker?: number;
  readonly method: string;
  /** Where its first event is in the event log. */
  readonly sequence?: number;
  readonly events: unknown[];
  readonly effects: unknown[];
  readonly commandId?: string;
  readonly commandType?: string;
  readonly threadId?: string;
  readonly acceptedAt?: string;
}

export type Entry = Marker | Commit;

export interface Recording {
  readonly entries: Entry[];
  cwd?: string;
}

const Origin = Context.Reference<Marker | undefined>("rust-compare/Origin", {
  defaultValue: () => undefined,
});

const encoder = <S extends Schema.Top>(schema: S) => {
  const encode = Schema.encodeUnknownSync(Schema.toCodecJson(schema) as never);
  return (value: unknown) => encode(value) as Record<string, unknown>;
};
const encodeEvent = encoder(OrchestrationV2DomainEvent);
const encodeNotification = encoder(OrchestrationV2Notification);
/**
 * Commands the server sends itself have no exported schema. Their times need
 * encoding, and a notification's source has a different shape on the wire.
 */
const encodeCommand = (command: unknown) => {
  const encoded = JSON.parse(
    JSON.stringify(command, function (this: Record<string, unknown>, key, value: unknown) {
      const given = this[key];
      return DateTime.isDateTime(given) ? DateTime.formatIso(given) : value;
    }),
  ) as Record<string, unknown>;
  const notification = (command as Record<string, unknown>)["notification"];
  if (notification !== undefined) {
    encoded["notification"] = withoutUndefined(notification, encodeNotification(notification));
  }
  return encoded;
};
/** The JSON codec writes `null` for a key that holds `undefined`; leave such keys out. */
function withoutUndefined(original: unknown, encoded: unknown): unknown {
  if (Array.isArray(encoded)) {
    return encoded.map((item, index) => withoutUndefined((original as unknown[])[index], item));
  }
  if (encoded === null || typeof encoded !== "object") return encoded;
  const given = original as Record<string, unknown>;
  return Object.fromEntries(
    Object.entries(encoded)
      // Keys the codec adds, such as a source's legacy shape, stay.
      .filter(([key]) => !(key in given && given[key] === undefined))
      .map(([key, value]) => [key, withoutUndefined(given[key], value)]),
  );
}
const encodeAdapterEventAsIs = encoder(ProviderAdapterEvent);
const encodeAdapterEvent = (event: unknown) =>
  withoutUndefined(event, encodeAdapterEventAsIs(event));
const encodeSession = encoder(OrchestrationV2ProviderSession);
const encodeCheckpoint = encoder(OrchestrationV2Checkpoint);
const encodeProviderThread = encoder(OrchestrationV2ProviderThread);

let current: Recording = { entries: [] };
let databasePath = "";

const mark = <A, E, R>(marker: Marker, effect: Effect.Effect<A, E, R>) =>
  Effect.suspend(() => {
    marker.id = current.entries.length;
    current.entries.push(marker);
    return Effect.provideService(effect, Origin, marker);
  });

/** Wraps one service of a built layer. */
const tapping =
  <I, S>(tag: Context.Key<I, S>, wrap: (service: S) => S) =>
  (context: Context.Context<unknown>) =>
    Context.add(context, tag, wrap(Context.get(context as Context.Context<I>, tag)));

type AnyMethod = (...args: unknown[]) => Effect.Effect<unknown, unknown, unknown>;

const overriding = <S>(
  service: S,
  methods: Record<string, (original: AnyMethod) => unknown>,
): S => {
  const wrapped = { ...(service as Record<string, unknown>) };
  for (const [name, wrap] of Object.entries(methods)) {
    wrapped[name] = wrap(wrapped[name] as AnyMethod);
  }
  return wrapped as S;
};

interface Written {
  readonly storedEvents?: ReadonlyArray<{ readonly event: unknown }>;
  readonly receipt?: unknown;
}

const WRITES = [
  "write",
  "writeWithEffects",
  "writeIfRunCurrent",
  "writeIfProviderThreadOwner",
  "writeIfProviderThreadUnchanged",
  "writeIfSubagentUnchanged",
  "writeIfTurnItemUnchanged",
  "writeIfRuntimeRequestUnchanged",
  "writeIfThreadUnchanged",
  "commitCommand",
] as const;

const record = (method: string, input: unknown, result: unknown) =>
  Effect.gen(function* () {
    const marker = yield* Origin;
    const origin = marker?.kind ?? "server";
    // A command that stored its receipt was taken up, even with no events.
    // Its sequence says where among the other writes it came.
    if (method === "commitCommand" && marker?.kind === "command") {
      marker.data["receipt"] = true;
      marker.data["receiptSequence"] = (
        result as { readonly receipt?: { readonly resultSequence?: number } }
      ).receipt?.resultSequence;
    }
    const written = result as Written | ReadonlyArray<{ readonly event: unknown }> | undefined;
    const stored = Array.isArray(written)
      ? written
      : ((written as Written | undefined)?.storedEvents ?? []);
    const given = input as {
      readonly effects?: ReadonlyArray<unknown>;
      readonly commandId?: string;
      readonly commandType?: string;
      readonly threadId?: string;
      readonly acceptedAt?: DateTime.Utc;
    };
    const effects = stored.length === 0 && method !== "commitCommand" ? [] : (given.effects ?? []);
    if (stored.length === 0 && effects.length === 0) return;
    const events = stored.map((entry) => encodeEvent((entry as { event: unknown }).event));
    // The session manager also writes from its own fibers, such as on release.
    const sessionOnly =
      events.length > 0 &&
      events.every((event) => String(event["type"]).startsWith("provider-session."));
    // The turn start's fiber also runs the run, and settles it at the end.
    const settles =
      (origin === "turnStart" || origin === "event") &&
      events.some(
        (event) =>
          event["type"] === "run.updated" &&
          ["completed", "failed", "interrupted", "cancelled"].includes(
            String((event["payload"] as { status?: string }).status),
          ),
      );
    const sequence = (stored[0] as { sequence?: number } | undefined)?.sequence;
    current.entries.push({
      kind: "commit",
      ...(sequence === undefined ? {} : { sequence }),
      origin: origin === "server" && sessionOnly ? "sessionManager" : settles ? "finalize" : origin,
      ...(marker?.id === undefined ? {} : { marker: marker.id }),
      method,
      events,
      effects: JSON.parse(JSON.stringify(effects)) as unknown[],
      ...(given.commandId === undefined ? {} : { commandId: given.commandId }),
      ...(given.commandType === undefined
        ? {}
        : {
            commandType: given.commandType,
            threadId: given.threadId!,
            acceptedAt: DateTime.formatIso(given.acceptedAt!),
          }),
    });
  });

/** The session each turn start opened: its state can move on before the start writes it. */
const opened = new WeakMap<Marker, Session>();

/**
 * With `RUST_COMPARE_TURN_COMPLETES`, the loop is told an interrupted turn
 * completed: the provider finished while the Stop was still waiting.
 */
function completedInstead<E extends { readonly type: string }>(event: E): E {
  if (process.env["RUST_COMPARE_TURN_COMPLETES"] !== "1") return event;
  const given = event as E & { status?: string; providerTurn?: { status?: string } };
  if (given.type === "turn.terminal" && given.status === "interrupted") {
    return { ...given, status: "completed" };
  }
  if (given.type === "provider_turn.updated" && given.providerTurn?.status === "interrupted") {
    return { ...given, providerTurn: { ...given.providerTurn, status: "completed" } };
  }
  return event;
}

const tapSink = tapping(EventSink.EventSinkV2, (sink) => {
  const methods: Record<string, (original: AnyMethod) => unknown> = {};
  for (const name of WRITES) {
    if (!(name in (sink as unknown as Record<string, unknown>))) continue;
    methods[name] = (original) => (input: unknown) =>
      Effect.gen(function* () {
        const marker = yield* Origin;
        const session = marker === undefined ? undefined : opened.get(marker);
        if (marker !== undefined && session !== undefined) {
          marker.data["providerSession"] = encodeSession(session.providerSession);
          opened.delete(marker);
        }
        // A write that reached the database is always recorded, even if the
        // replay ends on it.
        return yield* original(input).pipe(
          Effect.tap((result) => record(name, input, result)),
          Effect.uninterruptible,
        );
      });
  }
  // Each event of a run's loop, which the loop inherits its turn start's marker for.
  methods["consumeProviderEvents"] =
    (original) =>
    (source: unknown, process: unknown, ...rest: ReadonlyArray<unknown>) =>
      (original as (...args: ReadonlyArray<unknown>) => Effect.Effect<unknown>)(
        source,
        (given: { readonly type: string }) =>
          Effect.gen(function* () {
            const caller = yield* Origin;
            const event = completedInstead(given);
            const handle = (process as (event: unknown) => Effect.Effect<unknown>)(event);
            if (caller?.kind !== "turnStart") return yield* handle;
            const data = {
              runId: caller.data["runId"],
              now: DateTime.toEpochMillis(yield* DateTime.now),
              event: event.type === "idle_flush" ? event : encodeAdapterEvent(event),
            };
            return yield* mark({ kind: "event", data }, handle);
          }),
        ...rest,
      );
  return overriding(sink, methods);
});

const tapOrchestrator = tapping(Orchestrator.OrchestratorV2, (orchestrator) =>
  overriding(orchestrator, {
    dispatch: (dispatch) => (command: unknown) => {
      const data: Record<string, unknown> = { command: encodeCommand(command) };
      // Proof that a dispatch the replay cuts off leaves no receipt: stall the
      // one the effect worker sends after a Stop, so the replay ends first.
      const stall =
        process.env["RUST_COMPARE_STALL_SETTLE"] === "1" &&
        (command as { type?: string }).type === "thread.background-work.settle";
      return mark(
        { kind: "command", data },
        (stall ? Effect.never : dispatch(command)).pipe(
          // Node never took the command up, so Rust must not either.
          Effect.onInterrupt(() =>
            Effect.sync(() => {
              data["interrupted"] = true;
            }),
          ),
        ),
      );
    },
  }),
);

/** A command that stored no events writes its receipt on its own. */
const tapReceipts = tapping(CommandReceiptStore.CommandReceiptStoreV2, (receipts) =>
  overriding(receipts, {
    insertIfAbsent: (insert) => (receipt: unknown) =>
      insert(receipt).pipe(
        Effect.tap((inserted) =>
          Effect.gen(function* () {
            const marker = yield* Origin;
            if (inserted !== true || marker?.kind !== "command") return;
            marker.data["receipt"] = true;
            marker.data["receiptSequence"] = (receipt as { resultSequence: number }).resultSequence;
          }),
        ),
        Effect.uninterruptible,
      ),
  }),
);

const tapIngestor = tapping(ProviderEventIngestor.ProviderEventIngestorV2, (ingestor) =>
  overriding(ingestor, {
    ingestNormalized: (ingest) => (input: unknown) => {
      const { event, analyticsContext: _, ...rest } = input as Record<string, unknown>;
      return Effect.flatMap(Origin, (caller) =>
        // The run's loop stores its events itself; only other writers are steps.
        caller?.kind === "event"
          ? ingest(input)
          : mark(
              {
                kind: "ingest",
                data: { input: { ...rest, event: encodeAdapterEvent(event) } },
              },
              ingest(input),
            ),
      );
    },
  }),
);

const tapTurnStart = tapping(ProviderTurnStartService.ProviderTurnStartServiceV2, (service) =>
  overriding(service, {
    start: (start) => (input: unknown) =>
      mark({ kind: "turnStart", data: { ...(input as object) } }, start(input)),
  }),
);

type Session = {
  readonly driver: string;
  readonly reportsSteerAcceptance?: boolean;
  readonly providerSession: unknown;
  readonly ensureThread: AnyMethod;
};

/** What the turn start reads from the session it opens, and which sessions a command found. */
const tapSessions = tapping(ProviderSessionManager.ProviderSessionManagerV2, (manager) =>
  overriding(manager, {
    get: (get) => (sessionId: unknown) =>
      get(sessionId).pipe(
        Effect.tap((found) =>
          Effect.gen(function* () {
            const marker = yield* Origin;
            if (marker?.kind !== "command" || !Option.isSome(found as Option.Option<unknown>)) {
              return;
            }
            const session = (found as Option.Some<Session>).value;
            marker.data["liveSessions"] ??= [];
            (marker.data["liveSessions"] as unknown[]).push({
              id: sessionId,
              reportsSteerAcceptance: session.reportsSteerAcceptance === true,
            });
          }),
        ),
      ),
    open: (open) => (input: unknown) =>
      Effect.gen(function* () {
        const caller = yield* Origin;
        const session = (yield* mark({ kind: "sessionOpen", data: {} }, open(input))) as Session;
        // The provider thread the provider answers a rewind with.
        if (caller?.kind === "rollback") {
          const rewinding = Object.create(session) as Record<string, unknown>;
          const rollback = (session as unknown as Record<string, AnyMethod>)["rollbackThread"]!;
          rewinding["rollbackThread"] = (request: unknown) =>
            rollback.call(session, request).pipe(
              Effect.tap((snapshot) =>
                Effect.sync(() => {
                  caller.data["snapshot"] = encodeProviderThread(
                    (snapshot as { providerThread: unknown }).providerThread,
                  );
                }),
              ),
            );
          return rewinding as unknown as Session;
        }
        if (caller?.kind !== "turnStart") return session;
        caller.data["driver"] = session.driver;
        caller.data["reportsSteerAcceptance"] = session.reportsSteerAcceptance === true;
        caller.data["providerSession"] = encodeSession(session.providerSession);
        opened.set(caller, session);
        // Every way the turn start can get its provider thread from the session.
        const loaded = (method: AnyMethod) => (request: unknown) =>
          method.call(session, request).pipe(
            Effect.tap((providerThread) =>
              Effect.sync(() => {
                caller.data["providerThread"] = encodeProviderThread(providerThread);
              }),
            ),
          );
        const wrapped = Object.create(session) as Record<string, unknown>;
        for (const name of ["ensureThread", "resumeThread", "forkThread"]) {
          const method = (session as unknown as Record<string, unknown>)[name];
          if (typeof method === "function") wrapped[name] = loaded(method as AnyMethod);
        }
        return wrapped as unknown as Session;
      }),
  }),
);

const tapCapture = tapping(CheckpointCaptureService.CheckpointCaptureServiceV2, (service) =>
  overriding(service, {
    execute: (execute) => (input: unknown) =>
      mark(
        {
          kind: "checkpointCapture",
          data: { ...(input as object), materialized: [], repositories: [] },
        },
        execute(input),
      ),
  }),
);

const tapRollback = tapping(CheckpointRollbackService.CheckpointRollbackServiceV2, (service) =>
  overriding(service, {
    execute: (execute) => (input: unknown) =>
      mark({ kind: "rollback", data: { ...(input as object) } }, execute(input)),
  }),
);

/** Git's results inside a capture. A baseline taken as a turn starts writes nothing. */
const tapCheckpoints = tapping(CheckpointService.CheckpointServiceV2, (service) => {
  const inCapture =
    (keep: (data: Marker["data"], result: unknown) => void) =>
    (original: AnyMethod) =>
    (input: unknown) =>
      original(input).pipe(
        Effect.tap((result) =>
          Effect.gen(function* () {
            const marker = yield* Origin;
            if (marker?.kind === "checkpointCapture") keep(marker.data, result);
          }),
        ),
      );
  return overriding(service, {
    materializeBaselineCheckpoint: inCapture((data, result) => {
      (data["materialized"] as unknown[]).push(encodeCheckpoint(result));
    }),
    capture: inCapture((data, result) => {
      data["checkpoint"] = encodeCheckpoint(result);
    }),
    captureRepository: inCapture((data, result) => {
      if (Option.isSome(result as Option.Option<unknown>)) {
        (data["repositories"] as unknown[]).push(true);
      }
    }),
  });
});

const tapPolicy = tapping(RuntimePolicy.RuntimePolicyV2, (policy) =>
  overriding(policy, {
    resolve: (resolve) => (input: unknown) =>
      resolve(input).pipe(
        Effect.tap((resolved) =>
          Effect.sync(() => {
            const { cwd } = resolved as { readonly cwd?: string };
            if (cwd !== undefined) current.cwd ??= cwd;
          }),
        ),
      ),
  }),
);

type Build = (memoMap: Layer.MemoMap, scope: unknown) => Effect.Effect<Context.Context<unknown>>;

/**
 * Every layer is built through a memo map. Wrap the map's method once: the
 * replay harness then builds the same graph with the taps in it.
 */
export function installTaps(): void {
  const prototype = Object.getPrototypeOf(Layer.makeMemoMapUnsafe()) as {
    getOrElseMemoize: (layer: unknown, scope: unknown, build: Build) => unknown;
  };
  const original = prototype.getOrElseMemoize;
  const taps = new Map<unknown, (context: Context.Context<unknown>) => Context.Context<unknown>>([
    [EventSink.layerFromStores, tapSink],
    [Orchestrator.layer, tapOrchestrator],
    [CommandReceiptStore.layer, tapReceipts],
    [CommandReceiptStore.layerFromApplicationReceipts, tapReceipts],
    [ProviderEventIngestor.layer, tapIngestor],
    [ProviderTurnStartService.layer, tapTurnStart],
    [ProviderSessionManager.layer, tapSessions],
    [CheckpointCaptureService.layer, tapCapture],
    [CheckpointRollbackService.layer, tapRollback],
    [CheckpointService.layer, tapCheckpoints],
    [RuntimePolicy.layerEnforcingCeiling, tapPolicy],
  ]);
  prototype.getOrElseMemoize = function (layer, scope, build) {
    const tap = taps.get(layer);
    // The harness keeps its database in memory; put it in a file to read it afterwards.
    const chosen: Build =
      layer === SqlitePersistence.layerMemory
        ? (((memoMap, buildScope) =>
            Layer.buildWithMemoMap(
              SqlitePersistence.layerFromPath(databasePath) as never,
              memoMap,
              buildScope as never,
            )) as Build)
        : tap === undefined
          ? build
          : (memoMap, buildScope) => Effect.map(build(memoMap, buildScope), tap);
    return original.call(this, layer, scope, chosen);
  };
}

/**
 * Concurrent writes can return in another order than they were committed. Puts
 * the commits back in the event log's order, leaving the steps where they are.
 */
export function inCommitOrder(recording: Recording): void {
  const slots: number[] = [];
  const commits: Commit[] = [];
  for (const [index, entry] of recording.entries.entries()) {
    if (entry.kind !== "commit" || entry.sequence === undefined) continue;
    slots.push(index);
    commits.push(entry);
  }
  commits.sort((left, right) => left.sequence! - right.sequence!);
  for (const [order, index] of slots.entries()) recording.entries[index] = commits[order]!;
}

/** Starts a recording whose database is written to `path`. */
export function startRecording(path: string): Recording {
  databasePath = path;
  current = { entries: [] };
  return current;
}
