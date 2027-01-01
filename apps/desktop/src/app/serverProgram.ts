import type { DesktopServerProgram, DesktopServerProgramState } from "@ocean/contracts";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Option from "effect/Option";

import * as DesktopEnvironment from "./DesktopEnvironment.ts";

/** The server an install runs until its user chooses one. */
const DEFAULT_SERVER_PROGRAM: DesktopServerProgram = "rust";

/**
 * The server to start: `OCEAN_SERVER_PROGRAM` when set, else the choice made in
 * Settings. The choice is offered only where this build ships the Rust server.
 */
export const readServerProgram = Effect.fn("desktop.serverProgram.read")(function* (
  chosen: DesktopServerProgram | null,
): Effect.fn.Return<
  DesktopServerProgramState,
  never,
  DesktopEnvironment.DesktopEnvironment | FileSystem.FileSystem
> {
  const environment = yield* DesktopEnvironment.DesktopEnvironment;
  const fileSystem = yield* FileSystem.FileSystem;
  const available =
    environment.rustServerSupported &&
    (yield* fileSystem.exists(environment.rustServerPath).pipe(Effect.orElseSucceed(() => false)));
  const program = Option.match(environment.serverProgramOverride, {
    onSome: (forced) => (environment.rustServerSupported ? forced : "node"),
    onNone: () => (available ? (chosen ?? DEFAULT_SERVER_PROGRAM) : "node"),
  });
  return { available, program, forced: Option.isSome(environment.serverProgramOverride) };
});
