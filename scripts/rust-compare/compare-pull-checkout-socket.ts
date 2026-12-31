#!/usr/bin/env node
// Compares `git.resolvePullRequest` and `git.preparePullRequestThread` on the
// Node and Rust servers over their sockets: forks, merged pull requests,
// reused worktrees and refusals. Remotes are local bare repositories behind a
// stand-in `ssh`, GitHub is a stand-in, and no agent is run.
//
//   node scripts/rust-compare/compare-pull-checkout-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub, NotFound } from "./fake-github.ts";
import { type ApiRequest, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const workspace = openGithubWorkspace("pull-checkout");
const { git, repository, scenario, finish, ghRules, apis, stateDir, run, sleep } = workspace;

const slashed = (path: string) => path.replaceAll("\\", "/");
const ssh = NodePath.join(run, "ssh-serve.exe");
NodeChildProcess.execFileSync("rustc", [
  "-O",
  "-o",
  ssh,
  NodePath.join(import.meta.dirname, "ssh-serve-shim.rs"),
]);
const realGit = NodeChildProcess.execFileSync("where", ["git"], { encoding: "utf8" })
  .split(/\r?\n/)[0]!
  .trim();
const sshEnv = (kind: Kind) => ({
  GIT_SSH: ssh,
  GIT_SSH_VARIANT: "simple",
  GIT_ALLOW_PROTOCOL: "file:ssh",
  SSH_SHIM_ROOT: NodePath.join(run, "remotes", kind),
  GIT_SHIM_REAL: realGit,
});

const bare = (kind: Kind, owner: string, name: string) =>
  NodePath.join(run, "remotes", kind, owner, name);

interface Pull {
  readonly number: number;
  readonly head: string;
  readonly base: string;
  readonly headOwner: string;
  readonly headRepo: string;
  state: "OPEN" | "CLOSED" | "MERGED";
  sha: string;
}
const pulls: Record<Kind, Pull[]> = { node: [], rust: [] };

const commit = (path: string, file: string, content: string, message: string) => {
  NodeFS.writeFileSync(NodePath.join(path, file), content);
  git(path, "add", "-A");
  git(path, "commit", "-q", "-m", message);
  return git(path, "rev-parse", "HEAD").trim();
};

/**
 * A checkout of `acme/<name>` and, in the bare repositories, the pull requests
 * the stand-in GitHub knows: heads in the repository, in a fork, and merged.
 */
function world(kind: Kind, name: string) {
  const path = repository(`${kind}-${name}`);
  // The servers' Git sees the system settings, so the repository states its own.
  git(path, "config", "core.autocrlf", "false");
  git(run, "init", "-q", "--bare", bare(kind, "acme", name));
  git(path, "remote", "add", "origin", `git@github.com:acme/${name}`);
  git(path, "push", "-q", bare(kind, "acme", name), "main");
  git(path, "update-ref", "refs/remotes/origin/main", "main");
  git(path, "branch", "-q", "--set-upstream-to=origin/main", "main");
  git(path, "remote", "set-head", "origin", "main");

  const author = repository(`${kind}-${name}-author`);
  git(author, "remote", "add", "base", bare(kind, "acme", name));
  git(author, "fetch", "-q", "base");
  git(author, "reset", "-q", "--hard", "base/main");
  git(run, "clone", "-q", "--bare", bare(kind, "acme", name), bare(kind, "octocat", name));
  const add = (number: number, head: string, headOwner: string, state: Pull["state"] = "OPEN") => {
    git(author, "checkout", "-q", "-B", `work-${number}`, "base/main");
    const sha = commit(author, `${head.replaceAll("/", "-")}.txt`, `${number}\n`, `Work ${number}`);
    git(author, "push", "-q", bare(kind, headOwner, name), `HEAD:refs/heads/${head}`);
    git(author, "push", "-q", "base", `HEAD:refs/pull/${number}/head`);
    pulls[kind].push({
      number: number + (name === "local" ? 100 : 0),
      head,
      base: "main",
      headOwner,
      headRepo: name,
      state,
      sha,
    });
    if (name === "local") {
      git(author, "push", "-q", "base", `HEAD:refs/pull/${number + 100}/head`);
    }
    return sha;
  };
  add(1, "feature/one", "acme");
  add(2, "feature/two", "octocat");
  add(3, "main", "octocat");
  add(4, "done", "acme", "MERGED");
  add(5, "gone", "acme", "CLOSED");
  /** Moves a pull request's head on by one commit. */
  const advance = (number: number) => {
    const pull = pulls[kind].find((found) => found.number === number && found.headRepo === name)!;
    const local = number % 100;
    git(author, "checkout", "-q", "-B", `work-${local}`, pull.sha);
    pull.sha = commit(author, "more.txt", `${number} ${pull.sha}\n`, "More");
    git(
      author,
      "push",
      "-q",
      "-f",
      bare(kind, pull.headOwner, name),
      `HEAD:refs/heads/${pull.head}`,
    );
    git(author, "push", "-q", "-f", "base", `HEAD:refs/pull/${number}/head`);
  };
  return { path, advance };
}

const fake = (kind: Kind) => {
  const node = (pull: Pull) => ({
    __typename: "PullRequest",
    id: `PR_${pull.headRepo}_${pull.number}`,
    number: pull.number,
    title: `Change ${pull.number}`,
    url: `https://github.com/acme/${pull.headRepo}/pull/${pull.number}`,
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
  });
  return createFakeGitHub({
    viewer: { login: "octocat" },
    rest: (request: ApiRequest, url: URL) => {
      const listed = /^\/repos\/acme\/([^/]+)\/pulls$/.exec(url.pathname);
      if (request.method === "GET" && listed) {
        const [owner, branch] = url.searchParams.get("head")!.split(":");
        const open = url.searchParams.get("state") === "open";
        const repo = (login: string) => ({
          name: listed[1],
          full_name: `${login}/${listed[1]}`,
          owner: { login, type: "User" },
        });
        return {
          body: pulls[kind]
            .filter(
              (p) =>
                p.headRepo === listed[1] &&
                p.head === branch &&
                p.headOwner === owner &&
                (!open || p.state === "OPEN"),
            )
            .map((p) => ({
              number: p.number,
              title: `Change ${p.number}`,
              html_url: `https://github.com/acme/${p.headRepo}/pull/${p.number}`,
              state: p.state === "OPEN" ? "open" : "closed",
              draft: false,
              merged_at: p.state === "MERGED" ? "2026-01-02T00:00:00Z" : null,
              closed_at: p.state === "OPEN" ? null : "2026-01-02T00:00:00Z",
              updated_at: "2026-01-01T00:00:00Z",
              base: { ref: p.base, repo: repo("acme") },
              head: { ref: p.head, sha: p.sha, repo: repo(p.headOwner) },
            })),
        };
      }
      const found = /^\/repos\/([^/]+)\/([^/]+)$/.exec(request.url.split("?")[0]!);
      if (request.method !== "GET" || !found) return undefined;
      const [, owner, name] = found;
      return {
        body: {
          full_name: `${owner}/${name}`,
          html_url: `git@github.com:${owner}/${name}`,
          clone_url: `git@github.com:${owner}/${name}.git`,
          ssh_url: `git@github.com:${owner}/${name}`,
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
        pullRequest: ({ number }: { number: number }) => {
          const pull = pulls[kind].find((p) => p.headRepo === name && p.number === number);
          return pull ? node(pull) : new NotFound("Could not resolve to a PullRequest.");
        },
        pullRequests: ({ headRefName, states }: { headRefName: string; states: string[] }) => {
          const nodes = pulls[kind]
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
};
const fakes = { node: fake("node"), rust: fake("rust") };
apis.node = fakes.node.api;
apis.rust = fakes.rust.api;

await workspace.seed([]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);
// The Rust server makes its state folder itself and refuses one made for it.
await (await workspace.start("rust", 0)).stop();
for (const kind of ["node", "rust"] as const) {
  NodeFS.mkdirSync(stateDir(kind), { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(stateDir(kind), "settings.json"),
    JSON.stringify({
      providers: { codex: { enabled: false }, claudeAgent: { enabled: false } },
    }),
  );
}

const steps = (kind: Kind) =>
  scenario(
    kind,
    async ({ socket, record }) => {
      // Each side keeps its worktrees in its own data folder.
      const worktrees = [NodePath.join(run, "node", "worktrees"), NodePath.join(run, "worktrees")];
      const placed = (value: unknown) => {
        let text = JSON.stringify(value) ?? "null";
        for (const folder of worktrees) {
          for (const spelling of [folder.replaceAll("\\", "\\\\"), slashed(folder)]) {
            text = text.replaceAll(spelling, "<worktrees>");
          }
        }
        for (const folder of ["shared", "local"]) {
          text = text.replaceAll(`${kind}-${folder}`, `<side>-${folder}`);
        }
        // A worktree's folder ends in a hash of where its repository is.
        return JSON.parse(text.replace(/-[0-9a-f]{16}(?![0-9a-z])/g, "-<hash>")) as unknown;
      };
      const state = (path: string) => {
        const read = (...args: string[]) => {
          try {
            return git(path, ...args).trim();
          } catch {
            return null;
          }
        };
        return placed({
          head: read("rev-parse", "--abbrev-ref", "HEAD"),
          at: read("log", "-1", "--format=%s"),
          status: read("status", "--porcelain"),
          diff: read("diff"),
          // A fork's remote HEAD appears when the status read after the checkout
          // fetches it, which neither server waits for.
          refs: read("for-each-ref", "--format=%(refname) %(upstream) %(worktreepath)")?.replace(
            /^refs\/remotes\/octocat\/HEAD.*\n/m,
            "",
          ),
          config: read("config", "--get-regexp", "^(branch|remote)\\."),
        });
      };
      const call = async (label: string, tag: string, payload: Json) => {
        const reply = await socket.call(tag, payload);
        const result = workspace.outcomeOf(reply, (value) => value) as { failure?: string };
        const sideless = JSON.stringify(result).replace(
          /(work|repos|remotes)([\\/]+)(?:node|rust)\b/g,
          "$1$2<side>",
        );
        record(label, result.failure === "Die" ? { failure: "Die" } : placed(JSON.parse(sideless)));
      };
      const resolve = (label: string, cwd: string, reference: string) =>
        call(`resolve ${label}`, "git.resolvePullRequest", { cwd, reference });
      const prepare = async (
        label: string,
        cwd: string,
        reference: string,
        mode: "local" | "worktree",
        extra: Json = {},
      ) => {
        await call(`prepare ${label}`, "git.preparePullRequestThread", {
          cwd,
          reference,
          mode,
          ...extra,
        });
        // Both servers reread the status, which fetches, without waiting for it.
        await sleep(6_000);
        record(`prepare ${label}: repository`, state(cwd));
      };

      const shared = world(kind, "shared");
      for (const [label, reference] of [
        ["by number", "1"],
        ["by hash", " #2 "],
        ["by address", "https://github.com/acme/shared/pull/3"],
        ["by branch", "feature/one"],
        ["by a fork's branch", "octocat:feature/two"],
        ["merged", "4"],
        ["closed branch", "gone"],
        ["missing", "99"],
        ["missing branch", "nothing"],
        ["blank", "  "],
      ] as const) {
        await resolve(label, shared.path, reference);
      }
      await resolve("outside a repository", run, "1");

      // In folders of their own, so each checkout starts clean.
      const local = world(kind, "local");
      NodeFS.writeFileSync(NodePath.join(local.path, "README.md"), "changed\n");
      await prepare("here with changes", local.path, "101", "local");
      git(local.path, "checkout", "-q", "README.md");
      await prepare("here", local.path, "101", "local");
      local.advance(101);
      git(local.path, "checkout", "-q", "main");
      await prepare("here again, moved on", local.path, "101", "local");
      await prepare("here from a fork", local.path, "102", "local");
      await prepare("here from a fork's main", local.path, "103", "local");
      await prepare("here, merged", local.path, "104", "local");

      await prepare("a worktree", shared.path, "1", "worktree");
      await prepare("the same worktree", shared.path, "1", "worktree");
      shared.advance(1);
      await prepare("the worktree, moved on", shared.path, "1", "worktree");
      // The folder is deleted by hand, so Git still reserves the branch for it.
      // Another worktree is on a drive that is away and must stay registered.
      const branchFolder = () =>
        git(
          shared.path,
          "for-each-ref",
          "--format=%(worktreepath)",
          "refs/heads/feature/one",
        ).trim();
      const away = NodePath.join(shared.path, "..", "away");
      git(shared.path, "worktree", "add", "-q", "-b", "away", away, "main");
      NodeFS.renameSync(away, `${away}-unplugged`);
      NodeFS.rmSync(branchFolder(), { recursive: true, force: true });
      await prepare("a worktree deleted by hand", shared.path, "1", "worktree");
      const registered = git(shared.path, "worktree", "list", "--porcelain");
      if (!NodeFS.existsSync(branchFolder()) || !registered.includes("refs/heads/away")) {
        console.log(`FAIL ${kind}: a deleted worktree was not checked out again, or one was lost`);
        process.exitCode = 1;
      }
      NodeFS.renameSync(`${away}-unplugged`, away);
      git(shared.path, "worktree", "remove", "--force", away);
      git(shared.path, "branch", "-q", "-D", "away");
      await prepare("a fork's worktree", shared.path, "2", "worktree");
      await prepare("a fork's main", shared.path, "3", "worktree");
      await prepare("a merged one", shared.path, "4", "worktree");
      await prepare("a closed one", shared.path, "5", "worktree");
      git(shared.path, "branch", "-q", "kept", "main");
      await prepare("missing", shared.path, "99", "worktree");
      git(shared.path, "checkout", "-q", "-b", "other");
      const held = git(
        shared.path,
        "for-each-ref",
        "--format=%(worktreepath)",
        "refs/heads/feature/one",
      );
      git(shared.path, "worktree", "remove", "--force", held.trim());
      git(shared.path, "branch", "-q", "-f", "feature/one", "main");
      await prepare("a branch already there", shared.path, "1", "worktree");
      const closed = git(
        shared.path,
        "for-each-ref",
        "--format=%(worktreepath)",
        "refs/heads/gone",
      );
      git(shared.path, "worktree", "remove", "--force", closed.trim());
      git(shared.path, "checkout", "-q", "gone");
      await prepare("checked out here", shared.path, "5", "worktree");
      await prepare("outside a repository", run, "1", "worktree");
      record("fake GitHub lacks", [...fakes[kind].lacking].toSorted());
    },
    sshEnv(kind),
  );

const node = await steps("node");
const rust = await steps("rust");
finish("pull checkout", node, rust, {
  command: (command) =>
    command
      .replace(/refs\/ocean\/fetch-ref\/[0-9a-f-]+/g, "refs/ocean/fetch-ref/<id>")
      .replace(/<run>[\\/](?:node[\\/])?worktrees[\\/](?:node|rust)-/g, "<worktrees>\\<side>-")
      .replace(/-[0-9a-f]{16}(?![0-9a-z])/g, "-<hash>"),
  known: [
    [
      /^git (rev-parse --show-toplevel$|-C \S+ (rev-parse --show-toplevel|remote -v|config --get-regexp )|version$|(-C \. )?var GIT_CONFIG_)/,
      "the joined server names repositories with Git calls of its own",
    ],
    [
      /rev-parse --verify -q HEAD$/,
      "Rust asks Git for HEAD to tell whether a merged branch shipped",
    ],
    [
      /^request .*"query":"query PullRequestsByHead.*"_0_states":\["OPEN","CLOSED","MERGED"\]/,
      "the status read after a checkout looks the default branch up by GraphQL, Node by REST",
    ],
  ],
});
