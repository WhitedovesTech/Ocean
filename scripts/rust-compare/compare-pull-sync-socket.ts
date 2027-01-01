#!/usr/bin/env node
// Links pull requests to threads on the Node server and the Rust server, against
// a fake GitHub, and compares the snapshots and stacks each thread ends with and
// what each server asked of GitHub to get them.
//
//   node scripts/rust-compare/compare-pull-sync-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/global-date -- Standalone CLI comparison harness.
import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("pull-sync");
const { repository, seed, scenario, finish, ghRules, apis, sleep } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
await seed([["widgets", widgets]]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const results = {} as Record<Kind, Array<[string, unknown]>>;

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
  const fake = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
  });
  apis[kind] = fake.api;
  results[kind] = await scenario(kind, async ({ socket, record }) => {
    let seen = 0;
    /** What has been asked since the last time. */
    const taken = (label: string) => {
      const since = fake.log.slice(seen);
      seen = fake.log.length;
      const summaries = since.flatMap((exchange) =>
        exchange.operationName?.startsWith("PullRequestSummary") === true
          ? named(exchange.variables as Json)
          : [],
      );
      // Which of them share a request depends on when each arrives.
      record(`${label}: summaries asked for`, summaries.toSorted());
      record(
        `${label}: asked of GitHub`,
        since
          .filter((exchange) => exchange.operationName?.startsWith("PullRequestSummary") !== true)
          .map((exchange) =>
            JSON.stringify([
              exchange.method,
              exchange.operationName ?? exchange.url,
              workspace.normalise(exchange.variables),
            ]),
          )
          .toSorted(),
      );
    };
    const dispatch = async (label: string, command: Json) => {
      const reply = (await socket.call("orchestration.dispatchCommand", command)) as {
        exit?: { _tag?: string };
      };
      record(label, reply.exit?._tag);
    };
    const links = async (threadId: string) => {
      const reply = workspace.outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId }),
        (value) => value,
      ) as { success?: { thread: { pullRequests?: Json[] } } };
      return reply.success?.thread.pullRequests ?? [];
    };
    /** The thread's links once `done`, without the times each server set. */
    const linked = async (label: string, threadId: string, done: (links: Json[]) => boolean) => {
      const deadline = Date.now() + 30_000;
      let found = await links(threadId);
      while (!done(found) && Date.now() < deadline) {
        await sleep(200);
        found = await links(threadId);
      }
      // What follows a stored snapshot has been asked for by now.
      await sleep(1_500);
      found = await links(threadId);
      record(
        label,
        found
          .map((link) => {
            const snapshot = link.snapshot as Json | null;
            const { linkedAt: _linkedAt, ...rest } = link;
            if (snapshot === null) return rest;
            const { syncedAt: _syncedAt, ...fields } = snapshot;
            return { ...rest, snapshot: fields };
          })
          .toSorted(
            (left, right) => Number((left as Json).number) - Number((right as Json).number),
          ),
      );
      taken(label);
    };
    const thread = (threadId: string) =>
      dispatch(`make ${threadId}`, {
        type: "thread.create",
        commandId: `create-${threadId}`,
        threadId,
        projectId: "widgets",
        title: threadId,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
    const link = (threadId: string, number: number) =>
      dispatch(`link ${number} to ${threadId}`, {
        type: "thread.pull-request.link",
        commandId: `link-${threadId}-${number}`,
        threadId,
        host: "github.com",
        repository: "acme/widgets",
        number,
        url: `https://github.com/acme/widgets/pull/${number}`,
        source: "manual",
      });
    const has = (number: number) => (found: Json[]) =>
      found.some((one) => one.number === number && one.snapshot !== null);

    await sleep(2_000);
    seen = fake.log.length;
    await thread("one");
    await link("one", 7);
    await linked("a linked pull request", "one", has(7));
    await thread("two");
    await link("two", 7);
    await linked("the same one on a second thread", "two", has(7));
    await link("one", 8);
    await linked(
      "one in a stack",
      "one",
      (found) => found.length >= 3 && found.every((one) => one.snapshot !== null),
    );
    await link("two", 999);
    await linked("one the host does not have", "two", has(7));
    const report = await socket.call("pullRequests.reportState", {
      reference: {
        projectId: "widgets",
        host: "github.com",
        repository: "acme/widgets",
        number: 7,
      },
      state: "closed",
      isDraft: false,
    });
    record("a reported state", (report.exit as { _tag?: string })._tag ?? "answered");
    await sleep(3_000);
    taken("after the report");
  });
}

finish("Pull request sync", results.node, results.rust);
