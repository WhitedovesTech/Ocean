#!/usr/bin/env node
// Writes audio files of every format Codex takes, whole and damaged, has Node
// and Rust (`provider_probe audio`) judge each, and prints the differences.
//
//   node scripts/rust-compare/compare-codex-audio.ts --probe <provider_probe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";

import { codexDecodedAudioBytes, isCodexAudio } from "../../apps/server/src/provider/CodexAudio.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const probe = process.argv[process.argv.indexOf("--probe") + 1];
if (!probe) throw new Error("--probe <provider_probe> is required");

const le32 = (value: number) => {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32LE(value);
  return bytes;
};
const be32 = (value: number) => {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32BE(value);
  return bytes;
};
const text = (value: string) => Buffer.from(value, "latin1");

function wav(rate: number, samples: number, riff?: number, data?: number) {
  const fmt = Buffer.concat([
    text("fmt "),
    le32(16),
    Buffer.from([1, 0, 1, 0]),
    le32(rate),
    le32(rate * 2),
    Buffer.from([2, 0, 16, 0]),
  ]);
  const odd = Buffer.concat([text("LIST"), le32(3), Buffer.from([1, 2, 3, 0])]);
  const body = Buffer.concat([
    text("WAVE"),
    fmt,
    odd,
    text("data"),
    le32(data ?? samples * 2),
    Buffer.alloc(samples * 2),
  ]);
  return Buffer.concat([text("RIFF"), le32(riff ?? body.length), body]);
}

/** MPEG frames: `info` picks bitrate and rate, `flags` the version. */
function mp3(count: number, flags = 0xfb, info = 0x90, padding = 413, tag = 0) {
  const frame = Buffer.concat([Buffer.from([0xff, flags, info, 0]), Buffer.alloc(padding)]);
  const frames = Array.from({ length: count }, () => frame);
  const id3 =
    tag === 0
      ? []
      : [
          text("ID3"),
          Buffer.from([3, 0, 0, 0, 0, (tag >> 7) & 0x7f, tag & 0x7f]),
          Buffer.alloc(tag),
        ];
  return Buffer.concat([...id3, ...frames]);
}

function oggPage(flag: number, packet: Buffer) {
  const header = Buffer.concat([text("OggS"), Buffer.from([0, flag]), Buffer.alloc(20)]);
  header[26] = 1;
  return Buffer.concat([header, Buffer.from([packet.length]), packet]);
}
const ogg = (signature: string, second = 0) =>
  Buffer.concat([oggPage(2, text(signature.padEnd(12, "\0"))), oggPage(second, Buffer.alloc(16))]);

const box = (kind: string, ...body: Array<Buffer>) => {
  const inner = Buffer.concat(body);
  return Buffer.concat([be32(inner.length + 8), text(kind), inner]);
};
const handler = (kind: string) => box("hdlr", Buffer.alloc(8), text(kind), Buffer.alloc(12));
const mp4 = (...tracks: Array<string>) =>
  Buffer.concat([
    box("ftyp", text("isom"), Buffer.alloc(8)),
    box("mdat", Buffer.alloc(5000)),
    box("moov", ...tracks.map((kind) => box("trak", box("mdia", handler(kind))))),
  ]);

const element = (id: ReadonlyArray<number>, ...body: Array<Buffer>) => {
  const inner = Buffer.concat(body);
  return Buffer.concat([
    Buffer.from(id),
    Buffer.from([0x40 | (inner.length >> 8), inner.length & 0xff]),
    inner,
  ]);
};
const webm = (...types: Array<number>) =>
  Buffer.concat([
    element([0x1a, 0x45, 0xdf, 0xa3], element([0x42, 0x82], text("webm"))),
    Buffer.from([0x18, 0x53, 0x80, 0x67, 0xff]),
    element(
      [0x16, 0x54, 0xae, 0x6b],
      ...types.map((type) => element([0xae], element([0x83], Buffer.from([type])))),
    ),
  ]);

const whole: Record<string, Buffer> = {
  "wav-8k.wav": wav(8_000, 8_000),
  "wav-44k.wav": wav(44_100, 1_001),
  "wav-streaming.wav": wav(16_000, 500, 0xffffffff, 0),
  "wav-long-data.wav": wav(16_000, 500, undefined, 90_000),
  "wav-short-riff.wav": wav(16_000, 500, 90_000),
  "wav-no-rate.wav": wav(0, 100),
  "mp3-v1.mp3": mp3(20),
  "mp3-tagged.mp3": mp3(20, 0xfb, 0x90, 413, 300),
  "mp3-v2.mp3": mp3(20, 0xf3, 0x90, 257),
  "mp3-v25.mp3": mp3(20, 0xe3, 0x90, 518),
  "mp3-layer2.mp3": mp3(5, 0xfd),
  "mp3-bad-rate.mp3": mp3(5, 0xfb, 0x9c),
  "ogg-opus.ogg": ogg("OpusHead"),
  "ogg-vorbis.ogg": ogg("\x01vorbis"),
  "ogg-flac.ogg": ogg("\x7fFLAC"),
  "ogg-theora.ogg": ogg("\x80theora"),
  "ogg-two-streams.ogg": ogg("OpusHead", 2),
  "m4a-audio.m4a": mp4("soun"),
  "m4a-video.m4a": mp4("vide", "soun"),
  "m4a-text.m4a": mp4("text"),
  "webm-audio.webm": webm(2),
  "webm-video.webm": webm(1, 2),
  "webm-empty.webm": webm(),
};

const files: Record<string, Buffer> = {};
for (const [name, bytes] of Object.entries(whole)) {
  const dot = name.lastIndexOf(".");
  const [stem, extension] = [name.slice(0, dot), name.slice(dot)];
  files[name] = bytes;
  // Cut short, and with one byte changed near the start.
  for (const length of [11, 20, 40, 60, bytes.length >> 1, bytes.length - 1]) {
    files[`${stem}-cut${length}${extension}`] = bytes.subarray(0, length);
  }
  for (const at of [0, 4, 8, 16, 27, 30]) {
    if (at >= bytes.length) continue;
    const changed = Buffer.from(bytes);
    changed[at] = changed[at]! ^ 0x55;
    files[`${stem}-flip${at}${extension}`] = changed;
  }
}

const directory = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "codex-audio-"));
try {
  for (const [name, bytes] of Object.entries(files)) {
    NodeFS.writeFileSync(NodePath.join(directory, name), bytes);
  }
  const rust = JSON.parse(
    NodeChildProcess.execFileSync(probe, ["audio", directory], {
      encoding: "utf8",
      maxBuffer: 1 << 26,
    }),
  ) as Record<string, [boolean, number]>;

  const judge = Effect.fnUntraced(function* (name: string) {
    const fs = yield* FileSystem.FileSystem;
    const path = NodePath.join(directory, name);
    const extension = name.slice(name.lastIndexOf("."));
    const file = yield* fs.open(path);
    const size = Number((yield* file.stat).size);
    const audio = yield* isCodexAudio(file, extension, size).pipe(
      Effect.orElseSucceed(() => false),
    );
    // Node sizes only a file it takes, and treats a failure as not audio.
    const decoded = audio
      ? yield* codexDecodedAudioBytes(yield* fs.open(path), extension, size).pipe(
          Effect.orElseSucceed(() => -1),
        )
      : -1;
    return [audio, decoded] as const;
  });

  let differences = 0;
  let taken = 0;
  for (const name of Object.keys(files)) {
    const [audio, decoded] = await Effect.runPromise(
      judge(name).pipe(Effect.scoped, Effect.provide(NodeServices.layer)),
    );
    const [rustAudio, rustDecoded] = rust[name]!;
    if (audio) taken++;
    if (audio !== rustAudio || (audio && decoded !== rustDecoded)) {
      differences++;
      console.log(`DIFF ${name}: node=[${audio}, ${decoded}] rust=[${rustAudio}, ${rustDecoded}]`);
    }
  }
  console.log(
    `${Object.keys(files).length} files, ${taken} taken as audio by Node, ${differences} differ`,
  );
  process.exitCode = differences === 0 ? 0 : 1;
} finally {
  NodeFS.rmSync(directory, { recursive: true, force: true });
}
