#!/usr/bin/env node
// Lets the Node server and the Rust server remove worktrees whose pull request
// was merged, and compares their reports and what is left. One worktree per
// answer GitHub can give; a step fails when the two differ, and also when
// either removed something it had to keep. GitHub, `gh` and `ssh` are
// stand-ins, and no agent is run.
//
//   node scripts/rust-compare/compare-cleanup-merged-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const { connect, start, sleep, run, git, serverEnv, ghRules, apis, requests, outcomeOf } =
  openGithubWorkspace("cleanup-merged");

const ssh = NodePath.join(run, "ssh-serve.exe");
NodeChildProcess.execFileSync("rustc", [
  "-O",
  "-o",
  ssh,
  NodePath.join(import.meta.dirname, "ssh-serve-shim.rs"),
]);
const sshEnv = (kind: Kind) => ({
  GIT_SSH: ssh,
  GIT_SSH_VARIANT: "simple",
  GIT_ALLOW_PROTOCOL: "file:ssh",
  SSH_SHIM_ROOT: NodePath.join(run, "remotes", kind),
});
const bare = (kind: Kind, name: string) => NodePath.join(run, "remotes", kind, "acme", name);
const stateOf = (kind: Kind) => NodePath.join(run, kind, "userdata");
const flags = (kind: Kind) => (kind === "rust" ? ["--state-dir", stateOf(kind)] : []);
const environment = (kind: Kind) => serverEnv(kind, sshEnv(kind));

interface Pull {
  readonly head: string;
  readonly base: string;
  readonly headOwner: string;
  readonly headRepo: string;
  readonly state: "OPEN" | "CLOSED" | "MERGED";
  readonly sha: string;
}

/**
 * How the silent project's host fails, only during its passes. Node asks for
 * several branches in one request, so each way of failing has its own pass.
 */
let down: "no" | "dropped" | "refused" = "no";

function fakeGitHub(pulls: Pull[]) {
  const node = (pull: Pull) => {
    const number = pulls.indexOf(pull) + 1;
    return {
      __typename: "PullRequest",
      id: `PR_${number}`,
      number,
      title: `Change ${number}`,
      url: `https://github.com/acme/${pull.headRepo}/pull/${number}`,
      state: pull.state,
      isDraft: false,
      updatedAt: "2026-01-01T00:00:00Z",
      closedAt: pull.state === "OPEN" ? null : "2026-01-02T00:00:00Z",
      mergedAt: pull.state === "MERGED" ? "2026-01-02T00:00:00Z" : null,
      baseRefName: pull.base,
      headRefName: pull.head,
      headRefOid: pull.sha,
      isCrossRepository: pull.headOwner !== "acme",
      headRepository: {
        name: pull.headRepo,
        nameWithOwner: `${pull.headOwner}/${pull.headRepo}`,
        owner: { login: pull.headOwner },
      },
      headRepositoryOwner: { __typename: "User", login: pull.headOwner },
    };
  };
  return createFakeGitHub({
    viewer: { login: "octocat" },
    intercept: () =>
      down === "dropped"
        ? { drop: true }
        : down === "refused"
          ? { status: 500, body: { message: "boom" } }
          : undefined,
    rest: (request) => {
      const found = /^\/repos\/acme\/([^/?]+)/.exec(request.url);
      if (request.method !== "GET" || !found) return undefined;
      return {
        body: {
          full_name: `acme/${found[1]}`,
          html_url: `https://github.com/acme/${found[1]}`,
          clone_url: `https://github.com/acme/${found[1]}.git`,
          ssh_url: `git@github.com:acme/${found[1]}`,
          default_branch: "main",
        },
      };
    },
    root: {
      rateLimit: () => ({
        cost: 1,
        limit: 5000,
        remaining: 4999,
        used: 1,
        nodeCount: 1,
        resetAt: "2030-01-01T00:00:00Z",
      }),
      repository: ({ name }: { name: string }) => ({
        pullRequests: ({ headRefName, states }: { headRefName: string; states: string[] }) => {
          const nodes = pulls
            .filter(
              (p) => p.headRepo === name && p.head === headRefName && states.includes(p.state),
            )
            .map(node);
          return {
            nodes,
            totalCount: nodes.length,
            pageInfo: { hasNextPage: false, endCursor: null },
          };
        },
      }),
    },
  });
}

/** What happens to a branch after its one commit, and what GitHub then says. */
interface Case {
  readonly name: string;
  readonly project: "widgets" | "silent";
  readonly pull?: Partial<Pull> | "none";
  readonly after?: (path: string, origin: string, main: string) => void;
}
const commit = (path: string, file: string) => {
  NodeFS.writeFileSync(NodePath.join(path, file), `${file}\n`);
  git(path, "add", "-A");
  git(path, "commit", "-q", "-m", file);
};
const publish = (path: string, origin: string, branch: string) => {
  git(path, "push", "-q", origin, branch);
  git(path, "update-ref", `refs/remotes/origin/${branch}`, branch);
  git(path, "branch", "-q", `--set-upstream-to=origin/${branch}`, branch);
};
const CASES: ReadonlyArray<Case> = [
  { name: "merged", project: "widgets" },
  {
    name: "pushed-after",
    project: "widgets",
    after: (path, origin) => {
      commit(path, "later");
      publish(path, origin, "wt/pushed-after");
    },
  },
  { name: "local-after", project: "widgets", after: (path) => commit(path, "later") },
  { name: "other-head", project: "widgets", pull: { sha: "1".repeat(40) } },
  { name: "other-base", project: "widgets", pull: { base: "release" } },
  { name: "other-owner", project: "widgets", pull: { headOwner: "someone" } },
  { name: "open", project: "widgets", pull: { state: "OPEN" } },
  { name: "closed", project: "widgets", pull: { state: "CLOSED" } },
  { name: "none", project: "widgets", pull: "none" },
  {
    name: "dirty",
    project: "widgets",
    after: (path) => NodeFS.writeFileSync(NodePath.join(path, "new.txt"), "x\n"),
  },
  {
    // Its commits are on the default branch, whatever the pull request holds.
    name: "on-main",
    project: "widgets",
    pull: { sha: "2".repeat(40) },
    after: (path, origin, main) => {
      git(main, "merge", "-q", "--no-ff", "--no-edit", "wt/on-main");
      publish(main, origin, "main");
    },
  },
  { name: "unanswered", project: "silent" },
];
/** The folders that have to go; every other one has to stay. */
const REMOVED = new Set(["merged", "on-main"]);

const rules = {
  worktreeKeepWhen: "uncommitted-changes",
  worktreeAfterDays: null,
  worktreeSettledAfterDays: null,
  worktreeOnMerge: true,
  worktreeOnDelete: false,
  worktreeUnchanged: false,
};

async function side(kind: Kind) {
  const state = stateOf(kind);
  NodeFS.mkdirSync(NodePath.dirname(state), { recursive: true });
  // The Rust server makes its state folder itself and refuses one made for it.
  if (kind === "rust") await (await start(kind, 0, flags(kind), environment(kind))).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  const bareSettings = JSON.stringify({
    providers: { codex: { enabled: false }, claudeAgent: { enabled: false } },
  });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), bareSettings);

  const repository = (name: string) => {
    const path = NodePath.join(run, "work", kind, name);
    NodeFS.mkdirSync(path, { recursive: true });
    git(path, "init", "-q");
    git(path, "config", "core.autocrlf", "false");
    commit(path, "a.txt");
    git(run, "init", "-q", "--bare", bare(kind, name));
    git(path, "remote", "add", "origin", `git@github.com:acme/${name}`);
    publish(path, bare(kind, name), "main");
    git(path, "remote", "set-head", "origin", "main");
    return path;
  };
  const projects = { widgets: repository("widgets"), silent: repository("silent") };
  const pulls: Pull[] = [];
  apis[kind] = fakeGitHub(pulls).api;
  const paths = new Map<string, string>();
  for (const each of CASES) {
    const main = projects[each.project];
    const origin = bare(kind, each.project);
    const branch = `wt/${each.name}`;
    const path = NodePath.join(run, kind, "worktrees", each.project, each.name);
    git(main, "worktree", "add", "-q", "-b", branch, path, "main");
    commit(path, each.name);
    publish(path, origin, branch);
    if (each.pull !== "none") {
      pulls.push({
        head: branch,
        base: "main",
        headOwner: "acme",
        headRepo: each.project,
        state: "MERGED",
        sha: git(path, "rev-parse", "HEAD").trim(),
        ...each.pull,
      });
    }
    each.after?.(path, origin, main);
    paths.set(each.name, path);
  }

  const seen: Record<string, unknown> = {};
  const unsafe: string[] = [];
  const withServer = async (
    work: (socket: Awaited<ReturnType<typeof connect>>) => Promise<void>,
  ) => {
    const server = await start(kind, 0, flags(kind), environment(kind));
    try {
      const socket = await connect(server);
      await work(socket);
      socket.close();
    } finally {
      if (process.env.DEBUG_CLEANUP) console.log(server.output().slice(-3000));
      await server.stop();
    }
  };

  await withServer(async (socket) => {
    for (const [id, root] of Object.entries(projects)) {
      await socket.call("projects.mutate", {
        type: "project.create",
        commandId: `project-${id}`,
        projectId: id,
        title: id,
        workspaceRoot: root,
      });
    }
    for (const each of CASES) {
      const reply = outcomeOf(
        await socket.call("orchestration.dispatchCommand", {
          type: "thread.create",
          createdBy: "user",
          creationSource: "web",
          commandId: `create-${each.name}`,
          threadId: each.name,
          projectId: each.project,
          title: each.name,
          modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
          runtimeMode: "full-access",
          interactionMode: "default",
          branch: `wt/${each.name}`,
          worktreePath: paths.get(each.name)!,
        }),
        (value) => value,
      ) as { failure?: unknown };
      if (reply.failure !== undefined) throw new Error(`${kind}: ${JSON.stringify(reply)}`);
    }
  });

  // A host that does not answer can hold up the lookups asked beside it, so its
  // project has a pass of its own.
  const off = { mode: "off" };
  const on = { mode: "custom", rules };
  for (const [pass, overrides] of [
    ["answering", { silent: off, widgets: on }],
    ["dropped", { silent: on, widgets: off }],
    ["refused", { silent: on, widgets: off }],
  ] as const) {
    down = pass === "answering" ? "no" : pass;
    // Saving the rules is what starts the pass, so none are stored beforehand.
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), bareSettings);
    await withServer(async (socket) => {
      const stream = socket.send("server.getStorageCleanupReport", {});
      const savedAt = Date.now();
      const applied = () =>
        socket
          .events(stream)
          .find(
            (report) =>
              report !== null &&
              "trigger" in report &&
              Date.parse((report as { startedAt: string }).startedAt) >= savedAt,
          ) as { entries: Array<Record<string, string | null>> } | undefined;
      await socket.call("server.updateSettings", {
        patch: {
          storageCleanup: rules,
          projectSettingsOverrides: Object.fromEntries(
            Object.entries(overrides).map(([id, own]) => [id, { worktreeCleanup: own }]),
          ),
        } as Json,
      });
      const deadline = Date.now() + 240_000;
      while (applied() === undefined && Date.now() < deadline) await sleep(200);
      await sleep(3_000);
      const report = applied();
      if (report === undefined) throw new Error(`${kind}: no report`);
      for (const entry of report.entries) {
        seen[`${pass} report: ${entry.threadTitle}`] = {
          outcome: entry.outcome,
          reason: (entry.reason ?? "")
            .replaceAll(run, "<run>")
            .replaceAll(run.replaceAll("\\", "/"), "<run>")
            .replaceAll(`/${kind}/`, "/<side>/")
            .replaceAll(`\\${kind}\\`, "\\<side>\\"),
        };
      }
    });
  }

  down = "no";

  // "No pull request" is remembered for minutes: the status polls that follow
  // do not ask GitHub again. No cleanup runs meanwhile.
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), bareSettings);
  // A branch no chat owns, so nothing but these reads asks about it.
  const cwd = NodePath.join(run, kind, "worktrees", "widgets", "lookup");
  git(projects.widgets, "worktree", "add", "-q", "-b", "wt/lookup", cwd, "main");
  commit(cwd, "lookup");
  publish(cwd, bare(kind, "widgets"), "wt/lookup");
  // A branch cut from `main` has no pull request of its own until it is pushed
  // under its own name; `main`'s is not it.
  const cutFrom = (name: string) => {
    const path = NodePath.join(run, kind, "worktrees", "widgets", name);
    git(projects.widgets, "worktree", "add", "-q", "-b", `wt/${name}`, path, "main");
    git(path, "branch", "-q", "--set-upstream-to=origin/main", `wt/${name}`);
    return path;
  };
  const cut = cutFrom("cut");
  const pushedCut = cutFrom("pushed-cut");
  git(pushedCut, "push", "-q", bare(kind, "widgets"), "wt/pushed-cut");
  git(pushedCut, "update-ref", "refs/remotes/origin/wt/pushed-cut", "wt/pushed-cut");
  for (const [head, base] of [
    ["main", "release"],
    ["wt/pushed-cut", "main"],
  ] as const) {
    pulls.push({
      head,
      base,
      headOwner: "acme",
      headRepo: "widgets",
      state: "OPEN",
      sha: "3".repeat(40),
    });
  }
  await withServer(async (socket) => {
    for (const [name, path] of [
      ["cut from main", cut],
      ["cut from main and pushed", pushedCut],
    ] as const) {
      const reply = outcomeOf(
        await socket.call("vcs.refreshStatus", { cwd: path }),
        (value) => value,
      ) as { success?: { pr?: { headRef?: string } | null } };
      seen[`pull request of a branch ${name}`] = reply.success?.pr?.headRef ?? null;
    }
    const asked = () => requests[kind].filter((each) => each.body.includes("wt/lookup")).length;
    const before = asked();
    await socket.call("vcs.refreshStatus", { cwd });
    seen["lookups on refresh"] = asked() - before;
    socket.send("subscribeVcsStatus", { cwd });
    await sleep(100_000);
    seen["lookups after a hundred seconds of polls"] = asked() - before;
  });

  for (const [name, path] of paths) {
    const stayed = NodeFS.existsSync(path);
    seen[`left: ${name}`] = stayed;
    if (stayed === REMOVED.has(name)) unsafe.push(`${name} ${stayed ? "stayed" : "was removed"}`);
  }
  return { seen, unsafe };
}

ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);
const node = await side("node");
const rust = await side("rust");
NodeFS.writeFileSync(
  NodePath.join(run, "seen.json"),
  JSON.stringify({ node: node.seen, rust: rust.seen }, null, 1),
);
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node.seen), ...Object.keys(rust.seen)])) {
  const [left, right] = [JSON.stringify(node.seen[name]), JSON.stringify(rust.seen[name])];
  if (left === right) passed += 1;
  else {
    failed += 1;
    console.log(`DIFFER  ${name}\n  node=${left}\n  rust=${right}`);
  }
}
for (const [kind, result] of [
  ["node", node],
  ["rust", rust],
] as const) {
  for (const problem of result.unsafe) {
    failed += 1;
    console.log(`UNSAFE  ${kind}: ${problem}`);
  }
}
console.log(`Merged worktree cleanup socket comparison: ${passed} passed, ${failed} failed.`);
// The stand-in GitHub keeps listening.
process.exit(failed === 0 ? 0 : 1);
