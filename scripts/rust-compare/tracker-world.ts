// What the fake Linear and Jira hold: a team and a project with issues in each
// state, comments, templates and people.
//
import { connection, NotFound } from "./fake-github.ts";
import type { ApiReply, ApiRequest, Json } from "./github-fixtures.ts";

const person = (id: string, displayName: string, name: string, avatarUrl: string | null) => ({
  id,
  name,
  displayName,
  email: `${displayName || id}@acme.test`,
  avatarUrl,
});

export function linearRoot() {
  const ada = person("u-ada", "ada", "Ada Lovelace", "https://linear.invalid/ada.png");
  const bob = person("u-bob", "bob", "Bob Byte", null);
  const nameless = person("u-none", "", "No Handle", null);
  const bot = { name: "GitHub", userDisplayName: null, avatarUrl: "https://linear.invalid/gh.png" };
  const state = (id: string, name: string, type: string, position: number) => ({
    id,
    name,
    type,
    position,
  });
  const states = [
    state("s-done", "Done", "completed", 3),
    state("s-progress", "In Progress", "started", 2),
    state("s-todo", "Todo", "unstarted", 1),
    state("s-backlog", "Backlog", "backlog", 0),
    state("s-cancel", "Canceled", "canceled", 4),
    state("s-dup", "Duplicate", "duplicate", 5),
    state("s-triage", "Triage", "triage", 9),
    state("s-review", "In Review", "started", 1.5),
  ];
  const named = (id: string) => states.find((entry) => entry.id === id)!;
  const label = (id: string, name: string, color: string, description: string | null = null) => ({
    id,
    name,
    color,
    description,
  });
  const bug = label("l-bug", "Bug", "#d73a4a", "Something is broken");
  const feature = label("l-feature", "Feature", "#a2eeef");
  const urgent = label("l-urgent", "Urgent", "#ff0000", "Across the workspace");

  const reaction = (id: string, emoji: string, user: unknown) => ({ id, emoji, user });
  const comment = (id: string, body: string, extra: Json = {}) => ({
    id,
    body,
    createdAt: "2026-11-03T12:00:00.000Z",
    url: `https://linear.app/acme/issue/ENG-1#comment-${id}`,
    user: ada,
    botActor: null,
    reactions: [],
    issue: { id: "i-1" },
    ...extra,
  });
  const comments = [
    comment("c-1", "First.", {
      reactions: [
        reaction("r-1", "👍", ada),
        reaction("r-2", "+1", bob),
        reaction("r-3", "❤️", bob),
        reaction("r-4", "unknown-emoji", bob),
        reaction("r-5", "tada", null),
      ],
    }),
    comment("c-2", "From a bot.", { user: null, botActor: bot }),
    comment("c-3", "Nobody.", { user: null, botActor: null }),
    ...Array.from({ length: 52 }, (_, index) => comment(`c-${index + 10}`, `Reply ${index}.`)),
  ];
  const history = (id: string, extra: Json) => ({
    id,
    createdAt: "2026-11-04T09:00:00.000Z",
    actor: ada,
    botActor: null,
    fromState: null,
    toState: null,
    fromAssignee: null,
    toAssignee: null,
    addedLabels: null,
    removedLabels: null,
    fromTitle: null,
    toTitle: null,
    ...extra,
  });
  const histories = [
    history("h-1", { fromState: named("s-todo"), toState: named("s-done") }),
    history("h-2", { fromState: named("s-done"), toState: named("s-progress"), actor: bob }),
    history("h-3", { fromState: named("s-todo"), toState: named("s-progress") }),
    history("h-4", { addedLabels: [bug, feature], removedLabels: [urgent] }),
    history("h-5", { fromAssignee: ada, toAssignee: bob }),
    history("h-6", { fromAssignee: bob, toAssignee: bob, fromTitle: "A", toTitle: "A" }),
    history("h-7", { fromTitle: "Old", toTitle: "New", actor: null, botActor: bot }),
    history("h-8", { toState: named("s-todo"), actor: null }),
  ];
  const attachment = (url: string, title: string, metadata: Json) => ({
    url,
    title,
    sourceType: "github",
    metadata,
  });
  const attachments = [
    attachment("https://github.com/acme/widgets/pull/7", "Fix it", { status: "merged" }),
    attachment("https://github.com/acme/widgets/pull/8", "  ", { status: "draft" }),
    attachment("https://github.com/acme/widgets/pull/8", "Twice", {}),
    attachment("https://gitlab.com/acme/group/tool/-/merge_requests/3?x=1", "Lab", {
      status: "closed",
      draft: true,
    }),
    attachment("https://figma.example/design", "Design", {}),
  ];

  const issue = (
    identifier: string,
    title: string,
    stateId: string,
    extra: Json = {},
  ): Json & { identifier: string } => {
    const [team, number] = identifier.split("-");
    return {
      id: `i-${number}`,
      identifier,
      number: Number(number),
      title,
      url: `https://linear.app/acme/issue/${identifier}`,
      createdAt: `2026-11-0${number}T10:00:00.000Z`,
      updatedAt: `2026-11-0${number}T11:00:00.000Z`,
      completedAt: null,
      canceledAt: null,
      state: named(stateId),
      team: { key: team, states: connection(states) },
      creator: ada,
      botActor: null,
      assignee: null,
      labels: connection([]),
      description: `Body of ${identifier}.`,
      comments: connection([]),
      reactions: [],
      attachments: connection([]),
      history: connection([]),
      ...extra,
    };
  };
  const issues = [
    issue("ENG-1", "Login fails", "s-progress", {
      assignee: ada,
      creator: bob,
      labels: connection([bug, urgent]),
      comments: connection(comments),
      reactions: [reaction("r-6", "🚀", ada), reaction("r-7", "rocket", bob)],
      attachments: connection(attachments),
      history: connection(histories),
    }),
    issue("ENG-2", "Ship it", "s-done", {
      completedAt: "2026-11-05T10:00:00.000Z",
      creator: null,
      botActor: bot,
      description: null,
    }),
    issue("ENG-3", "Never mind", "s-cancel", {
      canceledAt: "2026-11-06T10:00:00.000Z",
      creator: nameless,
    }),
    issue("ENG-4", "Unowned bot", "s-todo", {
      creator: null,
      botActor: { name: null, userDisplayName: null, avatarUrl: null },
    }),
    issue("OPS-5", "Rotate keys", "s-todo", { assignee: bob }),
  ];

  const template = (id: string, name: string, extra: Json = {}) => ({
    id,
    name,
    description: `About ${name}.`,
    content: null,
    type: "issue",
    hasFormFields: false,
    templateData: {},
    ...extra,
  });
  const templates = [
    template("t-plain", "Bug report", {
      content: "## Steps",
      templateData: JSON.stringify({ title: "Bug: ", labelIds: ["l-bug", "l-gone"] }),
    }),
    template("t-data", "From data", {
      description: null,
      templateData: { description: "Described.", assigneeId: "u-bob" },
    }),
    template("t-rich", "Rich only", { templateData: { descriptionData: { type: "doc" } } }),
    template("t-form", "Form", { hasFormFields: true, content: "x" }),
    template("t-broken", "Unreadable data", { templateData: "{not json" }),
    template("t-wrong", "Wrong data", { templateData: { title: 7 } }),
    template("t-project", "A project's", { type: "project" }),
  ];
  const team = (key: string, name: string, extra: Json = {}) => ({
    id: `team-${key}`,
    key,
    name,
    states: connection(states),
    labels: connection([bug, feature]),
    members: connection([ada, bob, nameless]),
    templates: connection(key === "ENG" ? templates : []),
    ...extra,
  });
  const teams = [
    team("ENG", "Engineering"),
    team("OPS", "Operations", {
      members: connection([bob], { pageInfo: { hasNextPage: true, endCursor: "c1" } }),
    }),
  ];

  return {
    viewer: ada,
    organization: { urlKey: "acme" },
    teams: (args: { filter?: { key?: { eq?: string } } }) =>
      connection(
        teams.filter(
          (entry) => args.filter?.key?.eq === undefined || entry.key === args.filter.key.eq,
        ),
      )({}),
    issues: (args: {
      first?: number;
      after?: string;
      filter: { team?: { key?: { eq?: string } } };
    }) =>
      connection(
        issues.filter((entry) => entry.identifier.startsWith(`${args.filter.team?.key?.eq}-`)),
      )(args),
    // By identifier, or by the id a write already read.
    issue: ({ id }: { id: string }) =>
      issues.find((entry) => entry.identifier === id || entry.id === id) ??
      new NotFound("Entity not found: Issue - Could not find referenced Issue."),
    issueLabels: () => connection([urgent])({}),
    // Writes change nothing; what was sent is what is compared.
    commentCreate: ({ input }: { input: { body: string } }) => ({
      success: input.body !== "refused",
    }),
    issueCreate: ({ input }: { input: { title: string } }) => ({
      success: input.title !== "refused",
      issue:
        input.title === "nothing"
          ? null
          : { identifier: "ENG-9", url: "https://linear.app/acme/issue/ENG-9" },
    }),
    issueUpdate: ({ input }: { input: { title?: string } }) => ({
      success: input.title !== "refused",
    }),
    reactionCreate: ({ input }: { input: { emoji: string } }) => ({
      success: input.emoji !== "👎",
    }),
    reactionDelete: () => ({ success: true }),
    comment: ({ id }: { id: string }) => {
      const found = comments.find((entry) => entry.id === id);
      if (found !== undefined) return found;
      if (id === "c-other") return comment(id, "Elsewhere.", { issue: { id: "i-2" } });
      if (id === "c-loose") return comment(id, "On a document.", { issue: null });
      return new NotFound("Entity not found: Comment - Could not find referenced Comment.");
    },
  };
}

/** The refusals Linear answers a token with. */
export function linearRefusal(request: ApiRequest): ApiReply | undefined {
  const refuse = (status: number, message: string, code: string, headers = {}) => ({
    status,
    headers,
    body: { errors: [{ message, extensions: { code } }] },
  });
  switch (request.headers.authorization) {
    case "lin_bad":
      return refuse(401, "Authentication required, not authenticated", "AUTHENTICATION_ERROR");
    case "lin_refused":
      return refuse(400, "  You cannot do that.  ", "INPUT_ERROR");
    case "lin_limited":
      return refuse(400, "Rate limit exceeded", "RATELIMITED", {
        "x-ratelimit-requests-reset": "4102444800000",
      });
    case "lin_broken":
      return { status: 500, body: "<html>oops</html>" };
    case "lin_odd":
      return { body: { data: { viewer: {} } } };
    default:
      return undefined;
  }
}

const jiraUser = (accountId: string, displayName: string | null, extra: Json = {}) => ({
  accountId,
  displayName,
  emailAddress: `${accountId}@acme.test`,
  accountType: "atlassian",
  avatarUrls: { "48x48": `https://jira.invalid/${accountId}.png` },
  ...extra,
});

const text = (value: string, ...marks: Array<string | Json>) => ({
  type: "text",
  text: value,
  ...(marks.length === 0
    ? {}
    : { marks: marks.map((mark) => (typeof mark === "string" ? { type: mark } : mark)) }),
});
const node = (type: string, content?: unknown[], attrs?: Json) => ({
  type,
  ...(attrs === undefined ? {} : { attrs }),
  ...(content === undefined ? {} : { content }),
});
const paragraph = (...content: unknown[]) => node("paragraph", content);
const doc = (...content: unknown[]) => ({ type: "doc", version: 1, content });
const link = (href: string) => ({ type: "link", attrs: { href } });

/** Rich text of every kind the reader words, one document per comment. */
export const DOCUMENTS = [
  doc(paragraph(text("Plain words."))),
  doc(
    node("heading", [text("Title #")], { level: 2 }),
    node("heading", [text("Deep")], { level: 9 }),
  ),
  doc(
    paragraph(
      text("bold ", "strong"),
      text(" slanted ", "em"),
      text("gone", "strike"),
      text("all", "strong", "em", "strike"),
      text("  ", "strong"),
    ),
  ),
  doc(
    paragraph(
      text("a`b", "code"),
      node("hardBreak"),
      text("`edge", "code"),
      text(" spaced ", "code"),
      text("``two``", "code", link("https://example.com/x y")),
    ),
  ),
  doc(
    paragraph(
      text("plain", link("https://example.com/(a)\\b")),
      text(" angle", link("https://example.com/<a> b")),
      text("no href", "link"),
    ),
  ),
  doc(paragraph(text("\\ ` * ~ [ ] < & _lead tail_ in_side é_ 9_9"))),
  doc(
    paragraph(text("# not a heading")),
    paragraph(text("  > not a quote")),
    paragraph(text("+ plus")),
    paragraph(text("=== under")),
    paragraph(text("12. not a list")),
    paragraph(text("3) nor this")),
  ),
  doc(
    node("bulletList", [
      node("listItem", [paragraph(text("one")), paragraph(text("more"))]),
      node("listItem", [
        paragraph(text("two")),
        node("orderedList", [node("listItem", [paragraph(text("inner"))])], { order: 4 }),
      ]),
      node("listItem", [
        paragraph(text("three")),
        node("bulletList", [node("listItem", [paragraph(text("deep"))])]),
      ]),
    ]),
    node(
      "orderedList",
      [
        node("listItem", [paragraph(text("first"))]),
        node("listItem", [paragraph(text("second\n\nblank"))]),
      ],
      { order: 9 },
    ),
  ),
  doc(
    node("taskList", [
      node("taskItem", [text("done")], { state: "DONE" }),
      node("taskItem", [text("todo")], { state: "TODO" }),
    ]),
  ),
  doc(
    node("codeBlock", [text("let a = 1;\n```\ninside")], { language: "rust" }),
    node("codeBlock", [], {}),
    node("codeBlock", [text("x")], { language: "" }),
  ),
  doc(
    node("blockquote", [paragraph(text("quoted")), paragraph(text("twice"))]),
    node("panel", [paragraph(text("note"))], { panelType: "info" }),
    node("rule"),
    node("expand", [paragraph(text("hidden"))], { title: "More" }),
    node("nestedExpand", [paragraph(text("untitled"))]),
  ),
  doc(
    node("table", [
      node("tableRow", [
        node("tableHeader", [paragraph(text("a|b"))]),
        node("tableHeader", [paragraph(text("c"), node("hardBreak"), text("d"))]),
      ]),
      node("tableRow", [node("tableCell", [paragraph(text("1")), paragraph(text("2"))])]),
    ]),
    node("table", []),
  ),
  doc(
    paragraph(
      node("mention", undefined, { id: "x", text: "@Ada" }),
      node("mention", undefined, {}),
      node("emoji", undefined, { shortName: ":smile:", text: "😄" }),
      node("emoji", undefined, { shortName: ":custom:" }),
      node("inlineCard", undefined, { url: "https://example.com/card" }),
      node("status", undefined, { text: "BLOCKED" }),
      node("date", undefined, { timestamp: "1767139200000" }),
      node("date", undefined, { timestamp: "soon" }),
      node("mediaInline", undefined, {}),
      node("placeholder", [text("inside unknown")]),
    ),
  ),
  doc(
    node("mediaSingle", [node("media", undefined, { id: "m" })]),
    node("mediaGroup", []),
    node("blockCard", undefined, { url: "https://example.com/block" }),
    node("embedCard", undefined, {}),
    node("decisionList", [node("decisionItem", [text("decided")])]),
    node("unknownLeaf"),
  ),
  null,
  "not a document",
  doc(),
];

/** More descriptions Markdown can and cannot write back. */
const EDITED_DOCUMENTS = [
  doc(node("table", [node("tableRow", [node("tableHeader", [paragraph(text("a"))])])])),
  doc(node("table", [node("tableRow", [node("tableCell", [paragraph(text("a"))])])])),
  doc(
    node("table", [
      node("tableRow", [node("tableHeader", [paragraph(text("a"))])]),
      node("tableRow", [node("tableHeader", [paragraph(text("b"))])]),
    ]),
  ),
  doc(
    node("table", [
      node("tableRow", [node("tableHeader", [paragraph(text("a"))], { colspan: 2 })]),
    ]),
  ),
  doc(
    node("table", [
      node("tableRow", [node("tableHeader", [paragraph(text("a"))], { rowspan: 1 })]),
      node("tableRow", [node("tableCell", [paragraph(text("b"))], { rowspan: "3" })]),
    ]),
  ),
  doc(node("table", [node("tableRow", [node("tableHeader", [node("bulletList", [])])])])),
  doc(node("taskList", [node("taskList", [node("taskItem", [text("x")], { state: "TODO" })])])),
  doc(paragraph(text("underlined", "underline"))),
  doc(paragraph(text("colored", { type: "textColor", attrs: { color: "#ff0000" } }))),
  doc(paragraph(text("fine", "strong", "em", "strike", "code", link("https://example.com")))),
  doc(node("extension", undefined, { extensionKey: "x" })),
  doc(node("layoutSection", [])),
  doc(node("blockquote", [paragraph(node("mention", undefined, { text: "@x" }))])),
];

const jiraWrite = (body: string, what: string): ApiReply => {
  const refused = { status: 400, body: { errorMessages: [], errors: { summary: "Refused." } } };
  if (what === "POST issue") {
    if (body.includes('"refuse me"')) return refused;
    if (body.includes('"no key"')) return { status: 201, body: { id: "1" } };
    if (body.includes('"empty answer"')) return { status: 204 };
    return { status: 201, body: { id: "10050", key: "SHOP-50" } };
  }
  if (/^PUT issue\/[^/]+$/.test(what)) {
    if (body.includes('"refuse me"')) return refused;
    if (body.includes('"words back"')) return { status: 200, body: "<html>no</html>" };
    return { status: 204 };
  }
  if (/^POST issue\/[^/]+\/transitions$/.test(what)) {
    return what.includes("SHOP-2") ? { status: 409, body: {} } : { status: 204 };
  }
  if (/^POST issue\/[^/]+\/comment$/.test(what)) {
    if (body.includes('"refuse me"')) return { status: 403, body: {} };
    if (body.includes('"words back"')) return { status: 201, body: "<html>no</html>" };
    return { status: 201, body: { id: "99" } };
  }
  return { status: 404, body: "<html>no such page</html>" };
};

export function jiraRest(options: { readonly serviceDesk: boolean }) {
  const ada = jiraUser("acc-ada", "Ada Lovelace");
  const robot = jiraUser("acc-bot", "Automation", { accountType: "app", avatarUrls: null });
  const nameless = jiraUser("acc-none", null, { avatarUrls: {} });
  const status = (name: string, category: string | null) => ({
    name,
    ...(category === null ? {} : { statusCategory: { key: category } }),
  });
  const todo = status("To Do", "new");
  const doing = status("In Progress", "indeterminate");
  const done = status("Done", "done");
  const odd = status("Odd", null);
  const transitions = [
    { id: "31", name: "Finish", to: done },
    { id: "11", name: "Back to do", to: todo },
    { id: "41", name: "Cancel", to: done },
    { id: "51", name: "Park", to: odd },
  ];
  const project = {
    key: "SHOP",
    projectTypeKey: options.serviceDesk ? "service_desk" : "software",
  };
  const item = (field: string, fromString: string | null, toString: string | null) => ({
    field,
    fromString,
    toString,
  });
  const histories = [
    {
      id: "h1",
      author: ada,
      created: "2026-11-04T09:00:00.000+0100",
      items: [item("status", "To Do", "Done"), item("resolution", null, "Fixed")],
    },
    {
      id: "h2",
      author: robot,
      created: "2026-11-04T10:00:00.000-0530",
      items: [item("status", "Done", "To Do"), item("resolution", "Fixed", null)],
    },
    {
      id: "h3",
      author: null,
      created: "not a date",
      items: [item("status", "To Do", " "), item("labels", "a b", "b c  d")],
    },
    {
      id: "h4",
      created: "2026-11-04T11:00:00.000Z",
      items: [
        item("assignee", "Ada", "Bob"),
        item("assignee", null, "Ada"),
        item("summary", "Old", "New"),
        item("Rank", "1", "2"),
      ],
    },
  ];
  const issue = (number: number, summary: string, state: unknown, extra: Json = {}) => ({
    id: `1000${number}`,
    key: `SHOP-${number}`,
    fields: {
      summary,
      status: state,
      project,
      reporter: ada,
      assignee: null,
      labels: ["web", "urgent"],
      created: `2026-10-0${number}T10:00:00.000+0000`,
      updated: `2026-11-0${number}T12:00:00.000+0200`,
      resolutiondate: null,
      description: DOCUMENTS[7],
      ...extra,
    },
    transitions,
    changelog: { histories },
  });
  const issues = [
    issue(1, "Cart is empty", doing, { assignee: robot }),
    issue(2, "Checkout", done, { resolutiondate: "2026-11-05T10:00:00.000+0000", reporter: null }),
    issue(3, "Typo", todo, {
      labels: null,
      assignee: nameless,
      description: null,
      project: { key: "SHOP", projectTypeKey: "software" },
    }),
  ];
  // SHOP-100 and on hold one description each, for edits that would rewrite it.
  const described = [...DOCUMENTS, ...EDITED_DOCUMENTS];
  const deep = jiraUser("acc-deep", "Deep Person");
  const far = jiraUser("acc-far", "Far Away");
  const comments = DOCUMENTS.map((body, index) => ({
    id: `c${index}`,
    author: index % 3 === 0 ? ada : index % 3 === 1 ? null : robot,
    body,
    created: "2026-11-03T12:00:00.000+0000",
    jsdPublic: index % 4 === 0 ? false : index % 4 === 1 ? true : null,
  }));
  const page = <T>(items: ReadonlyArray<T>, url: URL) => {
    const start = Number(url.searchParams.get("startAt") ?? 0);
    return items.slice(start, start + Number(url.searchParams.get("maxResults") ?? 50));
  };
  const notFound = {
    status: 404,
    body: { errorMessages: ["Issue does not exist or you do not have permission to see it."] },
  };

  return (request: ApiRequest, url: URL): ApiReply => {
    const path = url.pathname.replace("/rest/api/3/", "");
    const [, key, rest] = /^issue\/([^/]+)(?:\/(.+))?$/.exec(path) ?? [];
    const createmeta = /^issue\/createmeta\/([^/]+)\/issuetypes$/.exec(path)?.[1];
    if (createmeta !== undefined) {
      const type = (id: string, name: string, subtask?: boolean) => ({
        id,
        name,
        ...(subtask === undefined ? {} : { subtask }),
      });
      const types: Record<string, unknown[]> = {
        SHOP: [type("1", "Sub-task", true), type("2", "Story"), type("3", "Task", false)],
        OPS: [type("9", "Sub-task", true), type("10", "Bug")],
        P0: [type("9", "Sub-task", true)],
        P1: [],
      };
      return types[createmeta] === undefined
        ? notFound
        : { body: { issueTypes: types[createmeta] } };
    }
    if (request.method !== "GET" && path !== "search/jql") {
      return jiraWrite(request.body, `${request.method} ${path}`);
    }
    if (path === "myself") return { body: ada };
    if (path === "project/search") {
      return {
        body: {
          values: page(
            [
              { key: "SHOP", name: "Shop" },
              { key: "OPS", name: "Operations" },
              { key: " ", name: "Blank" },
              ...Array.from({ length: 101 }, (_, index) => ({
                key: `P${index}`,
                name: `Project ${index}`,
              })),
            ],
            url,
          ),
        },
      };
    }
    if (path === "search/jql") {
      const asked = JSON.parse(request.body) as {
        jql: string;
        maxResults: number;
        nextPageToken?: string;
      };
      if (asked.jql.includes("SHOP-99")) {
        return { status: 400, body: { errorMessages: [], errors: { jql: "No issue SHOP-99." } } };
      }
      if (asked.jql.includes('"limit me"')) {
        return { status: 429, headers: { "retry-after": "soon" }, body: {} };
      }
      const start = Number(asked.nextPageToken ?? 0);
      const found = issues.slice(start, start + asked.maxResults);
      return {
        body: {
          issues: found,
          ...(start + found.length < issues.length
            ? { nextPageToken: String(start + found.length) }
            : {}),
        },
      };
    }
    if (key !== undefined && rest === undefined) {
      const at = Number(/^SHOP-(1\d\d)$/.exec(key)?.[1] ?? Number.NaN) - 100;
      if (at >= 0 && at < described.length) {
        return { body: issue(Number(at + 100), "Described", todo, { description: described[at] }) };
      }
      const found = issues.find((entry) => entry.key === key);
      return found === undefined ? notFound : { body: found };
    }
    if (key !== undefined && rest === "comment") {
      return key === "SHOP-1"
        ? { body: { comments: page(comments, url), total: comments.length } }
        : key === "SHOP-2" || key === "SHOP-3"
          ? { body: { comments: [], total: 0 } }
          : notFound;
    }
    if (path === "mypermissions") {
      // SHOP-3's cannot be read, so everything is offered.
      return url.searchParams.get("issueKey") === "SHOP-3"
        ? { status: 500, body: "nope" }
        : {
            body: {
              permissions: {
                TRANSITION_ISSUES: { havePermission: true },
                ADD_COMMENTS: { havePermission: false },
                EDIT_ISSUES: { havePermission: true },
              },
            },
          };
    }
    if (path === "label") return { body: { values: page(["web", "urgent", " ", "api"], url) } };
    if (path === "user/assignable/search") {
      const query = url.searchParams.get("query")?.toLowerCase();
      const accountId = url.searchParams.get("accountId");
      if (accountId !== null) {
        return {
          body: page(
            [ada, robot, far].filter((user) => user.accountId === accountId),
            url,
          ),
        };
      }
      return {
        body: page(
          [ada, robot, nameless].filter(
            (user) => query === undefined || user.displayName?.toLowerCase().includes(query),
          ),
          url,
        ),
      };
    }
    if (path === "user/search") {
      const query = url.searchParams.get("query")?.toLowerCase();
      return {
        body: [ada, robot, deep].filter((user) => user.displayName?.toLowerCase() === query),
      };
    }
    return { status: 404, body: "<html>no such page</html>" };
  };
}
