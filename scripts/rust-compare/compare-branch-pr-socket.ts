#!/usr/bin/env node
// Compares the pull request a branch status names on both servers, against a
// strict fake GitHub.
//   node scripts/rust-compare/compare-branch-pr-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("branch-pr");
const { repository, git, seed, scenario, finish, ghRules, apis, stateDir, sleep } = workspace;

/** A checkout on `branch`, which tracks the same name on `origin`. */
function checkout(folder: string, branch: string, remotes: Record<string, string>, tracks = true) {
  const path = repository(folder, remotes);
  if (branch !== "main") git(path, "checkout", "-b", branch);
  if (tracks) {
    git(path, "update-ref", `refs/remotes/origin/${branch}`, "HEAD");
    git(path, "config", `branch.${branch}.remote`, "origin");
    git(path, "config", `branch.${branch}.merge`, `refs/heads/${branch}`);
  }
  return path;
}

const widgets = { origin: "https://github.com/acme/widgets.git" };

/** `feature-7` pushed to a second remote, with `origin` another repository. */
function elsewhere(folder: string) {
  const path = checkout(
    folder,
    "feature-7",
    {
      origin: "https://github.com/acme/gadgets.git",
      "origin-1": "https://github.com/acme/widgets.git",
    },
    false,
  );
  git(path, "update-ref", "refs/remotes/origin-1/feature-7", "HEAD");
  git(path, "config", "branch.feature-7.remote", "origin-1");
  git(path, "config", "branch.feature-7.merge", "refs/heads/feature-7");
  return path;
}
const folders = {
  open: checkout("open", "feature-7", widgets),
  fork: checkout("fork", "typo", {
    origin: "https://github.com/contributor/widgets.git",
    upstream: "https://github.com/acme/widgets.git",
  }),
  none: checkout("none", "nothing", widgets),
  shipped: checkout("shipped", "shipped", widgets),
  main: checkout("main", "main", widgets),
  unpublished: checkout("unpublished", "feature-10", widgets, false),
  elsewhere: elsewhere("elsewhere"),
  // The only remote is not named `origin`, and the branch tracks nothing.
  sole: checkout("sole", "feature-7", { hub: "https://github.com/acme/widgets.git" }, false),
};
const shipped = git(folders.shipped, "rev-parse", "HEAD").trim();

type Intercept = Parameters<typeof createFakeGitHub>[0]["intercept"];
const createFake = (intercept?: Intercept) => {
  const world = createWorld({ shipped });
  return createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    ...(intercept === undefined ? {} : { intercept }),
  });
};

await seed(Object.entries(folders));
const signedIn = [
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
] as const;

const results: Record<Kind, Array<[string, unknown]>> = { node: [], rust: [] };
// The branch list digest is each server's own key for what it last listed.
const withoutDigest = ([step, value]: [string, unknown]): [string, unknown] => [
  step,
  JSON.parse(JSON.stringify(value).replace(/("refsDigest":)"[0-9a-f]+"/, '$1"<digest>"')),
];

/** Reads every checkout's status on both sides. */
async function suite(
  name: string,
  options: {
    intercept?: Intercept;
    rules?: Parameters<typeof ghRules>[0];
    token?: string;
  } = {},
) {
  ghRules(options.rules ?? signedIn);
  for (const kind of ["node", "rust"] as const) {
    const fake = createFake(options.intercept);
    apis[kind] = fake.api;
    const found = await scenario(kind, async ({ call }) => {
      // Written once the server has made its state folder private.
      const state = stateDir(kind);
      const saved =
        options.token === undefined
          ? {}
          : { sourceControlHosts: { github: { tokens: { "github.com": "\u2022".repeat(6) } } } };
      if (options.token !== undefined) {
        const part = (text: string) => Buffer.from(text).toString("base64url");
        const file = `source-control-${part("github")}-${part("tokens")}-${part("github.com")}.bin`;
        NodeFS.mkdirSync(NodePath.join(state, "secrets"), { recursive: true });
        NodeFS.writeFileSync(NodePath.join(state, "secrets", file), options.token);
      }
      // No fetching: nothing here has a remote to fetch from.
      NodeFS.writeFileSync(
        NodePath.join(state, "settings.json"),
        JSON.stringify({ automaticGitFetchInterval: 0, ...saved }),
      );
      await sleep(1_500);
      for (const [folder, cwd] of Object.entries(folders)) {
        await call(`${name}: ${folder}`, "vcs.refreshStatus", { cwd } as Json);
      }
    });
    results[kind].push(...found.map(withoutDigest), [
      `${name}: fake lacks`,
      [...fake.lacking].toSorted(),
    ]);
  }
}

await suite("signed in");
await suite("GitHub down", {
  intercept: () => ({ status: 500, body: { message: "Server Error" } }),
});
await suite("signed out", { rules: [] });
await suite("saved token", { rules: [], token: "settings-token" });

finish("Branch pull request comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
    [
      /rev-parse --verify -q HEAD$/,
      "Rust asks Git for HEAD to tell whether a merged branch shipped",
    ],
  ],
});
