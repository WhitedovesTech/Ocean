#!/usr/bin/env node
// Compares the Node and Rust servers over their sockets for the issue tracker
// settings, the linked threads of pull requests and issues, and the refresh
// events. Both read the same projects and threads.
//
//   node scripts/rust-compare/compare-tracking-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const workspace = openGithubWorkspace("tracking");
const { repository, seed, scenario, finish, stateDir, sleep, run } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
// A fork: the parent is `upstream`, which outranks `origin`.
const fork = repository("fork", {
  origin: "https://github.com/someone/gadgets.git",
  upstream: "git@github.com:Acme/Gadgets.git",
});
const elsewhere = repository("elsewhere", { origin: "https://gitlab.com/acme/tools.git" });
const enterprise = repository("enterprise", {
  origin: "https://user:secret@github.example.com/acme/inner.git",
});
const plain = NodePath.join(run, "repos", "plain");
NodeFS.mkdirSync(plain, { recursive: true });

const link = (host: string, repo: string, number: number, source = "manual") => ({
  host,
  repository: repo,
  number,
  url: `https://${host}/${repo}/pull/${number}`,
  source,
});
const issue = (scope: string, key: string) => ({
  tracker: "github",
  host: "github.com",
  scope,
  key,
});

await seed(
  [
    ["widgets", widgets],
    ["fork", fork],
    ["elsewhere", elsewhere],
    ["enterprise", enterprise],
    ["plain", plain],
  ],
  (database) => {
    const insert = database.prepare(
      `INSERT INTO orchestration_v2_projection_threads
         (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
          created_at, updated_at, archived_at, deleted_at, payload_json)
       VALUES (?, ?, ?, 'codex', 'full-access', 'default', ?, ?, ?, ?, ?)`,
    );
    const thread = (
      id: string,
      day: number,
      payload: Json,
      extra: { archived?: boolean; deleted?: boolean } = {},
    ) => {
      const at = `2026-12-0${day}T00:00:00.000Z`;
      insert.run(
        id,
        "widgets",
        `Thread ${id}`,
        at,
        at,
        extra.archived ? at : null,
        extra.deleted ? at : null,
        JSON.stringify({ lineage: {}, ...payload }),
      );
    };
    const pr = link("github.com", "acme/widgets", 7);
    thread("open", 1, { pullRequests: [pr], issues: [issue("acme/widgets", "12")] });
    thread("settled", 2, { pullRequests: [pr], settledOverride: "settled" });
    thread(
      "archived",
      3,
      { pullRequests: [link("GitHub.com", "Acme/Widgets", 7)] },
      { archived: true },
    );
    thread("deleted", 4, { pullRequests: [pr] }, { deleted: true });
    thread("side", 5, { pullRequests: [pr], lineage: { sideChat: true } });
    thread("dismissed", 6, {
      pullRequests: [link("github.com", "acme/widgets", 7, "stack-dismissed")],
    });
    thread("fork", 7, {
      pullRequests: [link("github.com", "acme/gadgets", 3)],
      issues: [issue("Acme/Gadgets", "ABC-1")],
    });
    thread("inner", 8, { pullRequests: [link("github.example.com", "acme/inner", 2)] });
  },
);

const secretName = `issue-tracker-${Buffer.from("linear").toString("base64url")}-token.bin`;
const trackedSecret = (kind: Kind) => NodePath.join(stateDir(kind), "secrets", secretName);

const results = {} as Record<Kind, Array<[string, unknown]>>;
for (const kind of ["node", "rust"] as const) {
  results[kind] = await scenario(kind, async ({ call, reader, record, socket }) => {
    const connect = (label: string, payload: Json) => call(label, "issueTrackers.connect", payload);
    const bind = (label: string, payload: Json) =>
      call(label, "issueTrackers.bindProject", payload);
    const list = (label: string) => call(label, "issueTrackers.list", {});

    await list("trackers");
    await connect("connect unknown tracker", { tracker: "nope", token: "x" });
    await connect("jira without fields", { tracker: "jira", token: "x" });
    await connect("jira without email", { tracker: "jira", token: "x", fields: { site: "a" } });
    await connect("new account without a token", {
      tracker: "linear",
      token: null,
      addAccount: true,
    });
    await connect("disconnect unknown account", {
      tracker: "linear",
      token: null,
      accountId: "nobody",
    });
    await connect("connect without token", { tracker: "linear" });
    await bind("bind unknown tracker", {
      projectId: "widgets",
      binding: { tracker: "nope", scope: "ENG" },
    });
    await bind("bind unknown account", {
      projectId: "widgets",
      binding: { tracker: "linear", scope: "ENG", accountId: "nobody" },
    });
    await bind("bind without project", { binding: null });
    await bind("bind linear", {
      projectId: "widgets",
      binding: { tracker: "linear", scope: "ENG", additionalScopes: ["OPS"] },
    });
    await bind("bind jira", { projectId: "fork", binding: { tracker: "jira", scope: "WEB" } });
    await list("after binding");
    await bind("unbind naming another account", {
      projectId: "widgets",
      binding: null,
      accountId: "other",
    });
    await list("after the refused unbind");
    await bind("unbind", { projectId: "widgets", binding: null });
    await bind("unbind nothing", { projectId: "widgets", binding: null });
    await list("after unbinding");

    // A credential saved earlier is removed with the bindings that used it.
    NodeFS.mkdirSync(NodePath.dirname(trackedSecret(kind)), { recursive: true });
    NodeFS.writeFileSync(trackedSecret(kind), "made-up-linear-key");
    await bind("bind before disconnect", {
      projectId: "widgets",
      binding: { tracker: "linear", scope: "ENG" },
    });
    await connect("disconnect linear", { tracker: "linear", token: null });
    record("credential removed", !NodeFS.existsSync(trackedSecret(kind)));
    await list("after disconnect");

    const threads = (label: string, payload: Json) =>
      call(label, "pullRequests.linkedThreads", payload);
    const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
    // Node finds a project's repository in the background, so a read that needs
    // it can come back empty in the first moments. Ask once and wait.
    for (const projectId of ["widgets", "fork", "enterprise", "plain"]) {
      await socket.call("pullRequests.linkedThreads", { ...ref, host: undefined, projectId });
    }
    await sleep(1_500);
    await threads("linked", ref);
    await threads("linked, other letter case", { ...ref, repository: "ACME/Widgets" });
    await threads("linked without host", { ...ref, host: undefined });
    await threads("linked without host, fork", {
      projectId: "fork",
      repository: "acme/gadgets",
      number: 3,
    });
    await threads("linked without host, enterprise", {
      projectId: "enterprise",
      repository: "acme/inner",
      number: 2,
    });
    await threads("linked without host, unknown project", {
      ...ref,
      host: undefined,
      projectId: "x",
    });
    await threads("linked without host, no repository", {
      projectId: "plain",
      repository: "acme/widgets",
      number: 7,
    });
    await threads("linked none", { ...ref, number: 999 });
    await threads("linked wrong input", { ...ref, number: "7" });

    const issues = (label: string, payload: Json) => call(label, "issues.linkedThreads", payload);
    await issues("issue threads", issue("acme/widgets", "12"));
    await issues("issue threads, other case", issue("acme/gadgets", "abc-1"));
    await issues("issue threads none", issue("acme/widgets", "13"));
    await issues("issue threads wrong input", { tracker: "github" });

    const scoped = socket.send("pullRequests.subscribeRefreshes", { scoped: true });
    const counted = socket.send("pullRequests.subscribeRefreshes", {});
    const linked = socket.send("pullRequests.subscribeLinkedThreadRefreshes", {});
    await sleep(500);
    let events = 0;
    const invalidate = async (label: string, payload: Json, emits = true) => {
      await call(label, "pullRequests.invalidate", payload);
      if (emits) events++;
      await socket.until(scoped, (queue) => queue.length >= events, label);
      await socket.until(counted, (queue) => queue.length >= events, label);
    };
    await invalidate("invalidate everything", {});
    await invalidate("invalidate", { reference: ref });
    await invalidate("invalidate without host", { reference: { ...ref, host: undefined } });
    await invalidate("invalidate the fork's parent", {
      reference: { projectId: "fork", repository: "Acme/Gadgets", number: 3 },
    });
    await invalidate("invalidate another repository on the host", {
      reference: { ...ref, repository: "other/project" },
    });
    await invalidate("invalidate a mismatched repository without host", {
      reference: { projectId: "widgets", repository: "other/project", number: 1 },
    });
    await invalidate("invalidate on another host", {
      reference: {
        projectId: "widgets",
        host: "github.example.com",
        repository: "acme/inner",
        number: 2,
      },
    });
    await invalidate("invalidate an unknown host", {
      reference: { ...ref, host: "github.nowhere.example" },
    });
    await invalidate("invalidate a GitLab project", {
      reference: { projectId: "elsewhere", repository: "acme/tools", number: 1 },
    });
    await invalidate("invalidate an unknown project on github.com", {
      reference: { ...ref, projectId: "x" },
    });
    await invalidate(
      "invalidate viewed files only",
      { reference: ref, filesViewedOnly: true },
      false,
    );
    await invalidate("invalidate wrong input", { reference: { projectId: "widgets" } }, false);

    const report = (label: string, payload: Json) =>
      call(label, "pullRequests.reportState", payload);
    await report("report state", { reference: ref, state: "merged" });
    await report("report state again", { reference: ref, state: "merged", isDraft: false });
    await report("report a mismatched repository", {
      reference: { projectId: "widgets", repository: "other/project", number: 1 },
      state: "open",
    });
    await report("report a GitLab project", {
      reference: { projectId: "elsewhere", repository: "acme/tools", number: 1 },
      state: "open",
    });
    await report("report an unknown project", {
      reference: { projectId: "x", repository: "acme/widgets", number: 1 },
      state: "open",
    });
    await report("report a wrong state", { reference: ref, state: "gone" });

    await sleep(300);
    record("scoped refresh events", socket.events(scoped));
    record("counted refresh events", socket.events(counted));
    record("linked thread events", socket.events(linked));

    const restricted = await reader();
    for (const [tag, payload] of [
      ["issueTrackers.connect", { tracker: "linear", token: null }],
      ["issueTrackers.bindProject", { projectId: "widgets", binding: null }],
    ] as const) {
      record(`reader ${tag}`, (await restricted.call(tag, payload)).exit);
    }
    const allowed = await restricted.call("pullRequests.linkedThreads", ref);
    record("reader linked threads", allowed.exit);
  });
}

finish("Tracking socket comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
