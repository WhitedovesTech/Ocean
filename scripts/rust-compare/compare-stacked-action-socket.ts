#!/usr/bin/env node
// Compares `git.runStackedAction` on the Node and Rust servers over their
// sockets: commit, push and pull request with hooks, refusals and cancelling.
// Remotes are local bare repositories behind a stand-in `ssh`, GitHub is a
// stand-in, and so is the `codex` that writes the messages; what it was asked is compared too.
//
//   node scripts/rust-compare/compare-stacked-action-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type ApiRequest, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const workspace = openGithubWorkspace("stacked-action");
const { git, repository, scenario, finish, ghRules, apis, stateDir, sleep, run } = workspace;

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

const codex = NodePath.join(run, "codex.cmd");
const script = NodePath.join(run, "codex.mjs");
NodeFS.writeFileSync(
  script,
  `import * as fs from "node:fs";
const args = process.argv.slice(2);
if (args.includes("mcp")) {
  process.stdout.write("[]");
} else if (args.includes("exec")) {
  let prompt = "";
  for await (const chunk of process.stdin) prompt += chunk;
  const after = (flag) => args[args.indexOf(flag) + 1];
  const state = process.env.FAKE_TEXT;
  if (fs.existsSync(state + ".hold")) await new Promise((resolve) => setTimeout(resolve, 60_000));
  fs.appendFileSync(state + ".log", JSON.stringify({
    model: after("--model"),
    schema: fs.readFileSync(after("--output-schema"), "utf8"),
    prompt,
  }) + "\\n");
  const request = prompt.includes("change request content");
  const reply = fs.existsSync(state + ".reply")
    ? fs.readFileSync(state + ".reply", "utf8")
    : JSON.stringify(request
      ? { title: "Add the widgets", body: "## Summary\\n- widgets\\n\\n## Testing\\n- Not run\\n" }
      : { subject: "Add widgets.", body: "- one\\n", branch: "add widgets" });
  fs.writeFileSync(after("--output-last-message"), reply);
} else {
  await import(${JSON.stringify(`file:///${slashed(NodePath.join(import.meta.dirname, "fake-codex.mjs"))}`)});
}
`,
);
NodeFS.writeFileSync(codex, `@echo off\r\nnode "${script}" %*\r\n`);

const bare = (kind: Kind, name: string) => NodePath.join(run, "remotes", kind, "acme", name);

/** A checkout of its own bare `origin`, which GitHub's address leads to. */
function checkout(kind: Kind, name: string, pushed = true) {
  const path = repository(`${kind}-${name}`);
  git(run, "init", "--bare", bare(kind, name));
  git(path, "remote", "add", "origin", `git@github.com:acme/${name}`);
  if (pushed) {
    git(path, "push", "-q", bare(kind, name), "main");
    git(path, "update-ref", "refs/remotes/origin/main", "main");
    git(path, "branch", "-q", "--set-upstream-to=origin/main", "main");
    git(path, "remote", "set-head", "origin", "main");
  }
  return path;
}

const write = (path: string, file: string, content: string) => {
  NodeFS.mkdirSync(NodePath.dirname(NodePath.join(path, file)), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(path, file), content);
};
const hook = (path: string, name: string, body: string) =>
  NodeFS.writeFileSync(NodePath.join(path, ".git", "hooks", name), `#!/bin/sh\n${body}\n`);

const state = (path: string) => {
  const read = (...args: string[]) => {
    try {
      return git(path, ...args).trim();
    } catch {
      return null;
    }
  };
  return {
    head: read("rev-parse", "--abbrev-ref", "HEAD"),
    log: read("log", "--all", "--format=%s|%b|%D", "--topo-order"),
    status: read("status", "--porcelain"),
    staged: read("diff", "--cached", "--name-status"),
    branchConfig: read("config", "--get-regexp", "^branch\\."),
    lock: NodeFS.existsSync(NodePath.join(path, ".git", "index.lock")),
  };
};

/** The pull requests the stand-in GitHub holds, for each side. */
const pulls: Record<Kind, Json[]> = { node: [], rust: [] };
const repositoryBody = (name: string) => ({
  full_name: name,
  html_url: `https://github.com/${name}`,
  clone_url: `https://github.com/${name}.git`,
  ssh_url: `git@github.com:${name}.git`,
  default_branch: "main",
});
const rest = (kind: Kind) => (request: ApiRequest) => {
  const path = request.url.split("?")[0]!;
  const found = /^\/repos\/([^/]+\/[^/]+)(\/pulls)?$/.exec(path);
  if (request.method === "GET" && found && !found[2]) return { body: repositoryBody(found[1]!) };
  if (request.method === "GET" && path === "/user") return { body: { login: "octocat" } };
  if (request.method === "POST" && found?.[2]) {
    const input = JSON.parse(request.body) as Record<string, string>;
    if (input.title === "Refused") {
      return { status: 422, body: { message: "Validation Failed" } };
    }
    const number = pulls[kind].length + 1;
    const head = input.head!.split(":").at(-1)!;
    const pull = {
      number,
      title: input.title,
      html_url: `https://github.com/${found[1]}/pull/${number}`,
      url: `https://github.com/${found[1]}/pull/${number}`,
      state: "open",
      draft: false,
      merged_at: null,
      updated_at: "2026-01-01T00:00:00Z",
      base: { ref: input.base, repo: repositoryBody(found[1]!) },
      head: { ref: head, sha: "0".repeat(40), repo: repositoryBody(found[1]!) },
      repository: found[1],
    };
    pulls[kind].push(pull);
    return { status: 201, body: pull };
  }
  return { status: 404, body: { message: "Not Found" } };
};
/** Node's and Rust's queries, answered against GitHub's published schema. */
const fake = (kind: Kind) =>
  createFakeGitHub({
    viewer: { login: "octocat" },
    rest: rest(kind),
    root: {
      rateLimit: () => ({
        cost: 1,
        limit: 5000,
        remaining: 4999,
        used: 1,
        nodeCount: 1,
        resetAt: "2030-01-01T00:00:00Z",
      }),
      repository: ({ owner, name }: { owner: string; name: string }) => ({
        nameWithOwner: `${owner}/${name}`,
        pullRequests: ({ headRefName }: { headRefName: string }) => {
          const nodes = pulls[kind]
            .filter(
              (pull) =>
                pull.repository === `${owner}/${name}` &&
                (pull.head as { ref: string }).ref === headRefName,
            )
            .map((pull) => ({
              __typename: "PullRequest",
              id: `PR_${String(pull.number)}`,
              number: pull.number,
              title: pull.title,
              url: pull.html_url,
              state: "OPEN",
              isDraft: false,
              updatedAt: pull.updated_at,
              closedAt: null,
              mergedAt: null,
              baseRefName: (pull.base as { ref: string }).ref,
              headRefName,
              headRefOid: (pull.head as { sha: string }).sha,
              isCrossRepository: false,
              headRepository: { nameWithOwner: pull.repository, name, owner: { login: owner } },
              headRepositoryOwner: { __typename: "User", login: owner },
            }));
          return {
            nodes,
            totalCount: nodes.length,
            pageInfo: { hasNextPage: false, endCursor: null },
          };
        },
      }),
    },
  });
const fakes = { node: fake("node"), rust: fake("rust") };
apis.node = fakes.node.api;
apis.rust = fakes.rust.api;

const rules = [
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
] as const;

const commitTime = "1700000100 +0000";
const serverExtra = (kind: Kind) => ({
  GIT_AUTHOR_NAME: "Compare",
  GIT_AUTHOR_EMAIL: "compare@example.invalid",
  GIT_COMMITTER_NAME: "Compare",
  GIT_COMMITTER_EMAIL: "compare@example.invalid",
  GIT_AUTHOR_DATE: commitTime,
  GIT_COMMITTER_DATE: commitTime,
  FAKE_TEXT: NodePath.join(run, `text-${kind}`),
  ...sshEnv(kind),
});

await workspace.seed([]);
ghRules(rules);
// The Rust server makes its state folder itself and refuses one made for it.
await (await workspace.start("rust", 0)).stop();
for (const kind of ["node", "rust"] as const) {
  NodeFS.mkdirSync(stateDir(kind), { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(stateDir(kind), "settings.json"),
    JSON.stringify({
      providers: { codex: { binaryPath: codex }, claudeAgent: { enabled: false } },
    }),
  );
}

const only = process.env.ONLY?.split(",");

const steps = (kind: Kind) =>
  scenario(
    kind,
    async ({ socket, record, limited }) => {
      let actions = 0;
      const text = NodePath.join(run, `text-${kind}`);
      const events = async (on: typeof socket, label: string, payload: Json) => {
        const id = on.send("git.runStackedAction", payload);
        const queue = await on.until(
          id,
          (seen) => seen.some((message) => "exit" in message),
          label,
        );
        const chunks = queue.filter((message) => !("exit" in message));
        const exit = queue.find((message) => "exit" in message) as {
          exit: { _tag: string; cause?: Array<{ _tag: string; error?: Json }> };
        };
        record(
          label,
          chunks.map((event) =>
            "durationMs" in event ? { ...event, durationMs: typeof event.durationMs } : event,
          ),
        );
        record(
          `${label}: exit`,
          exit.exit._tag === "Success"
            ? "Success"
            : { cause: exit.exit.cause?.[0]?._tag, error: exit.exit.cause?.[0]?.error ?? null },
        );
      };
      const act = async (label: string, path: string, action: string, extra: Json = {}) => {
        if (only && !only.some((part) => label.includes(part))) return;
        await events(socket, label, { actionId: `a-${++actions}`, cwd: path, action, ...extra });
        record(`${label}: repository`, state(path));
      };

      // Commit.
      const main = checkout(kind, "commit");
      await act("commit nothing", main, "commit");
      await act("commit nothing, with a message", main, "commit", { commitMessage: "Nothing" });
      write(main, "a.txt", "one\n");
      write(main, "sub/b.txt", "two\n");
      await act("commit all, written by the model", main, "commit");
      write(main, "a.txt", "changed\n");
      write(main, "sub/b.txt", "changed\n");
      write(main, "c.txt", "three\n");
      git(main, "add", "c.txt");
      await act("commit some files", main, "commit", {
        commitMessage: "Some files\n\nWith a body.",
        filePaths: ["a.txt"],
      });
      hook(
        main,
        "pre-commit",
        "echo checking; echo '  warned' >&2; printf '\\033[31mred\\033[0m\\n'",
      );
      hook(main, "post-commit", "exit 0");
      await act("commit with talking hooks", main, "commit", { commitMessage: "Hooks" });
      write(main, "d.txt", "four\n");
      git(main, "add", "d.txt");
      write(main, "e.txt", "five\n");
      hook(main, "pre-commit", "echo no >&2; exit 1");
      await act("commit refused by a hook", main, "commit", { commitMessage: "Refused" });
      await act("commit some files refused by a hook", main, "commit", {
        commitMessage: "Refused",
        filePaths: ["e.txt"],
      });
      hook(main, "pre-commit", "exit 0");
      hook(main, "commit-msg", 'echo "reworded" > "$1"');
      await act("commit reworded by a hook", main, "commit", { commitMessage: "Before" });
      NodeFS.rmSync(NodePath.join(main, ".git", "hooks", "commit-msg"));
      // Node's watch of Git's trace sometimes hears a hook while it runs, so
      // only the steps about hooks have any.
      for (const name of ["pre-commit", "post-commit"]) {
        NodeFS.rmSync(NodePath.join(main, ".git", "hooks", name));
      }
      NodeFS.writeFileSync(text + ".reply", "not json");
      write(main, "f.txt", "six\n");
      await act("commit with an unreadable reply", main, "commit");
      NodeFS.rmSync(text + ".reply");
      await act("commit on a moved branch", main, "commit", {
        commitMessage: "x",
        expectedBranch: "elsewhere",
      });
      await act("commit on a feature branch", main, "commit", { featureBranch: true });
      await act("feature branch with nothing", main, "commit", { featureBranch: true });
      write(main, "g.txt", "seven\n");
      await act("commit on a second feature branch", main, "commit", {
        featureBranch: true,
        commitMessage: "Add widgets",
      });
      git(main, "checkout", "-q", "--detach");
      write(main, "h.txt", "eight\n");
      await act("commit detached", main, "commit", { commitMessage: "Detached" });
      await act("push detached", main, "push");
      await act("pull request detached", main, "create_pr");
      await act("commit and push detached", main, "commit_push", { commitMessage: "x" });

      // Push.
      const pushes = checkout(kind, "push");
      await act("push nothing new", pushes, "push");
      write(pushes, "a.txt", "one\n");
      await act("commit and push", pushes, "commit_push", { commitMessage: "Push me" });
      git(pushes, "checkout", "-q", "-b", "topic");
      write(pushes, "b.txt", "two\n");
      await act("publish a new branch", pushes, "commit_push", { commitMessage: "New branch" });
      NodeFS.writeFileSync(
        NodePath.join(bare(kind, "push"), "hooks", "pre-receive"),
        "#!/bin/sh\necho 'not here' >&2\nexit 1\n",
      );
      write(pushes, "c.txt", "three\n");
      await act("push refused by the remote", pushes, "commit_push", { commitMessage: "Refused" });
      NodeFS.rmSync(NodePath.join(bare(kind, "push"), "hooks", "pre-receive"));
      hook(pushes, "pre-push", "echo stop >&2; exit 3");
      await act("push refused by a local hook", pushes, "push");
      NodeFS.rmSync(NodePath.join(pushes, ".git", "hooks", "pre-push"));
      await act("push again", pushes, "push");
      git(pushes, "reset", "-q", "--hard", "HEAD~1");
      write(pushes, "d.txt", "four\n");
      await act("push behind the remote", pushes, "commit_push", { commitMessage: "Behind" });
      git(pushes, "remote", "set-url", "origin", "git@github.com:acme/nowhere");
      await act("push to a missing remote", pushes, "push");
      const alone = repository(`${kind}-alone`);
      await act("push with no remote", alone, "push");
      write(alone, "a.txt", "one\n");
      await act("commit and push with no remote", alone, "commit_push", { commitMessage: "x" });
      const unpublished = checkout(kind, "unpublished", false);
      await act("publish main", unpublished, "push");

      // Pull requests.
      const requests = checkout(kind, "requests");
      write(requests, "a.txt", "one\n");
      await act("pull request from the base", requests, "commit_push_pr", { commitMessage: "x" });
      await act("push then pull request", requests, "commit_push_pr", {
        featureBranch: true,
      });
      await act("pull request already open", requests, "create_pr");
      write(requests, "b.txt", "two\n");
      await act("push to an open pull request", requests, "commit_push", { commitMessage: "More" });
      git(requests, "checkout", "-q", "main");
      git(requests, "checkout", "-q", "-b", "second");
      await act("pull request with nothing new", requests, "create_pr");
      write(requests, ".github/pull_request_template.md", "## What\n<!-- say -->\n");
      write(requests, "c.txt", "three\n");
      await act("commit, push and pull request", requests, "commit_push_pr");
      git(requests, "checkout", "-q", "-b", "third");
      write(requests, "d.txt", "four\n");
      git(requests, "add", "-A");
      git(requests, "commit", "-q", "-m", "Third");
      NodeFS.writeFileSync(text + ".reply", JSON.stringify({ title: "Refused", body: "x" }));
      await act("pull request refused", requests, "create_pr");
      NodeFS.rmSync(text + ".reply");

      // Cancel: a hook that waits, then a model that waits.
      const slow = checkout(kind, "slow");
      write(slow, "a.txt", "one\n");
      write(slow, "kept.txt", "kept\n");
      git(slow, "add", "kept.txt");
      const stop = async (label: string, extra: Json, ready: () => boolean) => {
        if (only && !only.some((part) => label.includes(part))) return;
        const id = socket.send("git.runStackedAction", {
          actionId: `a-${++actions}`,
          cwd: slow,
          action: "commit",
          ...extra,
        });
        for (let waited = 0; !ready(); waited++) {
          if (waited > 1_000) throw new Error(`${label}: never started`);
          await sleep(20);
        }
        socket.interrupt(id);
        await socket.until(id, (seen) => seen.some((message) => "exit" in message), label);
        await sleep(2_000);
        record(`${label}: repository`, state(slow));
      };
      const marker = NodePath.join(run, `hook-${kind}`);
      hook(
        slow,
        "pre-commit",
        `touch '${slashed(marker)}'; sleep 6; touch '${slashed(marker)}.late'`,
      );
      await stop("cancel during a hook", { commitMessage: "Slow" }, () =>
        NodeFS.existsSync(marker),
      );
      await sleep(6_000);
      record("cancel during a hook: the hook ran on", NodeFS.existsSync(`${marker}.late`));
      NodeFS.rmSync(NodePath.join(slow, ".git", "hooks", "pre-commit"));
      NodeFS.writeFileSync(text + ".hold", "");
      await stop("cancel while the message is written", {}, () => true);
      NodeFS.rmSync(text + ".hold");

      await act("not a repository", run, "commit");
      await events(socket, "unknown action", { actionId: "x", cwd: slow, action: "merge" });
      await events(socket, "blank message", {
        actionId: "y",
        cwd: slow,
        action: "commit",
        commitMessage: "  ",
      });
      await events(socket, "no files", {
        actionId: "z",
        cwd: slow,
        action: "commit",
        filePaths: [],
      });
      await events(await limited(["orchestration:read"]), "without permission", {
        actionId: "r",
        cwd: slow,
        action: "commit",
      });

      const asked = NodeFS.existsSync(`${text}.log`)
        ? NodeFS.readFileSync(`${text}.log`, "utf8").trim().split("\n")
        : [];
      asked.forEach((line, index) => record(`model request ${index}`, JSON.parse(line)));
      record("fake GitHub lacks", [...fakes[kind].lacking].toSorted());
      record(
        "pull requests opened",
        pulls[kind].map((pull) => [pull.title, pull.base, pull.head, pull.repository]),
      );
    },
    serverExtra(kind),
  );

const node = await steps("node");
const rust = await steps("rust");
finish("stacked action", node, rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|-C \S+ (rev-parse --show-toplevel|remote -v|config --get-regexp )|version$|(-C \. )?var GIT_CONFIG_)/,
      "the joined server names repositories with Git calls of its own",
    ],
    [
      /^request .*"query":"query PullRequestsByHead.*"_0_states":\["OPEN","CLOSED","MERGED"\]/,
      "the status read after an action looks the default branch up by GraphQL, Node by REST",
    ],
  ],
});
