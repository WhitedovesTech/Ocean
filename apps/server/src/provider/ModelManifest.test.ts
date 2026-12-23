import { assert, describe, it } from "@effect/vitest";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import { HttpClient, HttpClientResponse } from "effect/http";

import * as ModelManifest from "./ModelManifest.ts";

describe("ModelManifest service", () => {
  it.effect("uses the bundled manifest only and never fetches remotely", () => {
    let fetchCount = 0;
    const httpClient = Layer.succeed(
      HttpClient.HttpClient,
      HttpClient.make((request) => {
        fetchCount += 1;
        return Effect.succeed(HttpClientResponse.fromWeb(request, Response.json({})));
      }),
    );

    return Effect.gen(function* () {
      const service = yield* ModelManifest.make;
      assert.deepStrictEqual(yield* service.current, ModelManifest.BUNDLED_MODEL_MANIFEST);
      assert.deepStrictEqual(yield* service.refresh, ModelManifest.BUNDLED_MODEL_MANIFEST);
      assert.deepStrictEqual(yield* service.forceRefresh, ModelManifest.BUNDLED_MODEL_MANIFEST);
      assert.deepStrictEqual(yield* service.refreshOnDemand, ModelManifest.BUNDLED_MODEL_MANIFEST);
      yield* service.refreshInBackground;
      assert.strictEqual(fetchCount, 0);
    }).pipe(Effect.provide(httpClient));
  });
});
