#!/usr/bin/env node
// Chats that settle by the pull request of their branch, which no one linked:
// the Node server and the Rust server against the same fake GitHub.
//
//   node scripts/rust-compare/compare-settlement-pull-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("settlement-pull");
const { run, repository, git, seed, scenario, finish, ghRules, apis, stateDir, sleep } = workspace;

/** A clone of acme/widgets on a branch that is on the remote. */
function checkout(folder: string, branch: string) {
  const path = repository(folder, { origin: "https://github.com/acme/widgets.git" });
  git(path, "checkout", "-b", branch);
  git(path, "update-ref", `refs/remotes/origin/${branch}`, "HEAD");
  git(path, "config", `branch.${branch}.remote`, "origin");
  git(path, "config", `branch.${branch}.merge`, `refs/heads/${branch}`);
  return path;
}

const BRANCHES = { shipped: "shipped", open: "feature-7", none: "nothing" };
const folders = Object.fromEntries(
  Object.entries(BRANCHES).map(([name, branch]) => [name, checkout(name, branch)]),
);
const shipped = git(folders.shipped!, "rev-parse", "HEAD").trim();

await seed(Object.entries(folders));
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

/** Makes every chat older than the pull requests' ends would still allow. */
function age(database: string) {
  const db = new NodeSqlite.DatabaseSync(database);
  db.exec("PRAGMA busy_timeout = 10000");
  // The dates are stored in the record and beside it.
  db.prepare(
    `UPDATE orchestration_v2_projection_threads SET created_at = ?1, updated_at = ?1, payload_json =
       json_set(payload_json, '$.createdAt', ?1, '$.updatedAt', ?1)`,
  ).run("2020-01-01T00:00:00.000Z");
  db.close();
}

const results: Record<Kind, Array<[string, unknown]>> = { node: [], rust: [] };
for (const kind of ["node", "rust"] as const) {
  const world = createWorld({ shipped });
  apis[kind] = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
  }).api;
  results[kind] = await scenario(kind, async ({ socket, record }) => {
    const call = async (tag: string, payload: Json) =>
      JSON.stringify(await socket.call(tag, payload));
    await call("server.updateSettings", {
      patch: {
        automaticGitFetchInterval: 0,
        sidebarAutoSettleAfterDays: 3,
        sidebarAutoSettleKeepPullRequests: true,
      },
    });
    for (const [name, branch] of Object.entries(BRANCHES)) {
      const made = await call("orchestration.dispatchCommand", {
        type: "thread.create",
        commandId: `create-${name}`,
        threadId: name,
        projectId: name,
        title: name,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
      if (!made.includes('"Success"')) throw new Error(`${kind}: ${name} was not made: ${made}`);
    }
    // The Rust server was given a database of its own to start from.
    const stored =
      kind === "node"
        ? [NodePath.join(stateDir(kind), "statev2.sqlite")]
        : [
            NodePath.join(stateDir(kind), "statev2.sqlite"),
            NodePath.join(run, "seed-db", "statev2.sqlite"),
          ];
    for (const database of stored.filter((file) => NodeFS.existsSync(file))) age(database);
    const read = async (threadId: string) => {
      const answer = workspace.outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId }),
        (value) => value,
      ) as { success?: { thread: { settledOverride?: string | null } } };
      return answer.success?.thread.settledOverride ?? null;
    };
    // Each server looks once a minute; the merged one is the last thing to wait for.
    const deadline = Date.now() + 100_000;
    while (Date.now() < deadline && (await read("shipped")) !== "settled") await sleep(1_000);
    await sleep(5_000);
    for (const name of Object.keys(BRANCHES)) record(name, await read(name));
  });
}

finish("settlement by branch pull request", results.node, results.rust, {
  // How each server asks Git and GitHub is compared by compare-branch-pr-socket.
  command: () => "",
});
