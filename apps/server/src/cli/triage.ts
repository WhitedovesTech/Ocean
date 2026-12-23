import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { Command } from "effect/cli";

import { TRIAGE_DISABLED_MESSAGE } from "../triage/TriageService.ts";

export class TriageDisabledError extends Schema.TaggedError<TriageDisabledError>()(
  "TriageDisabledError",
  {},
) {
  override get message(): string {
    return TRIAGE_DISABLED_MESSAGE;
  }
}

export const triageCommand = Command.make("triage").pipe(
  Command.withDescription("Disabled in Ocean."),
  Command.withHandler(() => Effect.fail(new TriageDisabledError({}))),
);
