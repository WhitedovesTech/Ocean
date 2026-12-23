import { expect, it } from "@effect/vitest";
import { ServerNpmReleaseError } from "@ocean/contracts";
import * as Effect from "effect/Effect";
import { HttpClient, HttpClientResponse } from "effect/http";
import * as Result from "effect/Result";

import * as ManagedPolicy from "../policy/ManagedPolicy.ts";
import * as ReleaseLookup from "./releaseLookup.ts";

const releases = JSON.stringify([
  { tag_name: "v1.2.4", prerelease: true },
  { tag_name: "v1.2.5-nightly.20260912.7" },
  { tag_name: "v1.2.3" },
]);

const makeService = (requests: Array<string>, status: () => number = () => 200) =>
  ReleaseLookup.make().pipe(
    Effect.provideService(
      HttpClient.HttpClient,
      HttpClient.make((request) => {
        requests.push(request.url);
        return Effect.succeed(
          HttpClientResponse.fromWeb(request, new Response(releases, { status: status() })),
        );
      }),
    ),
    Effect.provide(ManagedPolicy.layerTest()),
  );

// Ocean has no package on npm: the `ocean` package there is Ocean's.
it.effect("answers each track from Ocean's GitHub releases only", () =>
  Effect.gen(function* () {
    const requests: Array<string> = [];
    const service = yield* makeService(requests);

    expect(yield* service.get({ spec: "latest" })).toEqual({ version: "1.2.3" });
    expect(yield* service.get({ spec: "nightly" })).toEqual({
      version: "1.2.5-nightly.20260912.7",
    });
    expect(yield* service.get({ spec: "latest" })).toEqual({ version: "1.2.3" });
    expect(requests).toHaveLength(2);
    for (const url of requests) {
      expect(url).toContain("api.github.com/repos/WhitedovesTech/Release_Harness/releases");
    }
    const exact = yield* Effect.result(service.get({ spec: "1.2.3" }));
    expect(Result.isFailure(exact)).toBe(true);
    expect(requests).toHaveLength(2);
  }),
);

it.effect("reports a failed lookup and tries again next time", () =>
  Effect.gen(function* () {
    let status = 500;
    const service = yield* makeService([], () => status);

    const failed = yield* Effect.result(service.get({ spec: "latest" }));
    expect(Result.isFailure(failed)).toBe(true);
    if (Result.isFailure(failed)) expect(failed.failure).toBeInstanceOf(ServerNpmReleaseError);
    status = 200;
    expect(yield* service.get({ spec: "latest" })).toEqual({ version: "1.2.3" });
  }),
);
