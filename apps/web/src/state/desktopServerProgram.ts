import type { DesktopServerProgramState } from "@ocean/contracts";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { Atom } from "effect/reactivity";

class DesktopServerProgramLoadError extends Schema.TaggedError<DesktopServerProgramLoadError>()(
  "DesktopServerProgramLoadError",
  { cause: Schema.Defect() },
) {}

/** `null` outside the desktop app, or in one without the choice. */
export const desktopServerProgramAtom = Atom.make(
  Effect.tryPromise({
    try: async (): Promise<DesktopServerProgramState | null> =>
      (await window.desktopBridge?.getServerProgramState?.()) ?? null,
    catch: (cause) => new DesktopServerProgramLoadError({ cause }),
  }),
).pipe(Atom.withLabel("desktop:server-program:load"));
