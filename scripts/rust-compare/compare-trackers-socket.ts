#!/usr/bin/env node
// Compares connecting, checking and browsing Linear and Jira on both servers,
// against a strict fake Linear and a fake Jira over HTTPS with its own
// certificate authority: replies, and what was sent to each.
//   node scripts/rust-compare/compare-trackers-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/global-console -- Standalone CLI comparison harness.
import { createFakeGitHub } from "./fake-github.ts";
import {
  type ApiReply,
  type ApiRequest,
  type Json,
  type Kind,
  openGithubWorkspace,
} from "./github-fixtures.ts";
import { trackerServers } from "./tracker-servers.ts";
import { jiraRest, linearRefusal, linearRoot } from "./tracker-world.ts";

const workspace = openGithubWorkspace("trackers");
const { repository, seed, scenario, finish, ghRules, sleep, run } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
const shop = repository("shop");
const free = repository("free");
await seed([
  ["widgets", widgets],
  ["shop", shop],
  ["free", free],
]);
// Nothing is signed in to GitHub, so only the trackers answer.
ghRules([]);

const trackerFakes = await trackerServers(run);
const { site } = trackerFakes;

const results = {} as Record<Kind, Array<[string, unknown]>>;

for (const kind of ["node", "rust"] as const) {
  const linear = createFakeGitHub({
    schema: "packages/issue-tracker-linear/schema/linear.graphql",
    root: linearRoot(),
    viewer: {},
    rest: () => undefined,
    intercept: linearRefusal,
  });
  // A missing issue is slow, so the read beside it is sent before it fails.
  const slowed = (request: ApiRequest): ApiReply => {
    const reply = linear.api(request);
    return request.body.includes('"OceanIssue"') && request.body.includes('"ENG-404"')
      ? { ...reply, delayMs: 300 }
      : reply;
  };
  const close = await trackerFakes.serve(slowed, jiraRest({ serviceDesk: true }));
  results[kind] = await scenario(
    kind,
    async ({ call, record, socket, limited }) => {
      trackerFakes.takeSent();
      const ask = async (label: string, method: string, payload: Json) => {
        await call(label, method, payload);
        await sleep(150);
        record(`${label}: sent`, trackerFakes.takeSent());
      };
      const trackers = (label: string, method: string, payload: Json) =>
        ask(label, `issueTrackers.${method}`, payload);
      const issues = (label: string, method: string, payload: Json) =>
        ask(label, `issues.${method}`, payload);
      // Node finds a project's repository in the background; ask once and wait.
      for (const projectId of ["widgets", "shop", "free"]) {
        await socket.call("pullRequests.linkedThreads", {
          projectId,
          repository: "a/b",
          number: 1,
        });
      }
      await sleep(1_500);

      await trackers("nothing connected", "list", {});
      const eng = { projectId: "shop", tracker: "linear", scope: "ENG" };
      await issues("detail before connecting", "detail", { ...eng, key: "ENG-1" });
      for (const token of ["lin_bad", "lin_refused", "lin_limited", "lin_broken", "lin_odd"]) {
        await trackers(`connect linear ${token}`, "connect", { tracker: "linear", token });
      }
      await trackers("connect linear", "connect", { tracker: "linear", token: "lin_good" });
      await trackers("connect the same again", "connect", {
        tracker: "linear",
        token: "lin_good",
        addAccount: true,
      });
      await trackers("connect a second account", "connect", {
        tracker: "linear",
        token: "lin_second",
        addAccount: true,
      });
      await trackers("connect an unknown account", "connect", {
        tracker: "linear",
        token: "lin_other",
        accountId: "00000000-0000-4000-8000-000000000000",
      });
      await trackers("a new account without a credential", "connect", {
        tracker: "linear",
        token: null,
        addAccount: true,
      });
      await trackers("connect an unknown tracker", "connect", { tracker: "trello", token: "x" });
      const jira = (token: string, fields: Json) => ({ tracker: "jira", token, fields });
      const fields = { site, email: "ada@acme.test" };
      await trackers("jira without an email", "connect", jira("jira_good", { site }));
      await trackers(
        "jira with a plain address",
        "connect",
        jira("jira_good", { ...fields, site: "http://acme.example" }),
      );
      await trackers(
        "jira with a blank email",
        "connect",
        jira("jira_good", { ...fields, email: "  " }),
      );
      await trackers("jira with a bad token", "connect", jira("jira_bad", fields));
      await trackers("connect jira", "connect", jira("jira_good", fields));
      await trackers("connected", "list", {});

      const listed = await socket.call("issueTrackers.list", {});
      const accountId =
        (listed as { exit: { value: { accounts: Array<{ accountId: string }> } } }).exit.value
          .accounts[0]?.accountId ?? "none";
      const bind = (label: string, projectId: string, binding: Json | null, extra: Json = {}) =>
        trackers(label, "bindProject", { projectId, binding, ...extra });
      await bind("bind widgets to linear", "widgets", {
        tracker: "linear",
        scope: "ENG",
        additionalScopes: ["OPS"],
      });
      await bind("bind shop to jira", "shop", { tracker: "jira", scope: "SHOP" });
      await bind("unbind naming another account", "shop", null, { accountId });
      trackerFakes.takeSent();

      await issues("list", "list", { state: "open" });
      await issues("list all states", "list", { state: "all", projectId: "widgets" });
      await issues("list closed", "list", { state: "closed" });
      await issues("list assigned", "list", { state: "open", involvement: "assigned" });
      await issues("list authored", "list", { state: "open", involvement: "authored" });
      await issues("list mentioned", "list", { state: "all", involvement: "mentioned" });
      await issues("list by creation", "list", { state: "all", sort: "created" });
      await issues("list by number", "list", { state: "all", query: "2" });
      await issues("list by key", "list", { state: "all", query: " ENG-2 " });
      await issues("list another team's key", "list", { state: "all", query: "ZZZ-2" });
      await issues("list by a missing number", "list", {
        state: "all",
        query: "SHOP-99",
        projectId: "shop",
      });
      await issues("list rate limited", "list", {
        state: "all",
        query: "limit me",
        projectId: "shop",
      });
      await issues("list filtered", "list", {
        state: "open",
        labels: ["Bug", 'quo"ted\\'],
        assignee: "Ada Lovelace",
        query: "cart",
      });
      await issues("list one host", "list", { state: "open", host: "Linear.app" });
      await issues("first page", "list", { state: "all", limit: 1 });
      await issues("next page", "list", {
        state: "all",
        limit: 1,
        cursors: { "linear.app eng": "c1", "atlassian.net shop": "1" },
      });

      const shopRef = { projectId: "shop", tracker: "jira", scope: "SHOP" };
      const team = { projectId: "widgets", tracker: "linear", scope: "ENG" };
      for (const key of ["ENG-1", "eng-2", "ENG-3", "ENG-4", "ENG-404", "#1", "OPS-5"]) {
        await issues(`detail ${key}`, "detail", { ...team, key });
      }
      await issues("detail again", "detail", { ...team, key: "ENG-1" });
      await issues("detail refreshed", "detail", { ...team, key: "ENG-1", refresh: true });
      await issues("detail of another team", "detail", { ...team, scope: "OPS", key: "OPS-5" });
      await issues("detail of an unbound team", "detail", { ...team, scope: "XYZ", key: "ENG-1" });
      await issues("detail on a wrong host", "detail", {
        ...team,
        host: "github.com",
        key: "ENG-1",
      });
      await issues("detail without a binding", "detail", {
        ...team,
        projectId: "free",
        key: "ENG-1",
      });
      await issues("detail of an unknown project", "detail", {
        ...team,
        projectId: "nope",
        key: "ENG-1",
      });
      for (const key of ["SHOP-1", "shop-2", "SHOP-3", "SHOP-404", "SHOP-0"]) {
        await issues(`detail ${key}`, "detail", { ...shopRef, key });
      }
      await issues("comments", "comments", { ...team, key: "ENG-1", cursor: "c50" });
      await issues("comments of nothing", "comments", { ...team, key: "ENG-404", cursor: "c1" });
      await issues("jira comments", "comments", { ...shopRef, key: "SHOP-1", cursor: "2" });
      await issues("jira comments from a bad cursor", "comments", {
        ...shopRef,
        key: "SHOP-1",
        cursor: "x",
      });
      await issues("jira comments past the end", "comments", {
        ...shopRef,
        key: "SHOP-1",
        cursor: "999",
      });
      await issues("templates", "templates", team);
      await issues("templates of no team", "templates", { ...team, scope: "XYZ" });
      await issues("jira templates", "templates", shopRef);
      await issues("candidates", "candidates", team);
      await issues("candidates of more than a page", "candidates", { ...team, scope: "OPS" });
      await issues("jira candidates", "candidates", shopRef);
      await issues("jira candidates searched", "candidates", { ...shopRef, query: " ada " });
      await issues("summaries", "summaries", { ...team, keys: ["ENG-1"] });
      await issues("jira react", "react", {
        ...shopRef,
        key: "SHOP-1",
        content: "heart",
        reacted: true,
      });
      await issues("comment in linear", "comment", { ...team, key: "ENG-1", body: "Hi" });

      const reader = await limited(["orchestration:read"]);
      for (const [method, payload] of [
        ["connect", { tracker: "linear", token: "x" }],
        ["bindProject", { projectId: "shop", binding: null }],
      ] as const) {
        const reply = await reader.call(`issueTrackers.${method}`, payload);
        const exit = reply.exit as { _tag?: string; cause?: Array<{ error?: Json }> };
        record(
          `reader ${method}`,
          exit._tag === "Success" ? "allowed" : exit.cause?.[0]?.error?._tag,
        );
      }

      await trackers("disconnect the second account", "connect", {
        tracker: "linear",
        token: null,
        accountId,
      });
      await trackers("disconnect linear", "connect", { tracker: "linear", token: null });
      await trackers("disconnected", "list", {});
      await issues("list without linear", "list", { state: "open" });
    },
    trackerFakes.env,
  );
  if (linear.lacking.size > 0) console.log(`${kind} fake lacks:`, [...linear.lacking]);
  if (linear.unexpected.length > 0) console.log(`${kind} unexpected:`, linear.unexpected);
  await close();
}

/** Each side makes up its own ids for added accounts. */
const unnamed = (value: unknown) =>
  JSON.parse(
    JSON.stringify(value).replace(
      /[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}/g,
      "<uuid>",
    ),
  ) as Array<[string, unknown]>;

finish("Tracker comparison", unnamed(results.node), unnamed(results.rust), {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
