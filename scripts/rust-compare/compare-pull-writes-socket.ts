#!/usr/bin/env node
// Compares the pull request writes on both servers against a strict fake GitHub:
// the reply, what was sent to change something (and how many times), and the
// refresh notices.
//   node scripts/rust-compare/compare-pull-writes-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder> [--record <file>]
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { createFakeGitHub, type Exchange } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("pull-writes");
const { repository, git, seed, scenario, finish, ghRules, apis, sleep, args, run } = workspace;
const recording = args.includes("--record") ? args[args.indexOf("--record") + 1] : undefined;
const only = args.includes("--only") ? args[args.indexOf("--only") + 1] : undefined;

// Without `.git`, so the rewrite below applies only to what the server pushes.
const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
const fork = repository("fork", {
  origin: "https://github.com/contributor/gadgets.git",
  upstream: "https://github.com/acme/gadgets.git",
});

// Two layers on a `main` that has since moved, for the stack rebase.
const layers = repository("layers");
const commit = (file: string) => {
  NodeFS.writeFileSync(NodePath.join(layers, file), `${file}\n`);
  git(layers, "add", "-A");
  git(layers, "commit", "-m", `add ${file}`);
};
git(layers, "checkout", "-b", "layer-11");
commit("lower.txt");
git(layers, "checkout", "-b", "layer-12");
commit("upper.txt");
git(layers, "checkout", "main");
commit("main.txt");
const stack = [
  git(layers, "rev-parse", "layer-11").trim(),
  git(layers, "rev-parse", "layer-12").trim(),
] as const;

/** Each side pushes to its own copy, through its own Git settings. */
function remote(kind: Kind, name: string) {
  const bare = NodePath.join(run, "remotes", kind, `${name}.git`);
  NodeFS.rmSync(bare, { recursive: true, force: true });
  git(run, "clone", "--quiet", "--bare", layers, bare);
  const config = NodePath.join(run, `gitconfig-${kind}`);
  NodeFS.writeFileSync(
    config,
    `[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[url "${NodeURL.pathToFileURL(bare).href}"]\n\tinsteadOf = https://github.com/acme/widgets.git\n`,
  );
  return { bare, config };
}

type Intercept = Parameters<typeof createFakeGitHub>[0]["intercept"];
const createFake = (intercept?: Intercept) => {
  const world = createWorld({ stack });
  return createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    ...(intercept === undefined ? {} : { intercept }),
  });
};

/** Whether a request changes something on GitHub. */
const changes = (entry: { method: string; query: string | null }) =>
  entry.query === null ? entry.method !== "GET" : entry.query.startsWith("mutation");
const sentAs = (entry: Exchange) =>
  entry.query === null
    ? {
        method: entry.method,
        url: entry.url,
        // Parsed, so the order GitHub ignores does not count.
        body: typeof entry.variables === "string" ? (JSON.parse(entry.variables) as unknown) : null,
      }
    : { operation: entry.operationName, variables: entry.variables };

await seed([
  ["widgets", widgets],
  ["fork", fork],
]);
const signedIn = [
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
] as const;
ghRules(signedIn);

const results = {} as Record<Kind, Array<[string, unknown]>>;
results.node = [];
results.rust = [];
const recorded: Array<Exchange | { step: string }> = [];

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
const at = (number: number) => ({ ...ref, number });
const gadget = { projectId: "fork", host: "github.com", repository: "acme/gadgets", number: 3 };

type Write = (label: string, method: string, payload: Json) => Promise<void>;
type Steps = (tools: {
  socket: Awaited<ReturnType<typeof workspace.connect>>;
  /** Everything sent to change something since the suite began. */
  sent: () => unknown;
  write: Write;
  read: Write;
  record: (name: string, value: unknown) => void;
  bare: string;
}) => Promise<void>;

/** Runs `steps` on both sides against a fresh fake GitHub. */
async function suite(name: string, intercept: Intercept, steps: Steps) {
  if (only !== undefined && name !== only) return;
  for (const kind of recording ? (["node"] as const) : (["node", "rust"] as const)) {
    const { bare, config } = remote(kind, name.replaceAll(" ", "-"));
    const fake = createFake(intercept);
    apis[kind] = fake.api;
    const found = await scenario(
      kind,
      async ({ call, socket, record }) => {
        for (const projectId of ["widgets", "fork"]) {
          await socket.call("pullRequests.linkedThreads", {
            projectId,
            repository: "a/b",
            number: 1,
          });
        }
        await sleep(1_500);
        const refreshes = socket.send("pullRequests.subscribeRefreshes", { scoped: true });
        await sleep(300);
        let seen = 0;
        let events = 0;
        const read: Write = (label, method, payload) => {
          recorded.push({ step: `${name}: ${label}` });
          return call(`${name}: ${label}`, `pullRequests.${method}`, payload);
        };
        const write: Write = async (label, method, payload) => {
          await read(label, method, payload);
          await sleep(200);
          const entries = fake.log.slice(seen);
          recorded.push(...entries);
          seen = fake.log.length;
          record(`${name}: ${label}: sent`, entries.filter(changes).map(sentAs));
          record(`${name}: ${label}: refreshes`, socket.events(refreshes).slice(events));
          events = socket.events(refreshes).length;
        };
        const sent = () => fake.log.filter(changes).map(sentAs);
        await steps({ write, read, record, bare, socket, sent });
      },
      // A fixed commit date gives a rebase the same ids on both sides.
      { GIT_CONFIG_GLOBAL: config, GIT_COMMITTER_DATE: "1800000000 +0000" },
    );
    results[kind].push(...found, [`${name}: fake lacks`, [...fake.lacking].toSorted()]);
    if (fake.unexpected.length > 0) console.log(`${kind} unexpected:`, fake.unexpected);
  }
}

const action = (name: string, extra: Json = {}, target: Json = ref) => ({
  ...target,
  action: name,
  ...extra,
});

await suite("actions", undefined, async ({ write }) => {
  await write("close", "runAction", action("close", { replyWithSummary: true }));
  await write("reopen", "runAction", action("reopen"));
  await write("draft", "runAction", action("draft"));
  await write("ready", "runAction", action("ready", {}, at(8)));
  await write("approve workflows", "runAction", action("approve-workflows", {}, at(8)));
  await write("update branch", "runAction", action("update-branch", { updateMethod: "rebase" }));
  await write("update branch when current", "runAction", action("update-branch", {}, at(8)));
  await write("merge a moved head", "runAction", action("merge", { expectedHeadSha: "0123456" }));
  await write("merge", "runAction", {
    ...action("merge", { mergeMethod: "squash", expectedHeadSha: "aaaaaaa" }),
    replyWithSummary: true,
  });
  await write("merge without write access", "runAction", action("merge", {}, gadget));
  await write(
    "merge by a method not allowed",
    "runAction",
    action("merge", { mergeMethod: "rebase" }),
  );
  await write(
    "merge by a method unknown here",
    "runAction",
    action("merge", { mergeMethod: "fast-forward" }),
  );
  await write("auto merge", "runAction", action("enable-auto-merge", {}, at(8)));
  await write("stop auto merge", "runAction", action("disable-auto-merge", {}, at(8)));
  await write("revert", "runAction", action("revert", {}, at(9)));
  await write("delete branch of an open one", "runAction", action("delete-branch"));
  await write("delete branch", "runAction", action("delete-branch", {}, at(9)));
  await write("delete branch of a closed one", "runAction", action("delete-branch", {}, at(10)));
  await write("action on nothing", "runAction", action("close", {}, at(999)));
  await write(
    "stack action without heads",
    "runAction",
    action("merge", { stackNumber: 2 }, at(12)),
  );
  await write("action unknown", "runAction", action("explode"));
});

await suite("edits", undefined, async ({ write, read }) => {
  await read("detail before", "detail", ref);
  await write("comment", "comment", { ...ref, body: "Looks good.\n" });
  await write("empty comment", "comment", { ...ref, body: "  " });
  await write("comment on nothing", "comment", { ...at(999), body: "x" });
  await write("title", "update", { ...ref, title: "  New title  " });
  await write("body", "update", { ...ref, body: "" });
  await write("maintainer edits", "update", { ...at(8), maintainerCanModify: false });
  await write("nothing changed", "update", ref);
  await write("edit comment", "updateComment", {
    ...ref,
    commentId: "IC_1",
    kind: "issue-comment",
    body: "Edited",
  });
  await write("edit review comment", "updateComment", {
    ...ref,
    commentId: "RC_1",
    kind: "review-comment",
    body: "Edited",
  });
  await write("edit a comment of another", "updateComment", {
    ...at(8),
    commentId: "IC_1",
    kind: "issue-comment",
    body: "Edited",
  });
  await write("approve own", "submitReview", {
    ...ref,
    verdict: "approve",
    body: "",
    comments: [],
  });
  await write("review comments", "submitReview", {
    ...ref,
    verdict: "comment",
    body: "Some notes",
    expectedHeadSha: "aaaaaaa",
    comments: [
      { path: "src/app.ts", position: { kind: "added", newLine: 3 }, body: "one" },
      { path: "src/app.ts", position: { kind: "added", newLine: 3 }, body: "two" },
      {
        path: "src/app.ts",
        startPosition: { kind: "deleted", oldLine: 1 },
        position: { kind: "context", side: "right", oldLine: 4, newLine: 5 },
        body: "range",
      },
      {
        path: "src/cache.ts",
        position: { kind: "context", side: "left", oldLine: 2, newLine: 2 },
        body: "left",
      },
    ],
  });
  await write("approve a fork", "submitReview", {
    ...at(8),
    verdict: "approve",
    body: "",
    comments: [],
  });
  await write("request changes on a moved head", "submitReview", {
    ...at(8),
    verdict: "request-changes",
    body: "No",
    expectedHeadSha: "0123456",
    comments: [],
  });
  await write("empty review", "submitReview", {
    ...ref,
    verdict: "comment",
    body: " ",
    comments: [],
  });
  await write("reply", "replyToThread", { ...ref, threadId: "RT_1", body: "Because." });
  await write("reply to a thread of another", "replyToThread", {
    ...at(8),
    threadId: "RT_1",
    body: "Because.",
  });
  await write("empty reply", "replyToThread", { ...ref, threadId: "RT_1", body: " " });
  await write("resolve", "setThreadResolution", { ...ref, threadId: "RT_1", resolved: true });
  await write("unresolve", "setThreadResolution", { ...ref, threadId: "RT_2", resolved: false });
  await write("resolve without access", "setThreadResolution", {
    ...gadget,
    threadId: "RT_1",
    resolved: true,
  });
  await write("react", "setReaction", { ...ref, content: "rocket", reacted: true });
  await write("react to a comment", "setReaction", {
    ...ref,
    subjectId: "IC_1",
    content: "heart",
    reacted: false,
  });
  await write("react to another's comment", "setReaction", {
    ...at(8),
    subjectId: "IC_1",
    content: "heart",
    reacted: true,
  });
  await write("ask for review", "requestReviewers", {
    ...ref,
    reviewers: [
      { id: "hubot", kind: "user" },
      { id: "core", kind: "team" },
    ],
    requested: true,
  });
  await write("withdraw a request", "requestReviewers", {
    ...ref,
    reviewers: [{ id: "hubot", kind: "user" }],
    requested: false,
  });
  await write("ask without access", "requestReviewers", {
    ...gadget,
    reviewers: [{ id: "hubot", kind: "user" }],
    requested: true,
  });
  await write("ask nobody", "requestReviewers", { ...ref, reviewers: [], requested: true });
  await write("add labels", "setLabels", {
    ...ref,
    labels: ["bug", "needs work/x"],
    applied: true,
  });
  await write("remove labels", "setLabels", {
    ...ref,
    labels: ["bug", "needs work/x"],
    applied: false,
  });
  await write("label without access", "setLabels", { ...gadget, labels: ["bug"], applied: true });
  await read("files viewed before", "filesViewed", ref);
  await write("tick files", "setFilesViewed", {
    ...ref,
    files: [
      { path: "src/cache.ts", viewed: true },
      { path: "src/app.ts", viewed: false },
      { path: "src/cache.ts", viewed: false, revision: "abc" },
    ],
  });
  await write("tick nothing", "setFilesViewed", { ...ref, files: [] });
  await read("files viewed after", "filesViewed", ref);
  await read("detail after", "detail", ref);
});

await suite("stacks", undefined, async ({ write, record, bare }) => {
  const heads = [
    { number: 11, headSha: stack[0] },
    { number: 12, headSha: stack[1] },
  ];
  const layered = (name: string, extra: Json, number = 12) =>
    action(name, { stackNumber: 2, expectedStackHeads: heads, ...extra }, at(number));
  await write(
    "rebase a lower layer",
    "runAction",
    layered("update-branch", { updateMethod: "rebase" }, 11),
  );
  await write(
    "rebase by merging",
    "runAction",
    layered("update-branch", { updateMethod: "merge" }),
  );
  await write("merge changed layers", "runAction", {
    ...layered("merge", {}),
    expectedStackHeads: [heads[0]!],
  });
  await write("merge another stack", "runAction", layered("merge", { stackNumber: 9 }));
  await write("close a stack", "runAction", layered("close", {}));
  await write("rebase", "runAction", layered("update-branch", { updateMethod: "rebase" }));
  record(
    "stacks: rebased branches",
    ["layer-11", "layer-12"].map((branch) =>
      git(bare, "log", "--format=%s by %an, committed by %cn <%ce>", `main..${branch}`),
    ),
  );
  await write("auto merge", "runAction", layered("enable-auto-merge", { mergeMethod: "squash" }));
  await write("stop auto merge", "runAction", {
    ...layered("disable-auto-merge", {}),
    expectedStackHeads: undefined,
  });
  await write("merge", "runAction", layered("merge", { mergeMethod: "squash" }));
});

const hungUp: Intercept = (request) => {
  const query = request.url.endsWith("/graphql")
    ? (JSON.parse(request.body) as { query: string }).query
    : null;
  return changes({ method: request.method, query }) ? { drop: true } : undefined;
};
const writes = [
  ["comment", "comment", { ...ref, body: "x" }],
  ["merge", "runAction", action("merge")],
  ["close", "runAction", action("close")],
  ["review", "submitReview", { ...ref, verdict: "comment", body: "x", comments: [] }],
  ["labels", "setLabels", { ...ref, labels: ["bug", "enhancement"], applied: false }],
  [
    "reviewers",
    "requestReviewers",
    { ...ref, reviewers: [{ id: "hubot", kind: "user" }], requested: true },
  ],
  ["resolve", "setThreadResolution", { ...ref, threadId: "RT_1", resolved: true }],
  ["tick", "setFilesViewed", { ...ref, files: [{ path: "src/app.ts", viewed: true }] }],
  ["approve workflows", "runAction", action("approve-workflows", {}, at(8))],
] as const;
await suite("connection lost", hungUp, async ({ write }) => {
  for (const [label, method, payload] of writes) await write(label, method, payload);
});
await suite(
  "refused",
  (request, operation) => {
    const query = request.url.endsWith("/graphql")
      ? (JSON.parse(request.body) as { query: string }).query
      : null;
    if (!changes({ method: request.method, query })) return undefined;
    if (operation === null) {
      return {
        status: 422,
        body: {
          message: "Validation Failed",
          errors: [{ resource: "x", field: "y", code: "invalid" }],
        },
      };
    }
    return {
      body: {
        data: null,
        errors: [{ type: "FORBIDDEN", path: [operation], message: "You may not do that." }],
      },
    };
  },
  async ({ write }) => {
    for (const [label, method, payload] of writes) await write(label, method, payload);
  },
);
await suite(
  "too slow",
  (request) =>
    request.url.endsWith("/graphql") && request.body.includes('"query":"mutation')
      ? { delayMs: 40_000, body: { data: null } }
      : undefined,
  // The write gives up after the server's own 30 seconds, so this reply is waited for longer.
  async ({ record, socket, sent }) => {
    const id = socket.send("pullRequests.comment", { ...ref, body: "x" });
    const [reply] = await socket.until(id, (queue) => queue.length > 0, "the comment", 90_000);
    record("too slow: comment", (reply as { exit?: { _tag?: string } }).exit?._tag ?? null);
    await sleep(1_000);
    record("too slow: comment: sent", sent());
  },
);

if (recording) {
  NodeFS.writeFileSync(
    recording,
    JSON.stringify({ results: results.node, log: recorded }, null, 1),
  );
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  process.exit(0);
}
finish("Pull request write comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
