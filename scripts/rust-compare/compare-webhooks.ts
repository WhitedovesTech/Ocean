#!/usr/bin/env node
// Compares what a webhook request becomes: Node's template, filters, signature
// check and redaction against the Rust server's, over generated requests.
//   node scripts/rust-compare/compare-webhooks.ts --probe <webhook_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import type { ScheduledTaskWebhookFilter, ScheduledTaskWebhookSignature } from "@ocean/contracts";
import * as Effect from "effect/Effect";

import { findFailedWebhookFilter } from "../../apps/server/src/scheduledTasks/webhookFilter.ts";
import {
  redactQuery,
  renderWebhookPrompt,
} from "../../apps/server/src/scheduledTasks/webhookTemplate.ts";
import { verifyWebhookSignature } from "../../apps/server/src/scheduledTasks/webhookVerification.ts";

interface Case {
  readonly method: string;
  readonly path: string;
  readonly query: string;
  readonly headers: ReadonlyArray<readonly [string, string]>;
  readonly bodyText: string;
  readonly template: string;
  readonly filters: ReadonlyArray<ScheduledTaskWebhookFilter>;
  readonly signature: ScheduledTaskWebhookSignature;
  readonly secret: string;
}

let state = 0x2545f491;
const next = (below: number) => {
  state ^= state << 13;
  state ^= state >>> 17;
  state ^= state << 5;
  return (state >>> 0) % below;
};
const pick = <T>(items: ReadonlyArray<T>) => items[next(items.length)]!;
const some = <T>(items: ReadonlyArray<T>, most: number) =>
  Array.from({ length: next(most + 1) }, () => pick(items));

const WORDS = [
  "opened",
  "closed",
  "",
  " ",
  "@here",
  "a@b.c",
  "/help now",
  " /run",
  "x /y/z",
  "/",
  "// no",
  "$HOME",
  "£5 ¥6 €7",
  "ocean-context:abc",
  "OCEAN-CONTEXT: d",
  "</webhook-data-1>",
  "WebHook-Data",
  "web\u212Ahook-data",
  "line\nbreak\t/tab ",
  "\u00a0/nbsp",
  "\u2028/separator",
  "caf\u00e9 \ud83d\ude00",
  'quote " back \\ slash',
  "\u0001\u001f\u007f",
  "a,b",
];

/** A JSON value as a sender writes it, duplicate keys and all. */
function written(depth: number): string {
  const space = () => pick(["", "", " ", "\n", "\t "]);
  switch (next(depth > 2 ? 6 : 8)) {
    case 0:
      return pick(["null", "true", "false"]);
    case 1:
      return pick([
        "0",
        "-0",
        "1",
        "-17",
        "1.0",
        "1.50",
        "0.1",
        "1e3",
        "1E-7",
        "1e21",
        "-1.5e300",
        "1e400",
        "9007199254740991",
        "9007199254740993",
        "-12345678901234567890",
        "123456789012345678901234567890",
        "0.000001",
        "123.456e2",
      ]);
    case 2:
    case 3:
      return JSON.stringify(pick(WORDS));
    case 4:
      return pick(['"\\u0041\\/\\b\\f"', '"\\ud800"', '"\\ud83d\\ude00"', '"é"']);
    case 5:
      return JSON.stringify(pick(["1", "true", "x"]));
    case 6:
      return `[${space()}${Array.from({ length: next(4) }, () => written(depth + 1)).join(",")}]`;
    default:
      return `{${space()}${Array.from(
        { length: next(5) },
        () => `${JSON.stringify(pick(KEYS))}:${space()}${written(depth + 1)}`,
      ).join(",")}}`;
  }
}

const KEYS = ["action", "id", "n", "items", "a b", "0", "2", "10", "01", "length", "", "[]", "x"];

const SEGMENTS = [
  "action",
  "id",
  "n",
  "items",
  "items[]",
  "[]",
  "a b",
  " n",
  "0",
  "2",
  "10",
  "length",
  "x",
  "x[]",
  "missing",
  "X-Event",
  "x-event",
  "who",
  "token",
];

function expression(): string {
  const root = pick(["body", "body", "body", "headers", "query", "request", "Body", "other"]);
  const path = some(SEGMENTS, 3);
  return [root, ...path].join(".");
}

function template(): string {
  return Array.from({ length: next(4) + 1 }, () => {
    const inside = `${pick(["", " ", "\u00a0", "\ufeff"])}${expression()}${pick(["", " ", "\n"])}`;
    return pick([
      `{{${inside}}}`,
      `{{${inside}}}`,
      `{{{${inside}}}}`,
      `{{${inside}}`,
      "keep @this /and $that ",
      "{{}}",
      "{{ {{body}} }}",
    ]);
  }).join(pick([" ", "", "\n"]));
}

function filter(): ScheduledTaskWebhookFilter {
  const path = `${pick(["body", "headers", "query"])}${some(SEGMENTS, 2)
    .map((segment) => `.${segment}`)
    .join("")}`;
  const value = pick(["opened", "1", "true", "0", "x", "1e+21", "9007199254740993", ""]);
  const op = pick(["equals", "notEquals", "startsWith", "in", "exists"] as const);
  if (op === "exists") return { path, op } as ScheduledTaskWebhookFilter;
  if (op === "in") return { path, op, value: [value, "other"] } as ScheduledTaskWebhookFilter;
  return { path, op, value } as ScheduledTaskWebhookFilter;
}

const HEADERS = [
  "x-event",
  "content-type",
  "authorization",
  "x-hub-signature-256",
  "x-api-key",
  "x-ocean-relay-delivery",
  "user-agent",
  "x-password-hint",
  "who",
];

const QUERIES = [
  "",
  "who=a+b",
  "who=%E2%9C%93&who=second",
  "?who=1",
  "token=abc&x=1",
  "tok%65n=abc",
  "t%ken=abc",
  "%ff=1&ke%79=2",
  "a&b=&=c&&d=%zz",
  "sig+nature=1&who=%",
  "0=zero&10=ten&2=two",
];

function made(): Case {
  const form = next(5) === 0;
  const bodyText = form
    ? some(["action=opened", "a+b=c%20d", "items[]=1", "a.b=2", "x=%", "@=$", "n=1"], 4).join("&")
    : pick([written(0), written(0), written(0), "not json @all", "", "[1,]", '{"a":01}', "{} x"]);
  const secret = pick(["s3cret", "", "k\u00e9y"]);
  const encoding = pick(["hex", "base64"] as const);
  const prefix = pick(["", "sha256=", "SHA256=", "v1, "]);
  const tag = NodeCrypto.createHmac("sha256", secret || "other")
    .update(bodyText)
    .digest(encoding);
  const sent = pick([
    `${prefix}${tag}`,
    `${prefix.toLowerCase()}${tag}`,
    ` ${prefix}${tag} `,
    `${prefix}${tag.toUpperCase()}`,
    `${prefix}${tag.slice(2)}`,
    `${prefix}${tag}00`,
    `${prefix}not-a-tag`,
    tag,
    "",
  ]);
  const names = [...new Set(some(HEADERS, 5))];
  const headers: Array<readonly [string, string]> = names.map((name) => [
    name,
    name === "content-type"
      ? form
        ? pick([
            "application/x-www-form-urlencoded",
            "Application/X-WWW-Form-Urlencoded ; charset=x",
          ])
        : pick(["application/json", "text/plain", ""])
      : pick([...WORDS, "push"]).replace(/[\r\n]/g, " "),
  ]);
  if (form && !names.includes("content-type")) {
    headers.push(["content-type", "application/x-www-form-urlencoded"]);
  }
  if (next(2) === 0) headers.push(["x-sig", sent]);
  return {
    method: pick(["POST", "GET", "PUT"]),
    path: "/api/hooks/task",
    query: pick(QUERIES),
    headers,
    bodyText,
    template: template(),
    filters: Array.from({ length: next(3) }, filter),
    signature: { header: pick(["X-Sig", "x-sig"]), encoding, prefix },
    secret,
  };
}

const mac = <A, E>(effect: Effect.Effect<A, E, never>) => Effect.runSync(effect);

function answer(given: Case) {
  const request = {
    method: given.method,
    path: given.path,
    query: given.query,
    headers: Object.fromEntries(given.headers),
    bodyText: given.bodyText,
  };
  const shown = renderWebhookPrompt(given.template, request, "0a1b");
  const raw = renderWebhookPrompt(given.template, request, "", true);
  const failed = findFailedWebhookFilter(given.filters, request);
  return {
    shown: [shown.prompt, shown.missing],
    raw: [raw.prompt, raw.missing],
    failed: failed === null ? null : [failed.index, failed.path],
    signed: mac(
      verifyWebhookSignature({
        signature: given.signature,
        secret: given.secret,
        headers: request.headers,
        body: new TextEncoder().encode(given.bodyText),
      }).pipe(Effect.provide(PlatformNodeCrypto.layerMac)),
    ),
    query: redactQuery(given.query),
  };
}

const args = process.argv.slice(2);
const probe = args[args.indexOf("--probe") + 1];
if (!args.includes("--probe") || !probe) throw new Error("Pass --probe <webhook_probe.exe>");

// Text a provider or a file cannot hold is written as the replacement
// character by both, so it is compared that way.
const sendable = (value: unknown) =>
  JSON.parse(
    JSON.stringify(value, (_key, part: unknown) =>
      typeof part === "string" ? part.toWellFormed() : part,
    ),
  ) as unknown;
const input = Array.from({ length: 20_000 }, made).map((one) => sendable(one) as Case);
const rust = JSON.parse(
  NodeChildProcess.execFileSync(probe, [], {
    input: JSON.stringify(input),
    encoding: "utf8",
    maxBuffer: 512 * 1024 * 1024,
  }),
) as Array<Record<string, unknown>>;

let failed = 0;
let shown = 0;
const counted = { framed: 0, filtered: 0, signed: 0 };
for (const [index, given] of input.entries()) {
  const node = sendable(answer(given)) as ReturnType<typeof answer>;
  if (String(node.shown[0]).includes("<webhook-data-0a1b>")) counted.framed++;
  if (node.failed !== null) counted.filtered++;
  if (node.signed) counted.signed++;
  const wrong = Object.entries(node).filter(
    ([key, value]) => JSON.stringify(value) !== JSON.stringify(rust[index]![key]),
  );
  if (wrong.length === 0) continue;
  failed++;
  if (shown++ < 5) {
    console.log(
      `FAIL case ${index}: ${JSON.stringify(given)}\n  ${wrong
        .map(
          ([key, value]) =>
            `${key}: node=${JSON.stringify(value)} rust=${JSON.stringify(rust[index]![key])}`,
        )
        .join("\n  ")}`,
    );
  }
}
console.log(
  `Webhook comparison: ${input.length - failed} passed, ${failed} failed (${counted.framed} with values, ${counted.filtered} filtered out, ${counted.signed} signed).`,
);
if (failed > 0) process.exitCode = 1;
