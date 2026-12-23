import { ThreadId } from "@ocean/contracts";
import { expect } from "e2e";
import * as Effect from "effect/Effect";
import * as Stream from "effect/Stream";

import { OCEAN_HOME } from "../e2e.config.ts";
import { makeState, rpcClient, runPromise, test, WEB } from "./ocean.ts";

test(
  "Opening a failed worktree thread shows checkout details",
  WEB,
  async ({ ocean, app, browser, screen }) => {
    const project = await ocean.project("failed-checkout", {
      "ocean.json": JSON.stringify({ worktreeSparsePatternsPath: "missing-patterns.txt" }),
    });
    await runPromise(
      Effect.gen(function* () {
        const client = yield* rpcClient(OCEAN_HOME, app.baseUrl);
        yield* client.subscribeServerConfig({}).pipe(
          Stream.filter((event) => {
            const providers =
              event.type === "snapshot"
                ? event.config.providers
                : event.type === "providerStatuses"
                  ? event.payload.providers
                  : [];
            return providers.some(
              (provider) =>
                provider.instanceId === "devReplay" &&
                provider.models.some((model) => model.slug === "showcase"),
            );
          }),
          Stream.runHead,
        );
      }).pipe(Effect.scoped, Effect.timeout("30 seconds")),
    );
    const { stdout } = await runPromise(
      makeState(OCEAN_HOME).cli(
        [
          "thread",
          "start",
          project,
          "Review the demo",
          "--worktree",
          "main",
          "--provider",
          "devReplay",
          "--model",
          "showcase",
          "--wait",
          "--json",
        ],
        [1],
      ),
    );
    const thread = JSON.parse(stdout) as { threadId: string };
    const snapshot = await runPromise(
      Effect.gen(function* () {
        const client = yield* rpcClient(OCEAN_HOME, app.baseUrl);
        return yield* client
          .subscribeWorktreeSetup({ threadId: ThreadId.make(thread.threadId) })
          .pipe(Stream.runHead);
      }).pipe(Effect.scoped),
    );
    if (
      snapshot._tag !== "Some" ||
      snapshot.value?.phase !== "failed" ||
      snapshot.value.worktreePath !== null
    ) {
      throw new Error("The checkout did not fail before Ocean recorded a worktree");
    }
    await ocean.open(thread);
    await screen.getByRole("button", "Retry", { exact: true }).waitFor();
    await app.screenshot("checkout-failure-on-open");
    await expect(
      browser.locator(
        '[data-worktree-setup-stage="checkout"][data-worktree-setup-status="failed"]',
      ),
    ).toBeVisible();
  },
);
