#!/usr/bin/env node
// Compares the pull request reads on both servers against a strict fake GitHub.
//   node scripts/rust-compare/compare-pull-requests-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder> [--record <file>]
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("pulls");
const { repository, seed, scenario, finish, ghRules, apis, sleep, args, stateDir } = workspace;
const recording = args.includes("--record") ? args[args.indexOf("--record") + 1] : undefined;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
// A fork: the parent is `upstream`.
const fork = repository("fork", {
  origin: "https://github.com/contributor/gadgets.git",
  upstream: "https://github.com/acme/gadgets.git",
});
const enterprise = repository("enterprise", {
  origin: "https://github.example.com/acme/inner.git",
});
// GitHub Enterprise by a name that does not say so: the sign-in for it does.
const unnamed = repository("unnamed", { origin: "https://code.acme.invalid/acme/inner.git" });
// A host neither server browses, and a GitLab project only Node does.
const elsewhere = repository("elsewhere", { origin: "https://git.example.org/acme/tools.git" });
const plain = repository("plain");

type Intercept = Parameters<typeof createFakeGitHub>[0]["intercept"];
const createFake = (intercept?: Intercept) => {
  const world = createWorld();
  return createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    ...(intercept === undefined ? {} : { intercept }),
  });
};

/** A stored review guide, as generating one keeps it. */
const guide = {
  headSha: "a".repeat(40),
  generatedAt: "2026-11-09T10:00:00.000Z",
  modelSelection: { instanceId: "codex", model: "gpt-5-codex" },
  stops: [],
};
await seed(
  [
    ["widgets", widgets],
    ["fork", fork],
    ["enterprise", enterprise],
    ["unnamed", unnamed],
    ["elsewhere", elsewhere],
    ["plain", plain],
  ],
  (database) => {
    const insert = database.prepare(
      "INSERT INTO pull_request_review_guides (host, repository, number, guide_json) VALUES (?, ?, ?, ?)",
    );
    insert.run("github.com", "acme/widgets", 9, JSON.stringify(guide));
    insert.run("github.com", "acme/widgets", 10, "{not json");
  },
);
const signedIn = [
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
  [0, "auth token --hostname github.example.com", "gh-enterprise-token"],
  [0, "auth token --hostname code.acme.invalid", "gh-code-token"],
] as const;
ghRules(signedIn);

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
const results = {} as Record<Kind, Array<[string, unknown]>>;
const fakes = {} as Record<Kind, ReturnType<typeof createFake>>;
for (const kind of recording ? (["node"] as const) : (["node", "rust"] as const)) {
  const fake = (fakes[kind] = createFake());
  apis[kind] = fake.api;
  results[kind] = await scenario(kind, async ({ call, post, socket, record, limited, reader }) => {
    const run = (label: string, method: string, payload: Json) => {
      if (recording) {
        fake.log.push({
          method: "STEP",
          url: label,
          operationName: null,
          variables: null,
          query: null,
        });
      }
      return call(label, `pullRequests.${method}`, payload);
    };
    // Node finds a project's repository in the background; ask once and wait.
    for (const projectId of ["widgets", "fork", "enterprise", "unnamed", "elsewhere", "plain"]) {
      await socket.call("pullRequests.linkedThreads", { projectId, repository: "a/b", number: 1 });
    }
    await sleep(1_500);

    await run("routing identity", "routingIdentity", { host: "github.com" });
    await run("routing identity for a repository", "routingIdentity", {
      host: "GitHub.com",
      repository: "acme/widgets",
    });
    await run("routing identity unknown host", "routingIdentity", { host: "nowhere.invalid" });
    await run("routing", "routing", ref);
    await run("routing unknown project", "routing", { ...ref, projectId: "x" });

    await run("list open", "list", { state: "open" });
    await run("list one project", "list", { state: "open", projectId: "widgets" });
    await run("list all states", "list", { state: "all", projectId: "widgets", limit: 2 });
    await run("list merged", "list", { state: "merged", projectId: "widgets" });
    await run("list closed", "list", { state: "closed", projectId: "widgets" });
    await run("list reviewing", "list", { state: "open", involvement: "reviewing" });
    await run("list authored", "list", { state: "open", involvement: "authored" });
    await run("list searched", "list", { state: "open", projectId: "widgets", query: "widget" });
    await run("list filtered", "list", {
      state: "open",
      projectId: "widgets",
      filters: { draft: "hide", checks: "failing", labels: [["enhancement"]], author: "@me" },
    });
    await run("list one host", "list", { state: "open", host: "github.example.com" });
    await run("list nothing", "list", { state: "open", projectId: "plain" });
    await run("list bad limit", "list", { state: "open", limit: 501 });
    await run("list bad cursor", "list", {
      state: "open",
      cursors: { "github.com acme/widgets": "nonsense" },
    });
    await run("stats", "listStats", {
      refs: [ref, { ...ref, number: 8 }, { ...ref, number: 999 }],
    });
    await run("stats of nothing", "listStats", { refs: [] });
    await run("filter labels", "filterOptions", { kind: "labels", projectId: "widgets" });
    await run("filter authors", "filterOptions", { kind: "authors", query: "o" });
    await run("filter references", "filterOptions", {
      kind: "references",
      projectId: "widgets",
      query: "7",
      sigil: "#",
    });

    for (const [label, target] of [
      ["open", ref],
      ["from a fork", { ...ref, number: 8 }],
      ["merged", { ...ref, number: 9 }],
      ["missing", { ...ref, number: 999 }],
    ] as const) {
      await run(`preview ${label}`, "preview", target);
      await run(`summary ${label}`, "summary", target);
      await run(`stack ${label}`, "stack", target);
      await run(`detail ${label}`, "detail", target);
      await run(`checks ${label}`, "checks", target);
      await run(`activity ${label}`, "activity", target);
    }
    await run("detail of a parent repository", "detail", {
      projectId: "fork",
      host: "github.com",
      repository: "acme/gadgets",
      number: 3,
    });
    await run("detail on enterprise", "detail", {
      projectId: "enterprise",
      host: "github.example.com",
      repository: "acme/inner",
      number: 2,
    });
    await run("detail on an unnamed enterprise host", "detail", {
      projectId: "unnamed",
      host: "code.acme.invalid",
      repository: "acme/inner",
      number: 2,
    });
    await run("list on an unnamed enterprise host", "list", {
      state: "open",
      host: "code.acme.invalid",
    });
    await run("detail without a checkout", "detail", {
      ...ref,
      repository: "acme/gadgets",
      number: 3,
    });
    await run("detail without host", "detail", { ...ref, host: undefined });
    await run("detail of another repository", "detail", {
      ...ref,
      host: undefined,
      repository: "a/b",
    });
    await run("detail on GitLab", "detail", {
      projectId: "elsewhere",
      repository: "acme/tools",
      number: 1,
    });
    await run("detail bad number", "detail", { ...ref, number: 0 });
    await run("detail as the expected account", "detail", { ...ref, expectedAccountId: "42" });
    await run("detail as another account", "detail", { ...ref, expectedAccountId: "7" });

    await run("thread comments", "threadComments", { ...ref, threadId: "RT_2", cursor: "c10" });
    await run("thread of another pull request", "threadComments", {
      ...ref,
      number: 8,
      threadId: "RT_2",
      cursor: "c10",
    });
    await run("thread missing", "threadComments", { ...ref, threadId: "RT_x", cursor: "c1" });
    await run("files viewed", "filesViewed", ref);
    await run("change breakdown", "changeBreakdown", ref);
    await run("reviewer candidates", "reviewerCandidates", ref);
    await run("reviewer candidates searched", "reviewerCandidates", { ...ref, query: "hub" });
    await run("reviewer candidates without access", "reviewerCandidates", {
      projectId: "fork",
      host: "github.com",
      repository: "acme/gadgets",
      number: 3,
    });
    await run("label candidates", "labelCandidates", ref);
    await run("review guide", "reviewGuide", ref);
    await run("artifacts", "artifacts", { ...ref, page: 1 });
    for (const [label, changeType, oldPath, newPath] of [
      ["changed", "change", "src/app.ts", "src/app.ts"],
      ["renamed", "rename-changed", "docs/old-guide.md", "docs/guide.md"],
      ["added", "new", "src/cache.ts", "src/cache.ts"],
      ["deleted", "deleted", "src/old.ts", "src/old.ts"],
      ["not in the change", "change", "src/other.ts", "src/other.ts"],
    ] as const) {
      await run(`file contents ${label}`, "diffFileContents", {
        ...ref,
        changeType,
        oldPath,
        newPath,
      });
    }
    await run("artifacts second page", "artifacts", { ...ref, page: 2 });
    await post("diff", "/api/pull-requests/diff", ref);
    await post("diff from a fork", "/api/pull-requests/diff", { ...ref, number: 8 });
    await post("diff of one file", "/api/pull-requests/diff", { ...ref, path: "src/app.ts" });
    await post("diff of a commit", "/api/pull-requests/diff", { ...ref, commit: "a".repeat(40) });
    await post("diff missing", "/api/pull-requests/diff", { ...ref, number: 999 });

    const refused = {
      projectId: "fork",
      host: "github.com",
      repository: "acme/gadgets",
      number: 4,
    };
    await run("detail with refused checks", "detail", refused);
    await run("checks with refused checks", "checks", refused);
    await run("activity with a refused reviewer", "activity", refused);
    const nowhere = { ...ref, repository: "acme/nothing", number: 1 };
    await run("detail of an unknown repository", "detail", nowhere);
    await run("preview of an unknown repository", "preview", nowhere);
    await run("labels of a repository without triage", "labelCandidates", {
      ...refused,
      number: 3,
    });
    await run("guide kept from before", "reviewGuide", { ...ref, number: 9 });
    await run("guide that cannot be read", "reviewGuide", { ...ref, number: 10 });
    await run("filter references by title", "filterOptions", {
      kind: "references",
      projectId: "widgets",
      query: "widget",
    });
    await run("filter references of a missing number", "filterOptions", {
      kind: "references",
      projectId: "widgets",
      query: "999",
    });
    await run("filter labels searched", "filterOptions", { kind: "labels", query: "bu" });
    await run("filter all authors", "filterOptions", { kind: "authors", host: "github.com" });
    await run("list a short page", "list", { state: "open", projectId: "widgets", limit: 1 });
    await run("list the next page", "list", {
      state: "open",
      projectId: "widgets",
      cursors: { "github.com acme/widgets": "2026-11-20T10:00:00Z|1|7" },
    });
    await run("list two projects", "list", { state: "open", projectIds: ["widgets", "fork"] });
    await run("list excluding", "list", {
      state: "open",
      projectId: "widgets",
      filters: { excludedLabels: ["enhancement"], draft: "only", review: "none" },
    });
    await run("artifact report", "artifacts", {
      ...ref,
      page: 1,
      html: { number: 2, updatedAt: "2026-11-07T10:00:00Z" },
    });
    await run("artifact report changed", "artifacts", {
      ...ref,
      page: 1,
      html: { number: 2, updatedAt: "2026-11-01T10:00:00Z" },
    });
    await run("artifacts bad page", "artifacts", { ...ref, page: 0 });
    await run("thread comments without a cursor", "threadComments", { ...ref, threadId: "RT_2" });
    await run("preview blank repository", "preview", { ...ref, repository: "  " });
    await run("routing identity blank host", "routingIdentity", { host: " " });
    await post("diff page two", "/api/pull-requests/diff", { ...ref, cursor: "2" });
    await post("diff bad cursor", "/api/pull-requests/diff", { ...ref, cursor: "x" });
    await post("diff of a commit by prefix", "/api/pull-requests/diff", {
      ...ref,
      commit: "BBBBBBB",
    });
    await post("diff of an unlisted commit", "/api/pull-requests/diff", {
      ...ref,
      commit: "1234567",
    });
    await post("diff of a missing file", "/api/pull-requests/diff", { ...ref, path: "nope" });
    await post("diff of a long file", "/api/pull-requests/diff", {
      ...ref,
      path: "package-lock.json",
    });
    await post("diff bad number", "/api/pull-requests/diff", { ...ref, number: 0 });
    for (const [label, changeType, path] of [
      ["binary", "change", "src/binary.bin"],
      ["too large", "change", "src/big.ts"],
    ] as const) {
      await run(`file contents ${label}`, "diffFileContents", {
        ...ref,
        changeType,
        oldPath: path,
        newPath: path,
      });
    }

    for (const [label, scopes] of [
      ["read only", ["orchestration:read"]],
      ["without read access", ["terminal:operate"]],
    ] as const) {
      const other = label === "read only" ? await reader() : await limited([...scopes]);
      for (const [method, payload] of [
        ["list", { state: "open", projectId: "widgets" }],
        ["detail", ref],
        ["routingIdentity", { host: "github.com" }],
        ["reviewGuide", ref],
      ] as const) {
        const reply = await other.call(`pullRequests.${method}`, payload);
        const exit = reply.exit as { _tag?: string; cause?: Array<{ error?: { _tag?: string } }> };
        record(`${method} ${label}`, [exit._tag, exit.cause?.[0]?.error?._tag ?? null]);
      }
    }
    await post("diff read only", "/api/pull-requests/diff", ref, ["orchestration:read"]);
    await post("diff without read access", "/api/pull-requests/diff", ref, ["terminal:operate"]);

    const refreshes = socket.send("pullRequests.subscribeRefreshes", { scoped: true });
    await sleep(500);
    await run("invalidate the pull request", "invalidate", { reference: ref });
    await socket.until(refreshes, (queue) => queue.length > 0, "the refresh");
    record("refresh events", socket.events(refreshes));
    await run("detail after invalidating", "detail", ref);
    await run("files viewed after invalidating", "filesViewed", ref);
    record("end", true);
  });
}

/** Runs `steps` on both sides again, against a GitHub that misbehaves. */
async function again(
  name: string,
  intercept: Intercept,
  steps: (run: (label: string, method: string, payload: Json) => Promise<void>) => Promise<void>,
  options: { rules?: Parameters<typeof ghRules>[0]; prepare?: (kind: Kind) => Promise<void> } = {},
) {
  if (recording) return;
  ghRules(options.rules ?? signedIn);
  for (const kind of ["node", "rust"] as const) {
    const fake = createFake(intercept);
    apis[kind] = fake.api;
    await options.prepare?.(kind);
    const found = await scenario(kind, async ({ call, socket }) => {
      for (const projectId of ["widgets", "fork"]) {
        await socket.call("pullRequests.linkedThreads", {
          projectId,
          repository: "a/b",
          number: 1,
        });
      }
      await sleep(1_500);
      await steps((label, method, payload) =>
        call(`${name}: ${label}`, `pullRequests.${method}`, payload),
      );
    });
    results[kind].push(...found, [`${name}: fake lacks`, [...fake.lacking].toSorted()]);
  }
}

const open = { state: "open", projectId: "widgets" };
const forked = { state: "open", projectId: "fork" };
await again(
  "search down",
  (_request, operation) =>
    operation?.startsWith("PullRequestSearch") === true
      ? { status: 500, body: { message: "Server Error" } }
      : undefined,
  async (run) => {
    await run("list", "list", open);
    await run("list filtered", "list", { ...open, filters: { labels: [["enhancement"]] } });
    await run("list searched", "list", { ...open, query: "widget" });
  },
);
await again(
  "search silent",
  (request, operation) =>
    operation?.startsWith("PullRequestSearch") === true && request.body.includes("acme/gadgets")
      ? {
          body: {
            data: { search: { pageInfo: { hasNextPage: false, endCursor: null }, nodes: [] } },
          },
        }
      : undefined,
  async (run) => {
    await run("list", "list", forked);
    await run("list closed", "list", { ...forked, state: "closed" });
  },
);
await again(
  "profile refused",
  (request) =>
    request.url.endsWith("/user")
      ? { status: 403, body: { message: "Resource not accessible by integration" } }
      : undefined,
  async (run) => {
    await run("routing identity", "routingIdentity", { host: "github.com" });
  },
);
await again(
  "diff too large",
  (request) =>
    request.headers.accept === "application/vnd.github.diff"
      ? { status: 406, body: { message: "Sorry, the diff exceeded the maximum number of files." } }
      : undefined,
  async (run) => {
    await run("file contents", "diffFileContents", {
      ...ref,
      changeType: "change",
      oldPath: "src/app.ts",
      newPath: "src/app.ts",
    });
  },
);
await again(
  "signed out",
  undefined,
  async (run) => {
    await run("list", "list", open);
    await run("routing identity", "routingIdentity", { host: "github.com" });
    await run("detail", "detail", ref);
    await run("routing", "routing", ref);
    await run("stats", "listStats", { refs: [ref] });
    await run("filter labels", "filterOptions", { kind: "labels", projectId: "widgets" });
  },
  { rules: [] },
);
// Last, as the saved token stays in Settings.
await again(
  "saved token",
  undefined,
  async (run) => {
    await run("list", "list", open);
    await run("routing identity", "routingIdentity", { host: "github.com" });
    await run("detail", "detail", ref);
    await run("detail missing", "detail", { ...ref, number: 999 });
    await run("thread missing", "threadComments", { ...ref, threadId: "RT_x", cursor: "c1" });
  },
  {
    rules: [],
    prepare: async (kind) => {
      const folder = NodePath.join(stateDir(kind), "secrets");
      NodeFS.mkdirSync(folder, { recursive: true });
      const part = (text: string) => Buffer.from(text).toString("base64url");
      NodeFS.writeFileSync(
        NodePath.join(
          folder,
          `source-control-${part("github")}-${part("tokens")}-${part("github.com")}.bin`,
        ),
        "settings-token",
      );
      NodeFS.writeFileSync(
        NodePath.join(stateDir(kind), "settings.json"),
        JSON.stringify({
          sourceControlHosts: { github: { tokens: { "github.com": "\u2022".repeat(6) } } },
        }),
      );
    },
  },
);

if (recording) {
  const fake = fakes.node;
  NodeFS.writeFileSync(
    recording,
    JSON.stringify(
      {
        results: results.node,
        log: fake.log,
        lacking: [...fake.lacking],
        unexpected: fake.unexpected,
      },
      null,
      1,
    ),
  );
  console.log(`Recorded. lacking=${fake.lacking.size} unexpected=${fake.unexpected.length}`);
  NodeFS.rmSync(workspace.run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  process.exit(0);
}
for (const kind of ["node", "rust"] as const) {
  results[kind].push(["fake lacks", [...fakes[kind].lacking].toSorted()]);
}
finish("Pull request socket comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
