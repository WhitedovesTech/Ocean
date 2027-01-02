import * as NodeHttpServer from "@effect/platform-node/NodeHttpServer";
import { expect, it } from "@effect/vitest";
import { DEFAULT_SPEECH_TRANSCRIPTION_OPTIONS, SpeechStreamEvent } from "@ocean/contracts";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import type * as NetAddress from "effect/net/NetAddress";
import * as Schema from "effect/Schema";
import * as Socket from "effect/socket/Socket";
import { HttpRouter, HttpServer, HttpServerRequest, HttpServerResponse } from "effect/http";
import { openGeminiLive } from "./geminiLive.ts";
import { runSpeechSocket } from "./stream.ts";

const decodeSent = Schema.decodeUnknownSync(Schema.fromJsonString(Schema.Unknown));
const decodeEvent = Schema.decodeUnknownSync(Schema.fromJsonString(SpeechStreamEvent));

/** Google's side of a session: what it answers depends on the key. */
const google = Effect.fn("test.google")(function* (sent: unknown[]) {
  const request = yield* HttpServerRequest.HttpServerRequest;
  const key = new URL(request.url, "http://google").searchParams.get("key");
  const socket = yield* request.upgrade;
  const writer = yield* socket.writer;
  const reader = yield* socket.reader;
  const answer = (message: unknown) =>
    writer.write(new TextEncoder().encode(JSON.stringify(message)));
  const said = (content: unknown) => answer({ serverContent: content });
  yield* Effect.gen(function* () {
    while (true) {
      for (const frame of yield* reader.pull) {
        const message = decodeSent(frame) as {
          setup?: unknown;
          realtimeInput?: { audio?: unknown };
        };
        sent.push(message);
        if (message.setup) {
          if (key === "bad key")
            yield* writer.write(new Socket.CloseEvent(1007, "API key not valid."));
          else yield* answer({ setupComplete: {} });
        } else if (message.realtimeInput?.audio) {
          if (sent.length > 2) continue;
          yield* said({ interimInputTranscription: { text: "hel" } });
          yield* said({ inputTranscription: { text: "Hello oh shun." } });
          yield* said({ interimInputTranscription: { text: "and" } });
          if (key === "quota")
            yield* writer.write(new Socket.CloseEvent(1011, "Resource has been exhausted."));
        } else {
          yield* said({ inputTranscription: { text: "And bye." } });
          yield* said({ turnComplete: true });
        }
      }
    }
  }).pipe(Effect.ignore);
});

const record = Effect.fn("test.record")(function* (key: string) {
  const sent: unknown[] = [];
  let origin = "";
  const routes = Layer.mergeAll(
    HttpRouter.add(
      "GET",
      "/google",
      google(sent).pipe(Effect.scoped, Effect.as(HttpServerResponse.empty())),
    ),
    HttpRouter.add(
      "GET",
      "/ws/voice",
      Effect.gen(function* () {
        const socket = yield* (yield* HttpServerRequest.HttpServerRequest).upgrade;
        yield* runSpeechSocket(
          socket,
          { startStream: () => Effect.die("the local model was not asked for") },
          {
            startStream: () =>
              openGeminiLive({
                key,
                language: "en",
                vocabulary: ["Ocean"],
                address: `${origin}/google`,
              }).pipe(
                Effect.map((live) => ({
                  text: live.text,
                  ended: live.ended,
                  finish: live.finish.pipe(Effect.map(live.text)),
                  feed: (pcm: Uint8Array) =>
                    live.audio(pcm).pipe(Effect.as({ revision: 1, text: live.words() })),
                })),
              ),
          },
        ).pipe(Effect.scoped);
        return HttpServerResponse.empty();
      }),
    ),
  );
  yield* Layer.build(HttpRouter.serve(routes, { disableLogger: true, disableListenLog: true }));
  const address = (yield* HttpServer.HttpServer).address as NetAddress.InetAddress;
  origin = `ws://${address._tag === "InetAddressV6" ? "[::1]" : "127.0.0.1"}:${address.port}`;
  const events: SpeechStreamEvent[] = [];
  yield* Effect.callback<void>((resume) => {
    const client = new WebSocket(`${origin}/ws/voice`);
    client.addEventListener("open", () =>
      client.send(
        JSON.stringify({
          type: "start",
          options: DEFAULT_SPEECH_TRANSCRIPTION_OPTIONS,
          audioEncoding: "pcm16",
          provider: "gemini",
        }),
      ),
    );
    client.addEventListener("message", ({ data }) => {
      const event = decodeEvent(data);
      events.push(event);
      if (event.type === "ready") client.send(new Uint8Array(3_202));
      if (event.type === "update" && key === "good")
        client.send(JSON.stringify({ type: "finish" }));
    });
    client.addEventListener("close", () => resume(Effect.void));
  });
  return { events, sent };
});

it.live("streams a recording to Gemini and returns its words", () =>
  Effect.gen(function* () {
    const { events, sent } = yield* record("good");
    expect(events.at(-1)).toEqual({ type: "finished", text: "Hello oh shun. And bye." });
    expect(sent[0]).toMatchObject({
      setup: {
        model: "models/gemini-transcribe-live-1",
        inputAudioTranscription: { languageCodes: ["en"], customVocabulary: ["Ocean"] },
      },
    });
    // 3,202 bytes make one full chunk and a rest, then the end of the audio.
    expect(sent).toHaveLength(4);
  }).pipe(Effect.scoped, Effect.provide(NodeHttpServer.layerTest)),
);

it.live.each([
  { key: "bad key", reason: "rejected this API key", text: undefined },
  { key: "quota", reason: "reached a usage limit", text: "Hello oh shun. and" },
])("says why Gemini stopped for a $key and keeps the words", ({ key, reason, text }) =>
  Effect.gen(function* () {
    const last = (yield* record(key)).events.at(-1);
    expect(last).toMatchObject({ type: "error", message: expect.stringContaining(reason) });
    expect(last && "text" in last ? last.text : undefined).toBe(text);
  }).pipe(Effect.scoped, Effect.provide(NodeHttpServer.layerTest)),
);
