/**
 * The English cleanup tagger as a helper of the Rust server, until it is
 * ported: one JSON request per input line, one reply per output line. The
 * server that started it closes its input to end it.
 */
import * as NodeReadline from "node:readline";

import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as ManagedRuntime from "effect/ManagedRuntime";
import * as Schema from "effect/Schema";
import { FetchHttpClient } from "effect/http";

import * as ServerConfig from "../../config.ts";
import * as CleanupTagger from "./CleanupTagger.ts";

const decodeRequest = Schema.decodeUnknownOption(
  Schema.fromJsonString(
    Schema.Union([
      Schema.Struct({
        id: Schema.Number,
        text: Schema.String,
        asr: Schema.Literals(["parakeet", "qwen3"]),
        terms: Schema.Array(Schema.String),
      }),
      Schema.Struct({ release: Schema.Literal(true) }),
    ]),
  ),
);

export function runCleanupWorker(options: { readonly stateDir: string }) {
  // Anything logged goes to stderr; stdout is the protocol.
  console.log = console.error;
  console.info = console.error;
  console.debug = console.error;

  const runtime = ManagedRuntime.make(
    CleanupTagger.layer.pipe(
      Layer.provide(FetchHttpClient.layer),
      // The tagger reads only the state folder.
      Layer.provide(
        Layer.succeed(ServerConfig.ServerConfig, {
          stateDir: options.stateDir,
        } as ServerConfig.ServerConfig["Service"]),
      ),
      Layer.provide(NodeServices.layer),
    ),
  );
  const lines = NodeReadline.createInterface({ input: process.stdin });
  lines.on("line", (line) => {
    const request = decodeRequest(line);
    if (request._tag === "None") return;
    const message = request.value;
    const answer = Effect.gen(function* () {
      const tagger = yield* CleanupTagger.SpeechCleanupTagger;
      if ("release" in message) {
        yield* tagger.release;
        return undefined;
      }
      return { id: message.id, cleaned: (yield* tagger.clean(message)) ?? null };
    });
    void runtime.runPromise(answer).then((reply) => {
      if (reply) process.stdout.write(`${JSON.stringify(reply)}\n`);
    });
  });
  lines.on("close", () => {
    void runtime.dispose().finally(() => process.exit(0));
  });
}
