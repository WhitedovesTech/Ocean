import { assert, it } from "@effect/vitest";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";

import * as TriageService from "./TriageService.ts";

it.effect("keeps triage disabled in Ocean", () =>
  Effect.gen(function* () {
    const triage = yield* TriageService.TriageService;
    const exit = yield* Effect.exit(triage.prepare({ client: {} }));
    assert.isTrue(Exit.isFailure(exit));
    yield* triage.drain;
  }).pipe(Effect.provide(TriageService.layer)),
);
