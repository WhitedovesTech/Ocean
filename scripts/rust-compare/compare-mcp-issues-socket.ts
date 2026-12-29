#!/usr/bin/env node
// The issue and pull request link tools on both servers, over one fake GitHub.
// It serves no pull request, so no side records one's state (Rust fetches none).
//   node scripts/rust-compare/compare-mcp-issues-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
import { type ApiRequest, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { openAgent } from "./mcp-agent.ts";

const workspace = openGithubWorkspace("mcp-issues");
const { repository, finish, ghRules, apis, serverEnv } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
const gadgets = repository("gadgets", { origin: "https://github.com/acme/gadgets.git" });
const plain = repository("plain");

const octocat = {
  __typename: "User",
  login: "octocat",
  name: null,
  avatarUrl: "https://a.invalid/1",
};
const page = (nodes: unknown[]) => ({ pageInfo: { hasNextPage: false, endCursor: null }, nodes });
const issue = (repo: string, number: number) => ({
  __typename: "Issue",
  number,
  title: `Issue ${number} of ${repo}`,
  url: `https://github.com/acme/${repo}/issues/${number}`,
  state: "OPEN",
  stateReason: null,
  createdAt: "2026-11-01T00:00:00Z",
  updatedAt: "2026-11-20T00:00:00Z",
  closedAt: null,
  author: octocat,
});
const none = { reactionGroups: [] };
const detail = (repo: string, number: number) => ({
  ...issue(repo, number),
  ...none,
  body: "The widget flickers.",
  viewerCanUpdate: true,
  viewerCanClose: true,
  viewerCanReopen: false,
  assignees: page([{ login: "octocat", name: null, avatarUrl: "https://a.invalid/1" }]),
  labels: page([{ name: "bug", color: "d73a4a" }]),
  comments: {
    totalCount: 3,
    pageInfo: { hasPreviousPage: true, startCursor: "C0" },
    nodes: [
      {
        ...none,
        __typename: "IssueComment",
        id: "c1",
        author: null,
        body: "Seen it too.",
        createdAt: "2026-11-02T00:00:00Z",
        url: `https://github.com/acme/${repo}/issues/${number}#issuecomment-1`,
      },
    ],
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
  timelineItems: { nodes: [] },
});

function graphql(request: ApiRequest) {
  const { operationName, variables, query } = JSON.parse(request.body) as {
    operationName: string;
    variables: Record<string, unknown>;
    query: string;
  };
  const data = (value: Json) => ({
    body: { data: query.startsWith("query") ? { rateLimit: { cost: 1 }, ...value } : value },
  });
  const repo = String(variables.name);
  const number = Number(variables.number);
  const missing = {
    body: {
      data: { viewer: { login: "octocat" }, repository: { issue: null } },
      errors: [{ type: "NOT_FOUND", path: ["repository", "issue"], message: "Could not resolve" }],
    },
  };
  switch (operationName) {
    case "IssueViewer":
      return data({ viewer: { login: "octocat" } });
    case "IssueSearch":
    case "IssueSearchWithStatus": {
      const second = variables.cursor === "next-1";
      return data({
        search: {
          pageInfo: { hasNextPage: !second, endCursor: second ? null : "next-1" },
          nodes: [
            {
              ...issue("widgets", second ? 11 : 12),
              ...(operationName === "IssueSearchWithStatus" ? { status: null } : {}),
              assignees: { nodes: [{ login: "octocat", name: null, avatarUrl: "a" }] },
              labels: { nodes: [{ name: "bug", color: "d73a4a" }] },
              comments: { totalCount: 2 },
            },
          ],
        },
      });
    }
    case "IssueDetail":
    case "IssueDetailWithStatus":
      if (number === 404) return missing;
      return data({
        viewer: { login: "octocat" },
        repository: {
          viewerPermission: "WRITE",
          ...(operationName === "IssueDetailWithStatus"
            ? {
                planningStatuses: { nodes: [] },
                issue: { ...detail(repo, number), viewerCanSetStatus: true, status: null },
              }
            : { issue: detail(repo, number) }),
        },
      });
    case "IssueLinkMetadata":
      if (number === 404) return missing;
      return data({
        repository: {
          issue: { number, title: `Issue ${number} of ${repo}`, url: issue(repo, number).url },
        },
      });
    case "IssueNodeId":
      if (number === 404) return data({ repository: { issue: null } });
      return data({
        repository: { issue: { id: `I_${number}`, state: "OPEN", stateReason: null } },
      });
    case "IssueStatuses":
      return data({
        repository: {
          planningStatuses: { nodes: [] },
          issue: { viewerCanSetStatus: true, status: null },
        },
      });
    case "CloseIssue":
      return data({ closeIssue: { clientMutationId: null } });
    case "ReopenIssue":
      return data({ reopenIssue: { clientMutationId: null } });
    default:
      return { status: 400, body: { message: `unexpected ${operationName}` } };
  }
}

function api(request: ApiRequest) {
  const { method, url } = request;
  if (url === "/graphql") return graphql(request);
  if (method === "POST" && url.endsWith("/issues")) {
    return {
      status: 201,
      body: { number: 99, html_url: "https://github.com/acme/widgets/issues/99" },
    };
  }
  if (method === "POST" && url.endsWith("/comments")) return { status: 201, body: { id: 1 } };
  if (method === "PATCH") return { body: { number: 12, state: "closed" } };
  return { status: 404, body: { message: "Not Found" } };
}
apis.node = api;
apis.rust = api;

ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const url = (repo: string, number: number) => `https://github.com/acme/${repo}/issues/${number}`;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
    project: widgets,
    env: serverEnv(kind),
  });
  try {
    for (const [projectId, workspaceRoot] of [
      ["gadgets", gadgets],
      ["plain", plain],
    ]) {
      await agent.call("projects.mutate", {
        type: "project.create",
        commandId: projectId!,
        projectId: projectId!,
        title: projectId!,
        workspaceRoot: workspaceRoot!,
      });
    }
    const idle = await agent.open();
    const live = await agent.open(agent.tokenOf("held"));
    const call = async (name: string, tool: string, args: Json, session = live) => {
      const answer = await session.tool(tool, args);
      steps.push([name, agent.normalise({ status: answer.status, body: answer.body })]);
    };
    await call("list", "list_issues", {});
    await call("list closed, searched", "list_issues", { state: "closed", query: "flicker" });
    await call("list one", "list_issues", { limit: 1 });
    await call("list the next one", "list_issues", {
      cursors: { "github.com acme/widgets": "next-1" },
    });
    await call("list an unknown project", "list_issues", { projectId: "nope" });
    await call("list a project with no tracker", "list_issues", { projectId: "plain" });
    await call("read by number", "read_issue", { key: "12" });
    await call("read by address", "read_issue", { url: url("widgets", 12) });
    await call("read in another project", "read_issue", { key: "13", projectId: "gadgets" });
    await call("read another project's address", "read_issue", { url: url("gadgets", 14) });
    await call("read a repository no project has", "read_issue", { url: url("elsewhere", 5) });
    await call("read an address that names no issue", "read_issue", {
      url: "https://example.invalid/x",
    });
    await call("read a missing issue", "read_issue", { key: "404" });
    await call("read nothing", "read_issue", {});
    await call("create, no turn under way", "create_issue", { title: "New" }, idle);
    await call("create", "create_issue", {
      title: "New",
      body: "Body",
      labels: ["bug"],
      assignees: ["octocat"],
    });
    await call("create in a repository not bound", "create_issue", {
      title: "New",
      scope: "acme/other",
    });
    await call("comment by number", "comment_on_issue", { key: "12", body: "Done." });
    await call("comment by address", "comment_on_issue", { url: url("widgets", 12), body: "Ok." });
    await call("comment on a repository no project has", "comment_on_issue", {
      url: url("elsewhere", 5),
      body: "No.",
    });
    await call("comment internally", "comment_on_issue", {
      key: "12",
      body: "Note.",
      audience: "internal",
    });
    await call("close", "set_issue_state", { key: "12", state: "closed" });
    await call("set a state there is not", "set_issue_state", { key: "12", state: "Parked" });
    await call("thread issues, none", "list_thread_issues", {});
    await call("link by number", "link_issue", { key: "12" });
    await call("link again", "link_issue", { url: url("widgets", 12) });
    await call("link another thread", "link_issue", { key: "13", threadId: "main" });
    await call("link another project's", "link_issue", { url: url("gadgets", 14) });
    await call("link a lent repository", "link_issue", { url: url("elsewhere", 5) });
    await call("link a missing issue", "link_issue", { key: "404" });
    await call("link to a thread there is not", "link_issue", { key: "12", threadId: "nope" });
    await call("link, no turn under way", "link_issue", { key: "12" }, idle);
    await call("thread issues", "list_thread_issues", {});
    // What the app itself is told about the thread.
    const shell = (await agent.call("orchestration.getThreadProjection", { threadId: "held" })) as {
      success: { thread: { issues?: unknown[] } };
    };
    // A socket reply's key order carries nothing, as in the other comparisons.
    const links = workspace.normalise(shell.success.thread.issues ?? null);
    steps.push(["the thread's issues", agent.normalise(links)]);
    await call("another thread's issues", "list_thread_issues", { threadId: "main" });
    await call("unlink", "unlink_issue", { url: url("widgets", 12) });
    await call("unlink again", "unlink_issue", { key: "12" });
    await call("thread issues after unlinking", "list_thread_issues", {});
    const pull = (repo: string, number: number) => `https://github.com/acme/${repo}/pull/${number}`;
    await call("link a pull request", "link_pull_request", { url: pull("widgets", 7) });
    await call("link it again", "link_pull_request", { repository: "ACME/Widgets", number: 7 });
    await call("link by number", "link_pull_request", { number: 8 });
    await call("link in another repository", "link_pull_request", {
      repository: "acme/gadgets",
      number: 9,
      host: "github.com",
    });
    await call("link an address that names none", "link_pull_request", { url: url("widgets", 1) });
    await call("link nothing", "link_pull_request", {});
    await call("link a bad repository", "link_pull_request", { repository: "widgets", number: 1 });
    await call("link, no turn under way", "link_pull_request", { number: 8 }, idle);
    await call("link to another thread", "link_pull_request", { number: 8, threadId: "main" });
    await call("link a pull request to a thread there is not", "link_pull_request", {
      number: 8,
      threadId: "nope",
    });
    await call("link many", "link_pull_requests", {
      urls: [
        pull("widgets", 7),
        pull("widgets", 10),
        pull("gadgets", 11),
        pull("widgets", 10),
        "no",
      ],
    });
    await call("unlink", "unlink_pull_request", { number: 8 });
    await call("unlink again", "unlink_pull_request", { url: pull("widgets", 8) });
    await call("unlink nothing", "unlink_pull_request", {});
    await workspace.sleep(2_000);
    for (const threadId of ["held", "main"]) {
      const shell = (await agent.call("orchestration.getThreadProjection", { threadId })) as {
        success: { thread: { pullRequests?: Array<Record<string, unknown>> } };
      };
      const links = (shell.success.thread.pullRequests ?? []).map(
        ({ host, repository, number, url: address, source }) => ({
          host,
          repository,
          number,
          url: address,
          source,
        }),
      );
      steps.push([`${threadId}'s pull requests`, links]);
    }
    return steps;
  } catch (error) {
    steps.push(["stopped", String(error).slice(0, 2_000)]);
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
const rust = await ask("rust");
// The chats' own checkpoints, which the checkpoint comparisons cover.
finish("MCP issues comparison", node, rust, {
  differs: {
    "link a pull request to a thread there is not":
      "Rust links no environments, so it gives no hint about them",
  },
  known: [
    [
      /^git .*(refs\/ocean\/orchestration-v2|rev-parse|add -A|write-tree|commit-tree)/,
      "the chats' checkpoints",
    ],
    // The background status sync, which compare-pull-sync-socket holds to Node.
    [
      /"operationName":"PullRequestSummaryWithStacks"/,
      "the same summaries, split into requests as they happened to arrive",
    ],
  ],
});
