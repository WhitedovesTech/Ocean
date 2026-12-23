// oxlint-disable effecttsgo/node-builtin-import -- exercise the CLI entrypoint directly
import * as NodeChildProcess from "node:child_process";
import * as NodeURL from "node:url";
import * as NodeServices from "@effect/platform-node/NodeServices";
import { it } from "@effect/vitest";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import { Command } from "effect/cli";
import { expect } from "vite-plus/test";

import { triageCommand } from "./triage.ts";

const cliPath = NodeURL.fileURLToPath(new URL("../bin.ts", import.meta.url));

it.live("does not expose triage on the CLI", () =>
  Effect.promise(
    () =>
      new Promise<void>((resolve, reject) => {
        const child = NodeChildProcess.spawn(process.execPath, [cliPath, "triage"], {
          stdio: ["ignore", "pipe", "pipe"],
        });
        child.once("error", reject);
        child.once("close", (code) => {
          expect(code).not.toBe(0);
          resolve();
        });
      }),
  ),
);

it.effect("fails with a disabled error when triageCommand is run directly", () =>
  Effect.gen(function* () {
    const exit = yield* Effect.exit(Command.runWith(triageCommand, { version: "0.0.0" })([]));
    expect(Exit.isFailure(exit)).toBe(true);
  }).pipe(Effect.provide(NodeServices.layer)),
);
