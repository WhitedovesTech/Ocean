import { DesktopServerProgramSchema, DesktopServerProgramStateSchema } from "@ocean/contracts";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";

import * as DesktopLifecycle from "../../app/DesktopLifecycle.ts";
import { readServerProgram } from "../../app/serverProgram.ts";
import * as DesktopAppSettings from "../../settings/DesktopAppSettings.ts";
import * as IpcChannels from "../channels.ts";
import * as DesktopIpc from "../DesktopIpc.ts";

const current = Effect.gen(function* () {
  const settings = yield* DesktopAppSettings.DesktopAppSettings;
  return yield* readServerProgram((yield* settings.get).serverProgram);
});

export const getServerProgramState = DesktopIpc.makeIpcMethod({
  channel: IpcChannels.GET_SERVER_PROGRAM_STATE_CHANNEL,
  payload: Schema.Void,
  result: DesktopServerProgramStateSchema,
  handler: Effect.fn("desktop.ipc.serverProgram.getState")(function* () {
    return yield* current;
  }),
});

export const setServerProgram = DesktopIpc.makeIpcMethod({
  channel: IpcChannels.SET_SERVER_PROGRAM_CHANNEL,
  payload: DesktopServerProgramSchema,
  result: DesktopServerProgramStateSchema,
  handler: Effect.fn("desktop.ipc.serverProgram.set")(function* (program) {
    const settings = yield* DesktopAppSettings.DesktopAppSettings;
    const before = yield* current;
    if (before.forced || !before.available) return before;
    yield* settings.setServerProgram(program);
    const after = yield* current;
    if (after.program !== before.program) {
      const lifecycle = yield* DesktopLifecycle.DesktopLifecycle;
      yield* lifecycle.relaunch(`serverProgram=${program}`);
    }
    return after;
  }),
});
