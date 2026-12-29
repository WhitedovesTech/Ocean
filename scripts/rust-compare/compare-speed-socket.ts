#!/usr/bin/env node
// Compares what the two servers ask of GitHub and Git to answer the same steps:
// remembered repositories, an unchanged pull request list, summaries wanted at
// once and issue lists over several repositories.
//   node scripts/rust-compare/compare-speed-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("speed");
const { repository, seed, scenario, finish, ghRules, apis, sleep, git, run } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
// A fork: the parent is `upstream`.
const fork = repository("fork", {
  origin: "https://github.com/contributor/gadgets.git",
  upstream: "https://github.com/acme/gadgets.git",
});
const plain = repository("plain");
const second = repository("second", { origin: "https://github.com/acme/widgets.git" });
await seed([
  ["widgets", widgets],
  ["fork", fork],
  ["plain", plain],
  ["second", second],
]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
const results = {} as Record<Kind, Array<[string, unknown]>>;

/** How often a side has asked a folder for its remotes. */
function probes(kind: Kind) {
  const log = NodePath.join(run, `git-${kind}.log`);
  if (!NodeFS.existsSync(log)) return 0;
  return NodeFS.readFileSync(log, "utf8")
    .split("\n")
    .filter((line) => line.includes('"remote","-v"')).length;
}

/** The pull requests an aliased read names, in any order. */
const named = (variables: Json) =>
  Object.keys(variables)
    .flatMap((key) => {
      const index = /^_(\d+)_number$/.exec(key)?.[1];
      return index === undefined
        ? []
        : [`${variables[`_${index}_owner`]}/${variables[`_${index}_name`]}#${variables[key]}`];
    })
    .toSorted();

for (const kind of ["node", "rust"] as const) {
  const world = createWorld();
  let failMoved = false;
  const fake = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    intercept: (_request, operationName) => {
      if (!failMoved || operationName !== "PullRequestSearchMoved") return undefined;
      failMoved = false;
      return { body: { errors: [{ message: "Something went wrong" }] } };
    },
  });
  apis[kind] = fake.api;
  results[kind] = await scenario(kind, async ({ call, socket, record }) => {
    let seen = 0;
    let probed = 0;
    /** What has been asked since the last time. */
    const taken = async (label: string) => {
      await sleep(250);
      const since = fake.log.slice(seen);
      const batched = since.flatMap((exchange) =>
        exchange.operationName?.startsWith("PullRequestSummary") === true
          ? [named(exchange.variables as Json)]
          : [],
      );
      if (batched.length > 0) {
        // Which of them share a request depends on when each arrives.
        record(`${label}: summaries asked for`, batched.flat().toSorted());
        record(`${label}: fewer requests than summaries`, batched.length < batched.flat().length);
      }
      const requests = since
        .filter((exchange) => exchange.operationName?.startsWith("PullRequestSummary") !== true)
        .map((exchange) =>
          JSON.stringify([
            exchange.method,
            exchange.operationName ?? exchange.url,
            workspace.normalise(exchange.variables),
          ]),
        )
        .toSorted();
      seen = fake.log.length;
      record(`${label}: asked of GitHub`, requests);
      const now = probes(kind);
      record(`${label}: remote lookups`, now - probed);
      probed = now;
    };
    const step = async (label: string, method: string, payload: Json) => {
      await call(label, method, payload);
      await taken(label);
    };
    for (const projectId of ["widgets", "fork", "plain", "second"]) {
      await socket.call("pullRequests.linkedThreads", { projectId, repository: "a/b", number: 1 });
    }
    await sleep(2_000);
    seen = fake.log.length;
    probed = probes(kind);

    const list = (label: string) => step(label, "pullRequests.list", { state: "open", limit: 150 });
    const refresh = async (reference?: Json) => {
      await socket.call("pullRequests.invalidate", reference === undefined ? {} : { reference });
      await taken(reference === undefined ? "refresh" : "refresh one");
    };
    await list("first list");
    await list("list again");
    await refresh(ref);
    await list("unchanged list");
    await refresh(ref);
    await list("unchanged list once more");
    await step("retitle", "pullRequests.update", {
      ...ref,
      title: "A new title",
      body: "New words.",
    });
    await list("list after a change");
    failMoved = true;
    await refresh(ref);
    await list("short read that fails");
    await refresh(ref);
    await list("list after the failure");
    await refresh();
    await list("list after a full refresh");

    await refresh();
    const summaries = [
      ref,
      { ...ref, number: 8 },
      { ...ref, number: 9 },
      { ...ref, number: 999 },
      { projectId: "fork", host: "github.com", repository: "acme/gadgets", number: 3 },
    ];
    const ids = summaries.map((reference) => socket.send("pullRequests.summary", reference));
    for (const [index, id] of ids.entries()) {
      const [reply] = await socket.until(id, (queue) => queue.length > 0, "summary");
      record(`summary ${index}`, workspace.outcomeOf(reply!, workspace.normalise));
    }
    await taken("summaries at once");

    const issues = (label: string, payload: Json) =>
      step(label, "issues.list", { state: "open", ...payload });
    await issues("issues", {});
    await issues("my issues", { involvement: "authored" });
    await issues("issues again", { involvement: "assigned" });

    git(plain, "remote", "add", "origin", "https://github.com/acme/widgets.git");
    await issues("issues after a remote was added", {});
    await refresh();
    await list("list after a remote was added");
  });
  // The other side starts without it too.
  git(plain, "remote", "remove", "origin");
}

finish("Speed comparison", results.node, results.rust, {
  known: [
    [
      /"operationName":"PullRequestSummaryWithStacks"/,
      "the same summaries, split into requests as they happened to arrive",
    ],
  ],
});
