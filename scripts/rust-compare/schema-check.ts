// Reads what a server sends with the schemas the web client reads it with, so a
// field the client needs and the server leaves out fails a comparison even where
// both lists of fields were picked or stripped.
// oxlint-disable effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import {
  OrchestrationV2ShellHttpSnapshot,
  OrchestrationV2ShellResumable,
  OrchestrationV2ThreadBoundedSnapshot,
  OrchestrationV2ThreadDetailSnapshot,
  OrchestrationV2ThreadHistoryPage,
  OrchestrationV2ThreadTranscript,
  ProjectSnapshot,
  WsRpcGroup,
} from "@ocean/contracts";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import * as RpcSchema from "effect/rpc/RpcSchema";

import type { Kind } from "./socket-servers.ts";

type Decode = (value: unknown) => Result.Result<unknown, { readonly message: string }>;

const decoders = new Map<unknown, Decode>();
const decoderOf = (schema: unknown): Decode => {
  let decode = decoders.get(schema);
  if (decode === undefined) {
    decode = Schema.decodeUnknownResult(
      Schema.toCodecJson(schema as Schema.Top) as unknown as Schema.Codec<unknown>,
    );
    decoders.set(schema, decode);
  }
  return decode;
};

/** What did not decode, once for each place, with how often it was seen. */
const failures: Record<Kind, Map<string, number>> = { node: new Map(), rust: new Map() };
let checked = 0;

// A path is the same fault for every row of a list.
const shortened = (message: string) =>
  message
    .replaceAll(/\]\[\d+\]/g, "][n]")
    .replaceAll(/\s+/g, " ")
    .slice(0, 700);

function check(kind: Kind, what: string, schema: unknown, value: unknown) {
  checked += 1;
  const result = decoderOf(schema)(value);
  if (Result.isSuccess(result)) return;
  const found = `${what}: ${shortened(result.failure.message)}`;
  failures[kind].set(found, (failures[kind].get(found) ?? 0) + 1);
}

interface Method {
  readonly successSchema: Schema.Top;
  readonly errorSchema: Schema.Top;
}
const methods = WsRpcGroup.requests as unknown as ReadonlyMap<string, Method>;

const streamOf = (method: Method) =>
  RpcSchema.isStreamSchema(method.successSchema)
    ? (method.successSchema as unknown as { success: Schema.Top; error: Schema.Top })
    : undefined;

/** One value a subscription sent. */
export function checkChunk(kind: Kind, tag: string, value: unknown) {
  const method = methods.get(tag);
  const stream = method && streamOf(method);
  if (stream) check(kind, `${tag} event`, stream.success, value);
}

/** How a request ended: its result, or the error it failed with. */
export function checkExit(kind: Kind, tag: string, exit: unknown) {
  const method = methods.get(tag);
  if (!method) return;
  const { _tag, value, cause } = exit as {
    _tag: string;
    value?: unknown;
    cause?: ReadonlyArray<{ _tag: string; error?: unknown }>;
  };
  const stream = streamOf(method);
  if (_tag === "Success") {
    if (!stream) check(kind, `${tag} result`, method.successSchema, value);
    return;
  }
  for (const part of cause ?? []) {
    if (part._tag !== "Fail") continue;
    check(kind, `${tag} error`, stream ? stream.error : method.errorSchema, part.error);
  }
}

const ROUTES: ReadonlyArray<readonly [RegExp, string, Schema.Top]> = [
  [
    /^\/api\/orchestration\/shell$/,
    "HTTP shell snapshot",
    Schema.Union([OrchestrationV2ShellHttpSnapshot, OrchestrationV2ShellResumable]),
  ],
  [
    /^\/api\/orchestration\/threads\/[^/]+$/,
    "HTTP thread snapshot",
    OrchestrationV2ThreadDetailSnapshot,
  ],
  [
    /^\/api\/orchestration\/threads\/[^/]+\/transcript$/,
    "HTTP thread transcript",
    OrchestrationV2ThreadTranscript,
  ],
  [
    /^\/api\/orchestration\/threads\/[^/]+\/bounded$/,
    "HTTP bounded thread snapshot",
    OrchestrationV2ThreadBoundedSnapshot,
  ],
  [
    /^\/api\/orchestration\/threads\/[^/]+\/history$/,
    "HTTP thread history page",
    OrchestrationV2ThreadHistoryPage,
  ],
  [/^\/api\/projects$/, "HTTP projects", ProjectSnapshot],
];

const servers = new Map<string, Kind>();

/** A server whose HTTP answers are read as well. */
export function watchServer(kind: Kind, port: number) {
  servers.set(String(port), kind);
}

const realFetch = globalThis.fetch;
globalThis.fetch = async (input, init) => {
  const response = await realFetch(input, init);
  const url = new URL(input instanceof Request ? input.url : input);
  const kind = servers.get(url.port);
  const route = ROUTES.find(([pattern]) => pattern.test(url.pathname));
  const method = init?.method ?? (input instanceof Request ? input.method : "GET");
  if (kind && route && method === "GET" && response.status === 200) {
    const body = await response.clone().text();
    check(kind, route[1], route[2], JSON.parse(body));
  }
  return response;
};

// A comparison sets its own exit code; a value the client cannot read fails it.
process.on("exit", () => {
  for (const [found, count] of failures.node) console.log(`SCHEMA node too (${count}x) ${found}`);
  for (const [found, count] of failures.rust) console.log(`SCHEMA FAIL (${count}x) ${found}`);
  if (checked > 0) {
    console.log(`Schema check: ${checked} values read, ${failures.rust.size} places failed.`);
  }
  if (failures.rust.size > 0) process.exitCode = 1;
});
