#!/usr/bin/env node
// Compares how both servers read GitHub answers that are not what was asked for:
// every field each read gets is left out, nulled and given the wrong type, one at
// a time.
//   node scripts/rust-compare/compare-malformed-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder> [--only <method>]
//
// oxlint-disable effecttsgo/global-console -- Standalone CLI comparison harness.
import { createFakeGitHub } from "./fake-github.ts";
import {
  type ApiReply,
  type ApiRequest,
  type Json,
  type Kind,
  openGithubWorkspace,
} from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("malformed");
const { repository, seed, scenario, finish, ghRules, apis, args } = workspace;
const only = args.includes("--only") ? args[args.indexOf("--only") + 1] : undefined;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
await seed([["widgets", widgets]]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
const reads: ReadonlyArray<readonly [method: string, payload: Json]> = [
  ["summary", { ...ref, allowStale: false }],
  ["preview", ref],
  ["stack", ref],
  ["detail", ref],
  ["checks", ref],
  ["activity", ref],
  ["filesViewed", ref],
  ["reviewerCandidates", ref],
  ["labelCandidates", ref],
  ["list", { state: "open", projectId: "widgets" }],
];

/** Which request an answer belongs to. */
const nameOf = (request: ApiRequest) =>
  request.url.endsWith("/graphql")
    ? (JSON.parse(request.body) as { operationName: string }).operationName
    : `${request.method} ${request.url.split("?")[0]}`;

type Path = ReadonlyArray<string | number>;
const DAMAGE = ["missing", "null", "wrong type"] as const;
interface Case {
  readonly read: number;
  readonly request: string;
  readonly path: Path;
  readonly damage: (typeof DAMAGE)[number];
}

/** Every distinct field of an answer; a list is entered at its first item. */
function paths(value: unknown, at: Path = []): Path[] {
  if (Array.isArray(value))
    return value.length === 0 ? [] : [[...at, 0], ...paths(value[0], [...at, 0])];
  if (value === null || typeof value !== "object") return [];
  return Object.entries(value).flatMap(([key, item]) => [
    [...at, key],
    ...paths(item, [...at, key]),
  ]);
}

function damaged(body: unknown, { path, damage }: Case): unknown {
  const copy = structuredClone(body);
  let holder = copy as Record<string | number, unknown>;
  for (const step of path.slice(0, -1)) {
    holder = holder?.[step] as Record<string | number, unknown>;
    if (holder === null || typeof holder !== "object") return copy;
  }
  const last = path.at(-1)!;
  const held = holder[last];
  if (damage === "missing") delete holder[last];
  else if (damage === "null") holder[last] = null;
  else holder[last] = typeof held === "string" ? 7 : typeof held === "object" ? 7 : "seven";
  return copy;
}

const cases: Case[] = [];
const results = {} as Record<Kind, Array<[string, unknown]>>;

for (const kind of ["node", "rust"] as const) {
  const world = createWorld();
  const fake = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
  });
  let damage: Case | undefined;
  const seen = new Map<string, unknown>();
  apis[kind] = (request) => {
    const reply: ApiReply = fake.api(request);
    const name = nameOf(request);
    if (damage?.request === name) return { ...reply, body: damaged(reply.body, damage) };
    if (typeof reply.body === "object") seen.set(name, reply.body);
    return reply;
  };
  results[kind] = await scenario(kind, async ({ call, socket }) => {
    const ask = async (label: string, read: number) => {
      // Nothing read for the case before may answer this one.
      await socket.call("pullRequests.invalidate", {});
      const [method, payload] = reads[read]!;
      await call(label, `pullRequests.${method}`, payload);
    };
    if (kind === "node") {
      for (const [read, [method]] of reads.entries()) {
        if (only !== undefined && method !== only) continue;
        seen.clear();
        await ask(`${method}: sound`, read);
        for (const [request, body] of seen) {
          for (const path of paths(body)) {
            for (const kindOfDamage of DAMAGE) {
              cases.push({ read, request, path, damage: kindOfDamage });
            }
          }
        }
      }
      console.log(`${cases.length} damaged answers`);
    } else {
      for (const [read, [method]] of reads.entries()) {
        if (only !== undefined && method !== only) continue;
        await ask(`${method}: sound`, read);
      }
    }
    for (const one of cases) {
      damage = one;
      await ask(
        `${reads[one.read]![0]}: ${one.request} ${one.path.join(".")} ${one.damage}`,
        one.read,
      );
    }
  });
}

finish("Malformed answer comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
