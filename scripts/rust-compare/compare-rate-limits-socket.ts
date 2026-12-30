#!/usr/bin/env node
// Compares how both servers hold GitHub requests back when the quota runs low or
// GitHub refuses them: the reply, and what was still sent.
//   node scripts/rust-compare/compare-rate-limits-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import {
  type ApiReply,
  type ApiRequest,
  type Json,
  type Kind,
  openGithubWorkspace,
} from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("rate-limits");
const { repository, seed, scenario, finish, ghRules, apis, sleep, run } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
await seed([["widgets", widgets]]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

/** What GitHub adds to, or answers instead of, the world's own reply. */
type Pace = (request: ApiRequest, reply: ApiReply) => ApiReply;

const isGraphQl = (request: ApiRequest) => request.url.endsWith("/graphql");
/** A balance that lasts until 2100, so both sides name the same time. */
const balance = (resource: string, remaining: number) => ({
  "x-ratelimit-resource": resource,
  "x-ratelimit-limit": "5000",
  "x-ratelimit-remaining": String(remaining),
  "x-ratelimit-reset": "4102444800",
});
const withBalance =
  (resource: "graphql" | "core", remaining: number): Pace =>
  (request, reply) =>
    isGraphQl(request) === (resource === "graphql")
      ? { ...reply, headers: { ...reply.headers, ...balance(resource, remaining) } }
      : reply;
/** Answers the first GraphQL request with `refusal`. */
const once = (refusal: ApiReply): (() => Pace) => {
  return () => {
    let refused = false;
    return (request, reply) => {
      if (refused || !isGraphQl(request)) return reply;
      refused = true;
      return refusal;
    };
  };
};

const ref = (number: number) => ({
  projectId: "widgets",
  host: "github.com",
  repository: "acme/widgets",
  number,
});

type Ask = (label: string, method: string, payload: Json) => Promise<void>;
/** The diff, which is read over HTTP rather than the socket. */
const DIFF = "/api/pull-requests/diff";

const results = {} as Record<Kind, Array<[string, unknown]>>;
results.node = [];
results.rust = [];

/** Node keeps pull request reads on disk, which would carry from suite to suite. */
function forgetReads() {
  const root = NodePath.join(run, "node");
  for (const entry of NodeFS.readdirSync(root, { recursive: true, encoding: "utf8" })) {
    if (NodePath.basename(entry) === "pull-requests") {
      NodeFS.rmSync(NodePath.join(root, entry), { recursive: true, force: true });
    }
  }
}

/** A time relative to now differs between the sides; a named one does not. */
const timeless = (value: unknown) =>
  JSON.parse(
    JSON.stringify(value).replace(/Retry at (?!2100)\d{4}-[\d:.T-]+Z/g, "Retry at <time>"),
  ) as unknown;

async function suite(name: string, pace: () => Pace, steps: (ask: Ask) => Promise<void>) {
  for (const kind of ["node", "rust"] as const) {
    const world = createWorld();
    const fake = createFakeGitHub({
      root: world.root,
      viewer: world.viewer,
      rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    });
    const paced = pace();
    apis[kind] = (request) => paced(request, fake.api(request));
    forgetReads();
    const found = await scenario(kind, async ({ call, post, record }) => {
      let seen = 0;
      await steps(async (label, method, payload) => {
        const tag = method.includes(".") ? method : `pullRequests.${method}`;
        if (method === DIFF) await post(`${name}: ${label}`, method, payload);
        else await call(`${name}: ${label}`, tag, payload);
        await sleep(300);
        const sent = fake.log
          .slice(seen)
          .map((entry) => entry.operationName ?? `${entry.method} ${entry.url}`);
        seen = fake.log.length;
        record(`${name}: ${label}: sent`, [...new Set(sent)].toSorted());
      });
    });
    results[kind].push(...(timeless(found) as Array<[string, unknown]>));
  }
}

await suite(
  "graphql low",
  () => withBalance("graphql", 5),
  async (ask) => {
    await ask("first summary", "summary", ref(7));
    await ask("summary behind the page", "summary", ref(8));
    await ask("checks behind the page", "checks", ref(8));
    await ask("list", "list", { state: "open", projectId: "widgets" });
    await ask("issues", "issues.list", { projectId: "widgets", state: "open" });
    await ask("opened detail", "detail", ref(8));
    await ask("opened activity", "activity", ref(8));
    await ask("comment", "comment", { ...ref(7), body: "x" });
    await ask("merge with a head to check", "runAction", {
      ...ref(7),
      action: "merge",
      mergeMethod: "squash",
      expectedHeadSha: "aaaaaaa",
    });
  },
);
await suite(
  "graphql spent",
  () => withBalance("graphql", 0),
  async (ask) => {
    await ask("first summary", "summary", ref(7));
    await ask("opened detail", "detail", ref(8));
    await ask("comment", "comment", { ...ref(7), body: "x" });
    await ask("issues", "issues.list", { projectId: "widgets", state: "open" });
    await ask("diff, another quota", DIFF, ref(7));
  },
);
await suite(
  "core spent",
  () => withBalance("core", 0),
  async (ask) => {
    const lookup = { provider: "github", repository: "acme/widgets" };
    await ask("first lookup", "sourceControl.lookupRepository", lookup);
    await ask("lookup", "sourceControl.lookupRepository", lookup);
  },
);
await suite(
  "core low",
  () => withBalance("core", 5),
  async (ask) => {
    await ask("first diff", DIFF, ref(7));
    await ask("diff behind the page", DIFF, ref(8));
    await ask("summary, another quota", "summary", ref(8));
  },
);
for (const [name, refusal] of [
  [
    "secondary limit",
    {
      status: 403,
      headers: { "retry-after": "600" },
      body: { message: "You have exceeded a secondary rate limit." },
    },
  ],
  [
    "too many requests",
    {
      status: 429,
      headers: { "retry-after": "Fri, 01 Jan 2100 00:00:00 GMT" },
      body: { message: "Too Many Requests" },
    },
  ],
  [
    "graphql limit",
    {
      body: { data: null, errors: [{ type: "RATE_LIMITED", message: "API rate limit exceeded" }] },
    },
  ],
] as const) {
  await suite(name, once(refusal), async (ask) => {
    await ask("refused", "summary", ref(7));
    await ask("behind the page", "summary", ref(8));
    await ask("issues", "issues.list", { projectId: "widgets", state: "open" });
    await ask("opened detail", "detail", ref(8));
    await ask("still behind the page", "checks", ref(11));
    await ask("comment", "comment", { ...ref(7), body: "x" });
  });
}

finish("Rate limit comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
