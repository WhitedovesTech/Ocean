import { CloudSpeechError, type SpeechStreamText } from "@ocean/contracts";
import * as Clock from "effect/Clock";
import * as Deferred from "effect/Deferred";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Queue from "effect/Queue";
import * as Schema from "effect/Schema";

const MODEL = "gemini-transcribe-live-1";
const ADDRESS =
  "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
// After the audio ends, this much silence means the transcript is complete. A phrase that
// still waits for its final text gets longer.
const SETTLED_MS = 1_500;
const UNSETTLED_MS = 5_000;
const FINISH_MS = 15_000;
// 100 ms of 16 kHz PCM16, the documented chunk size.
const CHUNK_BYTES = 3_200;

const Transcription = Schema.optionalKey(
  Schema.Struct({ text: Schema.optionalKey(Schema.String) }),
);
const LiveMessage = Schema.Struct({
  setupComplete: Schema.optionalKey(Schema.Unknown),
  goAway: Schema.optionalKey(Schema.Unknown),
  error: Schema.optionalKey(Schema.Struct({ code: Schema.optionalKey(Schema.Number) })),
  serverContent: Schema.optionalKey(
    Schema.Struct({
      inputTranscription: Transcription,
      interimInputTranscription: Transcription,
      turnComplete: Schema.optionalKey(Schema.Boolean),
      generationComplete: Schema.optionalKey(Schema.Boolean),
    }),
  ),
});
const decodeMessage = Schema.decodeUnknownOption(Schema.fromJsonString(LiveMessage));

// Chinese, Japanese and full-width text runs on without spaces.
const UNSPACED = /[\u3000-\u9fff\uf900-\ufaff\uff00-\uffef]/;
const join = (left: string, right: string) =>
  !left ||
  !right ||
  /\s$/.test(left) ||
  /^[\s.,!?;:%)\]}]/.test(right) ||
  UNSPACED.test(left.slice(-1)) ||
  UNSPACED.test(right[0]!)
    ? left + right
    : `${left} ${right}`;

/** The reason behind a close. Google's own text is never kept: it can describe the key. */
function closeReason(code: number, text: string, goingAway: boolean): CloudSpeechError["reason"] {
  const reason = text.toLowerCase();
  if (/quota|exhausted|rate limit|429/.test(reason)) return "rate-limit";
  if (/api[ _]key|credential|permission|authenticat/.test(reason)) return "rejected-key";
  if (code === 1008 && reason.includes("model")) return "model-unavailable";
  if (goingAway || /duration|deadline|inactivity/.test(reason)) return "session-ended";
  return "unavailable";
}

/**
 * One live transcription: https://ai.google.dev/gemini-api/docs/live-api/live-transcribe.
 * The key travels in the address, as documented, so no error here carries a cause.
 */
export const openGeminiLive = Effect.fn("GeminiLive.open")(function* (input: {
  readonly key: string;
  readonly language: string;
  readonly vocabulary: ReadonlyArray<string>;
  readonly address?: string;
}) {
  const failure = (reason: CloudSpeechError["reason"]) =>
    new CloudSpeechError({ provider: "gemini", reason });
  const ready = yield* Deferred.make<void>();
  const ended = yield* Deferred.make<never, CloudSpeechError>();
  // True when the message closed a turn.
  const heard = yield* Queue.unbounded<boolean>();
  let words: SpeechStreamText = { committed: "", tentative: "" };
  let goingAway = false;
  const end = (reason: CloudSpeechError["reason"]) => {
    Deferred.doneUnsafe(ended, Effect.fail(failure(reason)));
  };

  const socket = yield* Effect.acquireRelease(
    Effect.try({
      try: () =>
        new WebSocket(`${input.address ?? ADDRESS}?${new URLSearchParams({ key: input.key })}`),
      catch: () => failure("unavailable"),
    }),
    (open) => Effect.sync(() => open.close()),
  );
  socket.binaryType = "arraybuffer";
  const send = (message: unknown) => socket.send(JSON.stringify(message));
  socket.addEventListener("open", () =>
    send({
      setup: {
        model: `models/${MODEL}`,
        generationConfig: { responseModalities: ["TEXT"] },
        inputAudioTranscription: {
          languageCodes: input.language === "auto" ? [] : [input.language],
          ...(input.vocabulary.length > 0 ? { customVocabulary: input.vocabulary } : {}),
        },
      },
    }),
  );
  socket.addEventListener("error", () => end("unavailable"));
  socket.addEventListener("close", ({ code, reason }) => end(closeReason(code, reason, goingAway)));
  socket.addEventListener("message", ({ data }) => {
    // The service sends its JSON in text and in binary frames.
    const message = Option.getOrUndefined(
      decodeMessage(data instanceof ArrayBuffer ? new TextDecoder().decode(data) : data),
    );
    if (!message) return end("unavailable");
    if (message.error) {
      const { code } = message.error;
      return end(
        code === 401 || code === 403 ? "rejected-key" : code === 429 ? "rate-limit" : "unavailable",
      );
    }
    if (message.goAway !== undefined) goingAway = true;
    if (message.setupComplete !== undefined) Deferred.doneUnsafe(ready, Effect.void);
    const content = message.serverContent;
    const final = content?.inputTranscription?.text;
    if (final !== undefined) words = { committed: join(words.committed, final), tentative: "" };
    const interim = content?.interimInputTranscription?.text;
    if (interim !== undefined) words = { ...words, tentative: interim };
    Queue.offerUnsafe(
      heard,
      content?.turnComplete === true || content?.generationComplete === true,
    );
  });

  const failed = Deferred.await(ended);
  yield* Deferred.await(ready).pipe(
    Effect.raceFirst(failed),
    Effect.timeoutOrElse({
      duration: "10 seconds",
      orElse: () => Effect.fail(failure("unavailable")),
    }),
  );

  const settle = Effect.gen(function* () {
    const deadline = (yield* Clock.currentTimeMillis) + FINISH_MS;
    while (true) {
      const left = deadline - (yield* Clock.currentTimeMillis);
      const quiet = Math.min(left, words.tentative ? UNSETTLED_MS : SETTLED_MS);
      if (quiet <= 0) return;
      const turn = yield* Queue.take(heard).pipe(Effect.timeoutOption(quiet));
      if (Option.isNone(turn) || (turn.value && !words.tentative)) return;
    }
  });

  return {
    words: () => words,
    /** Everything received, also from a session that ended early. */
    text: () => join(words.committed, words.tentative).trim(),
    /** Fails when Google ends the session, which it may do at any moment. */
    ended: failed,
    audio: Effect.fn("GeminiLive.audio")(function* (pcm16: Uint8Array) {
      if (yield* Deferred.isDone(ended)) return yield* failed;
      for (let start = 0; start < pcm16.byteLength; start += CHUNK_BYTES) {
        const data = Buffer.from(pcm16.subarray(start, start + CHUNK_BYTES)).toString("base64");
        send({ realtimeInput: { audio: { data, mimeType: "audio/pcm;rate=16000" } } });
      }
    }),
    finish: Effect.gen(function* () {
      if (yield* Deferred.isDone(ended)) return yield* failed;
      // Only what arrives from here on can tell that the last words are in.
      yield* Queue.clear(heard);
      send({ realtimeInput: { audioStreamEnd: true } });
      yield* settle.pipe(Effect.raceFirst(failed));
    }).pipe(Effect.withSpan("GeminiLive.finish")),
  };
});
