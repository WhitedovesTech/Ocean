#!/usr/bin/env node
// Compares `issues.*` on both servers: replies, commands and GitHub requests.
//   node scripts/rust-compare/compare-issues-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
import { type ApiRequest, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const workspace = openGithubWorkspace("issues");
const { repository, seed, scenario, finish, ghRules, apis, sleep } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
const fork = repository("fork", {
  origin: "https://github.com/someone/gadgets.git",
  upstream: "https://github.com/acme/gadgets.git",
});
const enterprise = repository("enterprise", {
  origin: "https://github.example.com/acme/inner.git",
});
const elsewhere = repository("elsewhere", { origin: "https://gitlab.com/acme/tools.git" });
const plain = repository("plain");

const actor = {
  __typename: "User",
  login: "octocat",
  name: "The Octocat",
  avatarUrl: "https://a.invalid/1",
};
const bot = { __typename: "Bot", login: "helper", avatarUrl: "https://a.invalid/2" };
/** Events and comments ask for no name. */
const unnamed = { __typename: "User", login: "octocat", avatarUrl: "https://a.invalid/1" };
const page = (nodes: unknown[], hasNextPage = false, endCursor: string | null = null) => ({
  pageInfo: { hasNextPage, endCursor },
  nodes,
});
const row = (number: number, updated: string, extra: Json = {}) => ({
  __typename: "Issue",
  number,
  title: `Issue ${number}`,
  url: `https://github.com/acme/widgets/issues/${number}`,
  state: "OPEN",
  stateReason: null,
  createdAt: `2026-11-0${number % 9 || 1}T00:00:00Z`,
  updatedAt: updated,
  closedAt: null,
  author: actor,
  assignees: {
    nodes: [{ login: "octocat", name: "The Octocat", avatarUrl: "https://a.invalid/1" }],
  },
  labels: { nodes: [{ name: "bug", color: "d73a4a" }, null] },
  comments: { totalCount: 2 },
  ...extra,
});

const reactions = {
  reactionGroups: [
    {
      content: "THUMBS_UP",
      viewerHasReacted: true,
      reactors: { totalCount: 3 },
      named: {
        nodes: [
          { __typename: "User", login: "octocat" },
          { __typename: "Bot", login: "helper" },
        ],
      },
    },
    { content: "EYES", viewerHasReacted: false, reactors: { totalCount: 0 }, named: { nodes: [] } },
  ],
};
const statuses = {
  nodes: [
    { id: "S1", name: "Todo", category: { key: "todo", state: "OPEN", stateReason: null } },
    {
      id: "S2",
      name: "Done",
      category: { key: "done", state: "CLOSED", stateReason: "COMPLETED" },
    },
    {
      id: "S3",
      name: "Dup",
      category: { key: "duplicate", state: "CLOSED", stateReason: "DUPLICATE" },
    },
  ],
};
const comment = (id: string) => ({
  id,
  author: bot,
  body: `Comment ${id}`,
  createdAt: "2026-11-02T00:00:00Z",
  url: `https://github.com/acme/widgets/issues/12#issuecomment-${id}`,
  __typename: "IssueComment",
  ...reactions,
});
const detail = (number: number) => ({
  ...row(number, "2026-11-20T00:00:00Z"),
  __typename: "Issue",
  body: "The widget flickers.",
  viewerCanUpdate: true,
  viewerCanClose: true,
  viewerCanReopen: false,
  ...reactions,
  assignees: page([{ login: "octocat", name: "The Octocat", avatarUrl: "https://a.invalid/1" }]),
  labels: page([{ name: "bug", color: "d73a4a" }], number === 13, number === 13 ? "L1" : null),
  comments: {
    totalCount: 3,
    pageInfo: { hasPreviousPage: true, startCursor: "C0" },
    nodes: [comment("c1"), null],
  },
  closedByPullRequestsReferences: page([
    {
      number: 7,
      title: "Fix flicker",
      url: "https://github.com/acme/widgets/pull/7",
      state: "MERGED",
      isDraft: false,
      repository: { nameWithOwner: "acme/widgets" },
    },
  ]),
  timelineItems: {
    nodes: [
      {
        __typename: "LabeledEvent",
        id: "E1",
        createdAt: "2026-11-03T00:00:00Z",
        actor: unnamed,
        label: { name: "bug" },
      },
      {
        __typename: "AssignedEvent",
        id: "E2",
        createdAt: "2026-11-04T00:00:00Z",
        actor: bot,
        assignee: { __typename: "User", login: "octocat", name: null },
      },
      { __typename: "ClosedEvent", id: "E3", createdAt: "2026-11-05T00:00:00Z", actor: null },
      {
        __typename: "RenamedTitleEvent",
        id: "E4",
        createdAt: "2026-11-06T00:00:00Z",
        actor: unnamed,
        currentTitle: "Flicker",
      },
      {
        __typename: "CrossReferencedEvent",
        id: "E5",
        createdAt: "2026-11-07T00:00:00Z",
        actor: unnamed,
        source: {
          __typename: "PullRequest",
          number: 8,
          title: "Related",
          url: "https://github.com/acme/widgets/pull/8",
          state: "OPEN",
          isDraft: true,
          repository: { nameWithOwner: "acme/widgets" },
        },
      },
      {
        __typename: "CrossReferencedEvent",
        id: "E6",
        createdAt: "2026-11-08T00:00:00Z",
        actor: unnamed,
        source: {
          __typename: "Issue",
          number: 3,
          url: "https://github.com/acme/widgets/issues/3",
          repository: { nameWithOwner: "acme/widgets" },
        },
      },
    ],
  },
});

const form = [
  "name: Bug report",
  "description: Something broke",
  "title: '[bug] '",
  "labels: bug, triage",
  "assignees: [octocat]",
  "body:",
  "  - type: markdown",
  "    attributes:",
  "      value: Thanks for reporting.",
  "  - type: textarea",
  "    id: what",
  "    attributes:",
  "      label: What happened?",
  "      description: Say what you saw.",
  "      placeholder: |",
  "        It flickered",
  "        twice",
  "      render: shell",
  "    validations:",
  "      required: true",
  "  - type: dropdown",
  "    attributes:",
  "      label: Version",
  "      multiple: false",
  "      default: 1",
  "      options: [1.0, 2.5, latest]",
  "  - type: checkboxes",
  "    attributes:",
  "      label: Checks",
  "      options:",
  "        - label: I searched",
  "          required: true",
  "        - label: Optional",
  "  - type: upload",
  "    validations:",
  "      accept: .png",
  "",
].join("\n");

/** What the fake GitHub does with statuses: serves, refuses or has none. */
let statusMode: "served" | "refused" | "none" = "served";

const repositoryName = (request: ApiRequest) => {
  const body = JSON.parse(request.body || "{}") as { variables?: Json };
  return body.variables ?? {};
};

function graphql(request: ApiRequest) {
  const { operationName, variables, query } = JSON.parse(request.body) as {
    operationName: string;
    variables: Record<string, unknown>;
    query: string;
  };
  const data = (value: unknown) => ({
    body: {
      data: query.startsWith("query") ? { rateLimit: { cost: 1 }, ...(value as Json) } : value,
    },
  });
  const refused = {
    body: { errors: [{ message: "Field 'planningStatuses' doesn't exist on type 'Repository'" }] },
  };
  const name = variables.name as string | undefined;
  const number = variables.number as number | undefined;
  if (name === "limited") {
    return {
      status: 403,
      headers: { "x-ratelimit-remaining": "0" },
      body: { message: "API rate limit exceeded" },
    };
  }
  if (operationName.endsWith("WithStatus") || operationName === "IssueStatuses") {
    if (statusMode === "refused") return refused;
  }
  const planningStatuses = statusMode === "served" ? statuses : { nodes: [] };
  switch (operationName) {
    case "IssueViewer":
      return data({ viewer: { login: "octocat" } });
    case "IssueSearch":
    case "IssueSearchWithStatus": {
      const q = variables.q as string;
      if (q.includes("repo:acme/inner")) return { status: 500, body: { message: "Server Error" } };
      const gadgets = q.includes("gadgets");
      const status = (value: unknown) =>
        operationName === "IssueSearchWithStatus" ? { status: value } : {};
      const second = variables.cursor === "next-1";
      return data({
        search: {
          pageInfo: {
            hasNextPage: !second && !gadgets,
            endCursor: !second && !gadgets ? "next-1" : null,
          },
          nodes: [
            row(
              gadgets ? 2 : 12,
              gadgets ? "2026-11-30T00:00:00Z" : "2026-11-10T00:00:00Z",
              status(null),
            ),
            row(gadgets ? 3 : 13, "2026-11-12T00:00:00Z", {
              state: "CLOSED",
              stateReason: "NOT_PLANNED",
              closedAt: "2026-11-12T00:00:00Z",
              author: null,
              ...status(statuses.nodes[1]),
            }),
            { __typename: "PullRequest" },
          ],
        },
      });
    }
    case "IssueDetail":
    case "IssueDetailWithStatus": {
      if (number === 404) {
        return {
          body: {
            data: { viewer: { login: "octocat" }, repository: { issue: null } },
            errors: [
              {
                type: "NOT_FOUND",
                path: ["repository", "issue"],
                message: "Could not resolve to an Issue",
              },
            ],
          },
        };
      }
      const issue = detail(number!);
      return data({
        viewer: { login: "octocat" },
        repository: {
          viewerPermission: "WRITE",
          ...(operationName === "IssueDetailWithStatus"
            ? {
                planningStatuses,
                issue: {
                  ...issue,
                  viewerCanSetStatus: true,
                  status: statusMode === "served" ? statuses.nodes[0] : null,
                },
              }
            : { issue }),
        },
      });
    }
    case "IssueCollections":
      return data({
        repository: { issue: { labels: page([{ name: "second-page", color: "000000" }]) } },
      });
    case "IssueComments":
      if (number === 404)
        return data({ viewer: { login: "octocat" }, repository: { issue: null } });
      return data({
        viewer: { login: "helper" },
        repository: {
          issue: {
            comments: {
              pageInfo: { hasPreviousPage: false, startCursor: null },
              nodes: [comment("c0")],
            },
          },
        },
      });
    case "IssueNodeId": {
      if (number === 404) return data({ repository: { issue: null } });
      const closed = number === 13;
      return data({
        repository: {
          issue: {
            id: `I_${number}`,
            state: closed ? "CLOSED" : "OPEN",
            stateReason: closed ? "NOT_PLANNED" : null,
          },
        },
      });
    }
    case "IssueStatuses":
      return data({
        repository: { planningStatuses, issue: { viewerCanSetStatus: true, status: null } },
      });
    case "SetIssueStatus":
      return data({ setIssueStatus: { clientMutationId: null } });
    case "IssueCommentScope":
      return data({
        repository: { issue: { id: "I_12" } },
        node: {
          __typename: "IssueComment",
          issue: { id: variables.commentId === "mine" ? "I_12" : "I_99" },
        },
      });
    case "IssueTemplates":
      if (name === "broken") {
        return data({
          repository: {
            templateDirectory: {
              __typename: "Tree",
              entries: [
                {
                  name: "config.yml",
                  object: { __typename: "Blob", isTruncated: false, text: "- not\n- a mapping" },
                },
              ],
            },
            issueTemplates: [],
          },
        });
      }
      return data({
        repository: {
          templateDirectory: {
            __typename: "Tree",
            entries: [
              { name: "bug.yml", object: { __typename: "Blob", isTruncated: false, text: form } },
              {
                name: "bad.yaml",
                object: { __typename: "Blob", isTruncated: false, text: "name: [" },
              },
              {
                name: "config.yml",
                object: {
                  __typename: "Blob",
                  isTruncated: false,
                  text: "blank_issues_enabled: false\ncontact_links:\n",
                },
              },
              { name: "note.md", object: { __typename: "Blob", isTruncated: false, text: "x" } },
            ],
          },
          issueTemplates: [
            {
              filename: ".github/ISSUE_TEMPLATE/note.md",
              name: "Note",
              about: null,
              title: "Note: ",
              body: "Write here",
              assignees: { nodes: [{ login: "octocat" }, null] },
              labels: { nodes: [{ name: "docs" }] },
            },
          ],
        },
      });
    case "IssueCandidates":
      return data({
        repository: {
          labels: {
            pageInfo: { hasNextPage: true },
            nodes: [{ name: "bug", color: "d73a4a", description: null }],
          },
          assignableUsers: page([
            { login: "octocat", name: null, avatarUrl: "https://a.invalid/1" },
          ]),
        },
      });
    case "AddReaction":
    case "RemoveReaction": {
      const key = operationName === "AddReaction" ? "addReaction" : "removeReaction";
      return {
        body: {
          data: {
            [key]: {
              reaction: { content: variables.content },
              subject: { id: variables.subjectId },
            },
          },
        },
      };
    }
    default:
      return { status: 400, body: { message: `unexpected ${operationName}` } };
  }
}

function api(request: ApiRequest) {
  const { method, url } = request;
  if (url === "/graphql" || url === "/api/graphql") return graphql(request);
  if (method === "POST" && url.endsWith("/issues")) {
    return {
      status: 201,
      body: { number: 99, html_url: "https://github.com/acme/widgets/issues/99" },
    };
  }
  if (method === "POST" && url.endsWith("/comments")) return { status: 201, body: { id: 1 } };
  if (method === "PATCH") {
    const sent = repositoryName(request) && (JSON.parse(request.body) as Json);
    const dropped = JSON.stringify(sent).includes("dropped");
    return {
      body: {
        number: 12,
        labels: dropped
          ? []
          : ((sent.labels as string[] | undefined) ?? []).map((name) => ({ name })),
        assignees: ((sent.assignees as string[] | undefined) ?? []).map((login) => ({ login })),
      },
    };
  }
  return { status: 404, body: { message: "Not Found" } };
}
apis.node = api;
apis.rust = api;

await seed([
  ["widgets", widgets],
  ["fork", fork],
  ["enterprise", enterprise],
  ["elsewhere", elsewhere],
  ["plain", plain],
]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
  [0, "auth token --hostname github.example.com", "gh-enterprise-token"],
]);

const results = {} as Record<Kind, Array<[string, unknown]>>;
for (const kind of ["node", "rust"] as const) {
  statusMode = "served";
  results[kind] = await scenario(kind, async ({ call, reader, record, socket }) => {
    const scope = {
      projectId: "widgets",
      tracker: "github",
      host: "github.com",
      scope: "acme/widgets",
    };
    const ref = { ...scope, key: "12" };
    const run = (label: string, method: string, payload: Json) =>
      call(label, `issues.${method}`, payload);
    // Node finds a project's repository in the background; ask once and wait.
    for (const projectId of ["widgets", "fork", "enterprise", "elsewhere", "plain"]) {
      await socket.call("pullRequests.linkedThreads", { projectId, repository: "a/b", number: 1 });
    }
    await sleep(1_500);

    await run("list", "list", { state: "open", projectId: "widgets" });
    await run("list next page", "list", {
      state: "open",
      projectId: "widgets",
      cursors: { "github.com acme/widgets": "next-1" },
    });
    await run("list mine, narrowed", "list", {
      state: "all",
      projectId: "widgets",
      involvement: "authored",
      labels: ["bug", 'quote "x"'],
      assignee: "octocat",
      query: "widget flicker",
      sort: "created",
      limit: 200,
    });
    await run("list a fork", "list", {
      state: "closed",
      projectId: "fork",
      involvement: "assigned",
    });
    await run("list every project", "list", { state: "open" });
    await run("list one host", "list", {
      state: "open",
      host: "GitHub.com",
      excludeProjectIds: ["fork"],
    });
    await run("list nothing", "list", { state: "open", projectId: "plain" });
    await run("list bad limit", "list", { state: "open", limit: 201 });
    await run("list bad state", "list", { state: "other" });

    await run("detail", "detail", ref);
    await run("detail again", "detail", ref);
    await run("detail refreshed", "detail", { ...ref, refresh: true });
    await run("detail with more labels", "detail", { ...ref, key: "13" });
    await run("detail without host", "detail", { ...ref, host: undefined });
    await run("detail of another repository", "detail", { ...ref, scope: "other/project" });
    await run("detail on enterprise", "detail", {
      projectId: "enterprise",
      tracker: "github",
      scope: "acme/inner",
      key: "12",
    });
    await run("detail missing", "detail", { ...ref, key: "404" });
    await run("detail bad key", "detail", { ...ref, key: "012" });
    await run("detail bad scope", "detail", { ...ref, scope: "nope" });
    await run("detail on an unknown host", "detail", { ...ref, host: "github.nowhere.example" });
    await run("detail unknown project", "detail", { ...ref, projectId: "x" });
    await run("detail on another tracker", "detail", { ...ref, tracker: "gitlab" });
    await run("detail blank key", "detail", { ...ref, key: "  " });

    await run("comments", "comments", { ...ref, cursor: "C0" });
    await run("comments missing", "comments", { ...ref, key: "404", cursor: "C0" });
    await run("templates", "templates", scope);
    await run("templates unreadable", "templates", { ...scope, scope: "acme/broken" });
    await run("candidates", "candidates", { ...scope, query: "octo" });
    await run("summaries", "summaries", { ...scope, keys: ["12"] });
    await run("rate limited", "comments", { ...ref, scope: "acme/limited", cursor: "C0" });

    await run("create", "create", {
      ...scope,
      title: " New ",
      body: "",
      labels: ["bug"],
      assignees: [],
    });
    await run("comment", "comment", { ...ref, body: "Looking." });
    await run("comment blank", "comment", { ...ref, body: "   " });
    await run("comment internal", "comment", { ...ref, body: "x", audience: "internal" });
    await run("comment on another repository", "comment", {
      ...ref,
      scope: "other/project",
      body: "x",
    });
    await run("comment on a pull request", "comment", { ...ref, key: "404", body: "x" });
    await run("update", "update", {
      ...ref,
      title: "Renamed",
      labels: ["Bug"],
      assignees: ["octocat"],
    });
    await run("update dropped", "update", { ...ref, labels: ["dropped"] });
    await run("update nothing", "update", ref);
    await run("set a status", "setState", { ...ref, state: "Done" });
    await run("set a duplicate status", "setState", { ...ref, state: "Dup" });
    await run("set an unknown status", "setState", { ...ref, state: "Later" });
    statusMode = "none";
    await run("close without statuses", "setState", { ...ref, state: "Not planned" });
    await run("change why closed", "setState", { ...ref, key: "13", state: "Completed" });
    await run("unknown state without statuses", "setState", { ...ref, state: "Done" });
    await run("reopen", "setState", { ...ref, key: "13", state: "Open" });
    await run("react", "react", { ...ref, content: "heart", reacted: true });
    await run("unreact a comment", "react", {
      ...ref,
      subjectId: "mine",
      content: "eyes",
      reacted: false,
    });
    await run("react to a foreign comment", "react", {
      ...ref,
      subjectId: "other",
      content: "eyes",
      reacted: true,
    });
    await run("detail after writing", "detail", ref);

    // An account the preview skips gets the older queries.
    statusMode = "refused";
    await run("list without the preview", "list", { state: "open", projectId: "widgets" });
    await run("detail without the preview", "detail", { ...ref, refresh: true });
    await run("set state without the preview", "setState", { ...ref, state: "Completed" });

    const restricted = await reader();
    for (const [method, payload] of [
      ["list", { state: "open", projectId: "plain" }],
      ["create", { ...scope, title: "x", body: "", labels: [], assignees: [] }],
      ["comment", { ...ref, body: "x" }],
      ["update", { ...ref, title: "x" }],
      ["setState", { ...ref, state: "Open" }],
      ["react", { ...ref, content: "eyes", reacted: true }],
    ] as const) {
      record(`reader ${method}`, (await restricted.call(`issues.${method}`, payload)).exit);
    }
  });
}

const gitHubOnly = "Node browses a GitLab project; this server supports GitHub only";
finish("Issues socket comparison", results.node, results.rust, {
  differs: { "list every project": gitHubOnly, "list one host": gitHubOnly },
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
