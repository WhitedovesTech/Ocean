#!/usr/bin/env node
// The CI, review and create services behind the agent tools: Node's tools,
// called over its MCP server by a stand-in agent's credential, against the
// Rust functions run by `tools_probe`, each over its own fake GitHub and its
// own repository. Compares what each answers and what it asks GitHub for.
//
//   node scripts/rust-compare/compare-agent-tools.ts \
//     --rust-bin <ocean-server.exe> --probe <tools_probe.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeSqlite from "node:sqlite";

import { createFakeGitHub } from "./fake-github.ts";
import { type ApiReply, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { openAgent } from "./mcp-agent.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("agent-tools");
const { run, git, repository, finish, ghRules, apis, serverEnv, normalise } = workspace;
const probe = workspace.args[workspace.args.indexOf("--probe") + 1];
if (!workspace.args.includes("--probe") || !probe)
  throw new Error("Pass --probe <tools_probe.exe>");

/**
 * A checkout on a new branch, with branches in worktrees, whose pushes go to a
 * bare repository standing in for GitHub.
 */
function checkout(kind: Kind) {
  const path = repository(kind, { origin: "https://github.com/acme/widgets.git" });
  const remote = NodePath.join(run, "remotes", kind);
  NodeFS.mkdirSync(remote, { recursive: true });
  git(remote, "init", "--bare");
  git(path, "push", remote, "main");
  git(path, "update-ref", "refs/remotes/origin/main", "main");
  git(path, "remote", "set-url", "--push", "origin", remote);
  const commit = (folder: string, name: string) => {
    NodeFS.writeFileSync(NodePath.join(folder, `${name}.txt`), `${name}\n`);
    git(folder, "add", "-A");
    git(folder, "commit", "-m", name);
  };
  git(path, "branch", "parked");
  for (const branch of [
    "feature-draft",
    "feature-ready",
    "feature-partial",
    "feature-unlisted",
    "on-one",
    "on-a-top",
    "on-a-middle",
    "on-a-chain",
    "on-main",
    "without-stacks",
    "feature-7",
  ]) {
    git(path, "worktree", "add", `${path}-${branch}`, "-b", branch);
    commit(`${path}-${branch}`, branch);
  }
  git(path, "checkout", "-b", "feature-new");
  commit(path, "feature-new");
  git(path, "worktree", "add", `${path}-main`, "main");
  return { path, remote };
}
const folders = { node: checkout("node"), rust: checkout("rust") };
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const job = (run_: number, id: number) =>
  `https://github.com/acme/widgets/actions/runs/${run_}/job/${id}`;
const log = Array.from({ length: 400 }, (_, index) => `line ${index} \u{1F600}`).join("\n");

/** What the fake world does not serve: a failing run's jobs, logs and re-runs. */
function actions(method: string, path: string): ApiReply | undefined {
  const rest = /^\/repos\/acme\/widgets\/(.+)$/.exec(path.replace(/^\/api\/v3/, ""))?.[1];
  if (rest === undefined) return undefined;
  if (method === "POST") {
    if (rest === "actions/runs/100/rerun-failed-jobs") return { status: 201, body: {} };
    if (rest === "actions/jobs/601/rerun") return { status: 403, body: { message: "Not yet" } };
    if (/^actions\/jobs\/\d+\/rerun$/.test(rest)) return { status: 201, body: {} };
    return undefined;
  }
  const missing = { status: 404, body: { message: "Not Found" } };
  switch (rest) {
    case "actions/jobs/501/logs":
      return { body: `${log}\n` };
    case "actions/jobs/502/logs":
      return missing;
    case "actions/jobs/601/logs":
      return { status: 500, body: { message: "Server Error" } };
    case "check-runs/502":
      return { body: { conclusion: "failure", output: { title: "Billing", summary: null } } };
    case "check-runs/502/annotations?per_page=50":
      return { body: [{ annotation_level: "failure", message: "No minutes left" }] };
    case "check-runs/601":
    case "check-runs/601/annotations?per_page=50":
      return missing;
    case "actions/jobs/1":
    case "actions/jobs/501":
    case "actions/jobs/502":
      return { body: { run_id: 100 } };
    case "actions/jobs/601":
      return { body: { run_id: 200 } };
    case "actions/runs/100/jobs?filter=latest&per_page=100":
      return {
        body: {
          total_count: 2,
          jobs: [
            { id: 501, conclusion: "failure" },
            { id: 502, conclusion: "failure" },
          ],
        },
      };
    default:
      return undefined;
  }
}

const tools: Array<[label: string, tool: string, args: Json]> = [
  ["the failing checks' logs", "ci_logs", { number: 7 }],
  ["their last two lines", "ci_logs", { number: 7, tailLines: 2 }],
  ["a check that is not a job", "ci_logs", { number: 7, check: "Lint" }],
  ["a check there is not", "ci_logs", { number: 7, check: "nope" }],
  ["run the failing ones again", "ci_rerun", { number: 7 }],
  ["run one again", "ci_rerun", { number: 7, check: "build" }],
  ["approve without the head", "pull_request_review", { number: 7, verdict: "approve" }],
  [
    "comment on lines",
    "pull_request_review",
    {
      number: 7,
      verdict: "comment",
      body: "Two things.",
      comments: [
        { path: "src/app.ts", line: 1, body: "new side" },
        { path: "src/app.ts", line: 1, side: "old", body: "old side" },
        { path: "src/cache.ts", line: 1, body: "added file" },
      ],
    },
  ],
  [
    "comment on a line the diff does not show",
    "pull_request_review",
    { number: 7, verdict: "comment", comments: [{ path: "src/app.ts", line: 90, body: "x" }] },
  ],
  ["an empty review", "pull_request_review", { number: 7, verdict: "comment" }],
  [
    "request changes on one's own",
    "pull_request_review",
    { number: 7, verdict: "request-changes", body: "No.", expectedHeadSha: "a".repeat(40) },
  ],
  [
    "a head that moved",
    "pull_request_review",
    { number: 7, verdict: "comment", body: "Old.", expectedHeadSha: "b".repeat(40) },
  ],
];

/** Open pull requests a new one can sit on, by their head branch. */
const BELOW: Readonly<Record<string, readonly [number: number, base: string]>> = {
  "feature-7": [7, "main"],
  "top-of-stack": [201, "main"],
  "middle-of-stack": [202, "main"],
  "over-a-chain": [204, "feature-7"],
};

/** A native stack as GitHub answers it, bottom first. */
const stackOf = (number: number, numbers: ReadonlyArray<number>) => ({
  id: number + 900,
  number,
  url: `https://api.github.com/repos/acme/widgets/stacks/${number}`,
  base: { ref: "main" },
  pull_requests: numbers.map((layer) => ({
    number: layer,
    title: `Layer ${layer}`,
    draft: false,
    head: { ref: `layer-${layer}`, sha: "a".repeat(40) },
    state: "open",
    merged_at: null,
  })),
});

/** What stacking asks, for the pull requests in `BELOW` and those just opened. */
function stacks(opened: ReadonlyMap<number, readonly [head: string, base: string]>) {
  const ref = (base: string) => ({ ref: base, repo: { default_branch: "main" } });
  return (request: { method: string; url: string; body: string }): ApiReply | undefined => {
    const url = new URL(request.url, "https://api.invalid");
    const path = url.pathname.replace(/^.*\/repos\/acme\/widgets\//, "");
    if (request.method === "POST") {
      const added = /^stacks(?:\/3\/add)?$/.test(path)
        ? (JSON.parse(request.body) as { pull_requests: number[] }).pull_requests
        : undefined;
      if (added === undefined) return undefined;
      return {
        status: 201,
        body: path === "stacks" ? stackOf(5, added) : stackOf(3, [200, 201, ...added]),
      };
    }
    const asked = Number(url.searchParams.get("pull_request"));
    if (path === "stacks" && asked === 201) return { body: [stackOf(3, [200, 201])] };
    if (path === "stacks" && asked === 202) return { body: [stackOf(4, [202, 203])] };
    if (path === "stacks" && opened.get(asked)?.[1] === "no-stacks") {
      return { status: 404, body: { message: "Not Found" } };
    }
    const pull = /^pulls\/(\d+)$/.exec(path);
    const found = pull === null ? undefined : opened.get(Number(pull[1]));
    if (found !== undefined) {
      return { body: { number: Number(pull![1]), head: { ref: found[0] }, base: ref(found[1]) } };
    }
    if (path === "pulls" && url.searchParams.get("per_page") === "1") {
      const head = url.searchParams.get("head")?.replace(/^acme:/, "") ?? "";
      const below = BELOW[head];
      return {
        body: below ? [{ number: below[0], head: { ref: head }, base: ref(below[1]) }] : [],
      };
    }
    return undefined;
  };
}

/**
 * The fake's answer to a new pull request, which its world then lists. The
 * title says how it goes wrong: a reply that says nothing, one that was never
 * listed, or a draft the host opens as ready.
 */
function opener(world: World, opened: Map<number, readonly [head: string, base: string]>) {
  let number = 100;
  return (request: { method: string; url: string; body: string }): ApiReply | undefined => {
    if (request.method === "GET" && request.url.endsWith("/repos/acme/widgets")) {
      return { body: { default_branch: "main" } };
    }
    if (request.method !== "POST" || !request.url.endsWith("/repos/acme/widgets/pulls")) {
      return undefined;
    }
    const asked = JSON.parse(request.body) as {
      title: string;
      base: string;
      head: string;
      draft?: boolean;
    };
    const head = asked.head.replace(/^[^:]*:/, "");
    const draft = asked.draft === true && asked.title !== "ready anyway";
    number += 1;
    opened.set(number, [head, asked.base]);
    if (asked.title === "never listed") return { status: 201, body: {} };
    world.open(number, { title: asked.title, head, draft });
    if (asked.title === "says nothing") return { status: 201, body: {} };
    return {
      status: 201,
      body: {
        number,
        title: ` ${asked.title} `,
        html_url: `https://github.com/acme/widgets/pull/${number}`,
        state: "open",
        draft,
        merged_at: null,
        closed_at: null,
        updated_at: "2026-11-09T10:00:00Z",
        base: { ref: asked.base, repo: { full_name: "acme/widgets" } },
        head: {
          ref: head,
          sha: "a".repeat(40),
          repo: {
            name: "widgets",
            full_name: "acme/widgets",
            owner: { login: "acme", type: "Organization" },
          },
        },
      },
    };
  };
}

const words = { title: "Add things", body: "What and why.", stack: false };
const creations: Array<[label: string, args: Json]> = [
  ["a branch there is not", { ...words, head: "nope" }],
  ["a branch nobody has checked out", { ...words, head: "parked" }],
  ["a private one", { ...words, private: true }],
  ["from the default branch", { ...words, head: "main" }],
  ["open one", { ...words, base: "main" }],
  ["a draft with labels", { ...words, head: "feature-draft", draft: true, labels: ["bug"] }],
  [
    "a draft the host opens as ready",
    { ...words, title: "ready anyway", head: "feature-ready", draft: true },
  ],
  ["a reply that says nothing", { ...words, title: "says nothing", head: "feature-partial" }],
  [
    "never listed",
    { ...words, title: "never listed", head: "feature-unlisted", draft: true, labels: ["bug"] },
  ],
  ["stacked on one", { ...words, title: "s1", head: "on-one", base: "feature-7", stack: true }],
  [
    "added to a stack",
    { ...words, title: "s2", head: "on-a-top", base: "top-of-stack", stack: true },
  ],
  [
    "a stack that would branch",
    { ...words, title: "s3", head: "on-a-middle", base: "middle-of-stack", stack: true },
  ],
  [
    "stacked on a chain",
    { ...words, title: "s4", head: "on-a-chain", base: "over-a-chain", stack: true },
  ],
  ["nothing below it", { ...words, title: "s5", head: "on-main", base: "main", stack: true }],
  [
    "a host without stacks",
    { ...words, title: "s6", head: "without-stacks", base: "no-stacks", stack: true },
  ],
  ["one already open", { ...words, head: "feature-7" }],
  ["one already open, made a draft", { ...words, head: "feature-7", draft: true }],
];

/** The tool's words for a result without an address, as what they mean. */
const unlisted = (error: string): Json =>
  error.startsWith("The host accepted the PR but does not list it yet.")
    ? { unlisted: true, notDrafted: error.endsWith("It was not made a draft.") }
    : { error };

/** What the tool shows of an error the service raises. */
const shown = (error: Json): unknown => {
  if (error._tag === "PullRequestOperationError") {
    return `Pull request operation ${String(error.operation)} failed: ${String(error.detail)}`;
  }
  if (error._tag === "GitManagerError") {
    return `Git manager failed in ${String(error.operation)}: ${String(error.detail)}`;
  }
  return error.detail ?? error.requirement ?? error;
};

/** Where each side's branches ended up on the stand-in for GitHub. */
const pushed = (kind: Kind) =>
  git(folders[kind].remote, "for-each-ref", "--format=%(refname) %(objectname)").trim().split("\n");

const nodeDatabase = NodePath.join(run, "node", "userdata", "statev2.sqlite");
const rustDatabase = NodePath.join(run, "probe.sqlite");

const results = {} as Record<Kind, Array<[string, unknown]>>;
const holes = new Set<string>();

for (const kind of ["node", "rust"] as const) {
  const world = createWorld();
  const newOnes = new Map<number, readonly [head: string, base: string]>();
  const opened = opener(world, newOnes);
  const stacking = stacks(newOnes);
  const github = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    intercept: (request) =>
      opened(request) ?? stacking(request) ?? actions(request.method, request.url),
  });
  apis[kind] = github.api;
  const pull = world.repositories.get("acme/widgets")!.prs.get(7) as unknown as {
    statusCheckRollup: { contexts: ReturnType<World["contexts"]> };
  };
  const checks = pull.statusCheckRollup.contexts({}).nodes as Json[];
  const failed = (name: string, url: string, conclusion = "FAILURE") => ({
    ...checks[0]!,
    name,
    conclusion,
    detailsUrl: url,
    checkSuite: { workflowRun: null },
  });
  pull.statusCheckRollup.contexts = world.contexts([
    ...checks,
    failed("unit", job(100, 501)),
    failed("types", job(100, 502), "CANCELLED"),
    failed("slow", job(200, 601)),
  ]);

  const collected: Array<[string, unknown]> = [];
  let seen = 0;
  // After a creation Node's tool reads the pull request to link it to the
  // chat, when it gets to it. The service under test does not do that.
  let creating = false;
  /** What has been asked since the last time, in any order. */
  const asked = () => {
    const since = github.log.slice(seen);
    seen = github.log.length;
    return since
      .filter((exchange) => !creating || exchange.operationName !== "PullRequestSummaryWithStacks")
      .map((exchange) => {
        const variables = exchange.variables;
        return JSON.stringify([
          exchange.method,
          exchange.operationName ?? exchange.url,
          normalise(typeof variables === "string" ? JSON.parse(variables) : variables),
        ]);
      })
      .toSorted();
  };
  const record = (label: string, answer: unknown) => {
    collected.push([label, normalise(answer)]);
    collected.push([`${label}: asked of GitHub`, asked()]);
  };

  if (kind === "node") {
    const agent = await openAgent(workspace, "node", {
      project: folders.node.path,
      // Only a chat whose turn is under way may write.
      threads: ["main", "held"],
      held: ["held"],
      env: serverEnv("node"),
    });
    try {
      const session = await agent.open(agent.tokenOf("held"));
      asked();
      for (const [label, tool, args] of tools) {
        const answer = (await session.tool(tool, args)).body as {
          result?: { structuredContent?: Json; content?: Array<{ text: string }> };
        };
        const found = answer.result?.structuredContent;
        const refused = (answer.result as { isError?: boolean } | undefined)?.isError === true;
        record(
          label,
          refused
            ? { error: found?.detail ?? answer.result?.content?.[0]?.text }
            : { ok: tool === "pull_request_review" ? null : found?.checks },
        );
      }
      creating = true;
      for (const [label, args] of creations) {
        const answer = (await session.tool("pull_request_create", args)).body as {
          result?: {
            isError?: boolean;
            structuredContent?: Json;
            content?: Array<{ text: string }>;
          };
        };
        const found = answer.result?.structuredContent;
        record(
          label,
          answer.result?.isError === true
            ? unlisted(String(found?.detail ?? answer.result.content?.[0]?.text))
            : {
                ok: {
                  number: found?.number,
                  url: found?.url,
                  headBranch: found?.headBranch,
                  created: found?.created,
                },
                stack: found?.stack,
                note: found?.note,
              },
        );
        collected.push([`${label}: pushed`, pushed(kind)]);
      }
    } finally {
      await agent.close();
    }
    // The Rust side reads the same project, from a copy of what Node stored.
    const database = new NodeSqlite.DatabaseSync(nodeDatabase);
    database.exec("PRAGMA wal_checkpoint(TRUNCATE)");
    database.close();
    NodeFS.copyFileSync(nodeDatabase, rustDatabase);
  } else {
    const child = NodeChildProcess.spawn(probe, [rustDatabase, NodePath.join(run, "probe-state")], {
      env: { ...process.env, ...serverEnv("rust") },
      stdio: ["pipe", "pipe", "inherit"],
    });
    const lines = NodeReadline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const reference = {
      projectId: "p1",
      host: "github.com",
      repository: "acme/widgets",
    };
    for (const [label, tool, args] of tools) {
      const input =
        tool === "ci_logs" ? { tailLines: 200, ...reference, ...args } : { ...reference, ...args };
      child.stdin.write(
        `${JSON.stringify({ tool: tool === "pull_request_review" ? "review" : tool, input })}\n`,
      );
      const next = await lines.next();
      if (next.done) throw new Error(`the probe ended at: ${label}`);
      const answer = JSON.parse(next.value) as { ok?: unknown; error?: Json };
      record(
        label,
        answer.error === undefined ? { ok: answer.ok } : { error: shown(answer.error) },
      );
    }
    creating = true;
    for (const [label, args] of creations) {
      const { head, base, stack: _stack, ...rest } = args;
      const input = {
        ...rest,
        cwd: folders.rust.path,
        projectId: "p1",
        ...(head === undefined ? {} : { headBranch: head }),
        ...(base === undefined ? {} : { baseBranch: base }),
      };
      child.stdin.write(`${JSON.stringify({ tool: "create", input })}\n`);
      const next = await lines.next();
      if (next.done) throw new Error(`the probe ended at: ${label}`);
      const answer = JSON.parse(next.value) as { ok?: Json; error?: Json };
      const result = answer.ok;
      let stacked: { ok?: Json | null; error?: Json } | undefined;
      if (args.stack !== false && typeof result?.url === "string") {
        const input = { ...reference, number: result.number };
        child.stdin.write(`${JSON.stringify({ tool: "linkStack", input })}\n`);
        const linked = await lines.next();
        if (linked.done) throw new Error(`the probe ended at: ${label}`);
        stacked = JSON.parse(linked.value) as { ok?: Json | null; error?: Json };
      }
      const layers = stacked?.ok?.layers as Json[] | undefined;
      // What the tool would add to the answer.
      const notes = [
        ...(stacked?.error === undefined
          ? []
          : [`It is open, but not in a native stack: ${String(shown(stacked.error))}`]),
        ...(result?.labelsAdded === false ? ["labels"] : []),
        ...(result?.notDrafted === undefined ? [] : [String(result.notDrafted)]),
      ];
      record(
        label,
        answer.error !== undefined
          ? { error: shown(answer.error) }
          : // The tool refuses a result without an address.
            result?.url === undefined
            ? { unlisted: true, notDrafted: result?.notDrafted !== undefined }
            : {
                ok: {
                  number: result.number,
                  url: result.url,
                  headBranch: result.headBranch,
                  created: result.status === "created",
                },
                stack: stacked?.ok
                  ? {
                      number: stacked.ok.number,
                      url: stacked.ok.url,
                      numbers: layers!.map((layer) => layer.number),
                    }
                  : undefined,
                note: notes.length === 0 ? undefined : notes.join(" "),
              },
      );
      collected.push([`${label}: pushed`, pushed(kind)]);
    }
    child.stdin.end();
  }
  results[kind] = collected;
  for (const hole of [...github.lacking, ...github.unexpected]) holes.add(`${kind}: ${hole}`);
}

finish("Agent tool services", results.node, results.rust, {
  known: [
    [/^git -C \S+ var GIT_CONFIG_/, "Rust asks Git where its settings are before reading them"],
    // Both only read. A creation from a worktree finds its repository there.
    [
      /^git -C <run>\/repos\/<side>-[\w-]+ (rev-parse --show-toplevel$|config --get-regexp \^\(remote)/,
      "Rust reads a worktree's remotes where Node already knows its repository",
    ],
    [
      /^git rev-parse --symbolic-full-name main@\{upstream\} refs\/remotes\/origin\/HEAD$/,
      "Rust reads main's upstream where Node already knows it",
    ],
  ],
});
for (const hole of holes) console.log(`FAIL the fake GitHub lacks ${hole}`);
if (holes.size > 0) process.exitCode = 1;

type World = ReturnType<typeof createWorld>;
