import {
  ServerPrepareTriageError,
  type ServerPrepareTriageInput,
  type ServerPrepareTriageResult,
} from "@ocean/contracts";
import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

export const TRIAGE_DISABLED_MESSAGE =
  "Triage is disabled in Ocean because the source repository is private and upstream issue filing is turned off.";

/** Disabled in Ocean: never clones upstream source or prepares upstream issue reports. */
export class TriageService extends Context.Service<
  TriageService,
  {
    readonly prepare: (
      input: ServerPrepareTriageInput,
    ) => Effect.Effect<ServerPrepareTriageResult, ServerPrepareTriageError>;
    readonly drain: Effect.Effect<void>;
  }
>()("@ocean/server/triage/TriageService") {}

export const layer = Layer.succeed(
  TriageService,
  TriageService.of({
    prepare: Effect.fn("TriageService.prepare")(() =>
      Effect.fail(new ServerPrepareTriageError({ cause: new Error(TRIAGE_DISABLED_MESSAGE) })),
    ),
    drain: Effect.void,
  }),
);
