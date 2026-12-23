import {
  ServerNpmReleaseError,
  ServerNpmReleaseInput,
  type ServerNpmRelease,
} from "@ocean/contracts";
import * as HostProcess from "@ocean/shared/HostProcess";
import * as Cache from "effect/Cache";
import * as Context from "effect/Context";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";
import { HttpClient } from "effect/http";

import { resolveMirrorVersion, resolveNewestVersion } from "../cli/update.ts";
import * as ManagedPolicy from "../policy/ManagedPolicy.ts";
import { managedUpdateMirror } from "../policy/managedUpdates.ts";

const decodeInput = Schema.decodeUnknownEffect(ServerNpmReleaseInput);

/**
 * Answers `server.getNpmRelease`, whose wire name is older than Ocean: the newest release on a
 * track, from Ocean's GitHub releases or the mirror a managed policy names. Nothing comes from npm.
 */
export class ReleaseLookup extends Context.Service<
  ReleaseLookup,
  {
    readonly get: (
      input: ServerNpmReleaseInput,
    ) => Effect.Effect<ServerNpmRelease | null, ServerNpmReleaseError>;
  }
>()("@ocean/server/cloud/releaseLookup") {}

export const make = Effect.fn("ReleaseLookup.make")(function* () {
  const policy = yield* ManagedPolicy.ManagedPolicy;
  const httpClient = yield* HttpClient.HttpClient;
  const platform = yield* HostProcess.Platform;
  const arch = yield* HostProcess.Architecture;
  const mirror = managedUpdateMirror(policy.document);
  const cache = yield* Cache.makeWith(
    (channel: "latest" | "nightly") => {
      const releaseChannel = channel === "latest" ? "stable" : "nightly";
      return (
        mirror === undefined
          ? resolveNewestVersion(releaseChannel)
          : resolveMirrorVersion(mirror, releaseChannel)
      ).pipe(
        Effect.provideService(HttpClient.HttpClient, httpClient),
        Effect.provideService(HostProcess.Platform, platform),
        Effect.provideService(HostProcess.Architecture, arch),
        Effect.map((version) => ({ version })),
        Effect.mapError((error) => new ServerNpmReleaseError({ reason: error.message })),
      );
    },
    {
      capacity: 2,
      timeToLive: (exit) => (Exit.isSuccess(exit) ? Duration.minutes(1) : Duration.zero),
    },
  );
  return ReleaseLookup.of({
    get: Effect.fn("ReleaseLookup.get")(function* (input) {
      const { spec } = yield* decodeInput(input).pipe(
        Effect.mapError(
          // oxlint-disable-next-line ocean/require-error-cause -- RPC wire error with no cause field; the reason already names the invalid input
          () => new ServerNpmReleaseError({ reason: "Invalid release version or track." }),
        ),
      );
      if (spec !== "latest" && spec !== "nightly") {
        return yield* new ServerNpmReleaseError({
          reason: "Only a release track can be looked up.",
        });
      }
      return yield* Cache.get(cache, spec);
    }),
  });
});

export const layer = Layer.effect(ReleaseLookup, make());
