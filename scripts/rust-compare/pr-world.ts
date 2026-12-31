// The repositories the pull request comparisons read and write: one built afresh
// per server, so a write on one side never shows on the other.
//
import { connection, NotFound, Refusal } from "./fake-github.ts";
import type { Json } from "./github-fixtures.ts";

export const oid = (letter: string) => letter.repeat(40);
const day = (n: number, hour = 10) =>
  `2026-11-${String(n).padStart(2, "0")}T${String(hour).padStart(2, "0")}:00:00Z`;

const user = (login: string, name: string | null, id: string, databaseId: number) => ({
  __typename: "User",
  id,
  databaseId,
  login,
  name,
  avatarUrl: `https://avatars.invalid/${login}`,
});

interface Repository {
  readonly id: string;
  readonly nameWithOwner: string;
  readonly viewerPermission: string;
  readonly prs: Map<number, PullRequest>;
}

/** What the fake reads back of a pull request; the rest is only served. */
interface PullRequest {
  readonly id: string;
  readonly number: number;
  readonly state: string;
  readonly isDraft: boolean;
  readonly headRefName: string;
  readonly headRefOid: string;
  readonly baseRefOid: string;
  readonly updatedAt: string;
  readonly author: { readonly login: string };
  readonly repository: Repository;
}

export interface WorldOptions {
  /** Two open layers on top of `main`, at these commits. */
  readonly stack?: readonly [lower: string, upper: string];
  /** Gives the upper layer review threads, two of them already closed. */
  readonly reviewed?: boolean;
  /** A merged pull request from `shipped`, whose head is this commit. */
  readonly shipped?: string;
}

export function createWorld(options: WorldOptions = {}) {
  const host = "github.com";
  const octocat = user("octocat", "The Octocat", "U_1", 42);
  const hubot = user("hubot", "Hubot", "U_2", 43);
  const contributor = user("contributor", null, "U_3", 44);
  const dependabot = {
    __typename: "Bot",
    id: "B_1",
    databaseId: 45,
    login: "dependabot",
    name: null,
    avatarUrl: "https://avatars.invalid/dependabot",
  };
  const team = {
    __typename: "Team",
    id: "T_1",
    slug: "core",
    combinedSlug: "acme/core",
    name: "Core team",
    avatarUrl: "https://avatars.invalid/core",
  };
  const actors = [octocat, hubot, contributor, dependabot];

  const reactions = (...groups: Array<[content: string, mine: boolean, by: unknown[]]>) =>
    groups.map(([content, viewerHasReacted, by]) => ({
      content,
      viewerHasReacted,
      reactors: connection(by),
    }));

  const nodes = new Map<string, unknown>();
  for (const actor of [...actors, team]) nodes.set(actor.id, actor);
  const known = <T extends { id: string }>(thing: T): T => {
    nodes.set(thing.id, thing);
    return thing;
  };

  const checkRun = (
    name: string,
    conclusion: string | null,
    status = "COMPLETED",
    run: number | null = null,
    workflow = "CI",
  ) => ({
    __typename: "CheckRun",
    name,
    status,
    conclusion,
    startedAt: day(5, 9),
    completedAt: status === "COMPLETED" ? day(5, 10) : null,
    detailsUrl:
      run === null
        ? `https://ci.invalid/${name}`
        : `https://${host}/acme/widgets/actions/runs/${run}/job/1`,
    isRequired: () => name === "build",
    checkSuite: {
      workflowRun:
        run === null
          ? null
          : {
              event: "pull_request",
              runNumber: run,
              workflow: { id: `W_${workflow}`, name: workflow },
            },
    },
  });
  const statusContext = (context: string, state: string) => ({
    __typename: "StatusContext",
    context,
    state,
    targetUrl: `https://status.invalid/${context}`,
    createdAt: day(5, 9),
    description: `${context} ${state.toLowerCase()}`,
    isRequired: () => false,
  });

  /** A head's checks, with the counts by state a watch's cheap read asks for. */
  const contexts = (checks: ReadonlyArray<unknown>) => {
    const counted = (type: string, state: (check: Json) => unknown) => {
      const counts = new Map<unknown, number>();
      for (const check of checks as Json[]) {
        if (check.__typename === type)
          counts.set(state(check), (counts.get(state(check)) ?? 0) + 1);
      }
      return [...counts].map(([name, count]) => ({ state: name, count }));
    };
    return connection(checks, {
      checkRunCountsByState: counted("CheckRun", (check) => check.conclusion ?? check.status),
      statusContextCountsByState: counted("StatusContext", (check) => check.state),
    });
  };

  const repositories = new Map<string, Repository>();

  function pullRequest(
    repo: Repository,
    number: number,
    values: {
      title: string;
      author: typeof octocat | typeof dependabot;
      updated: number;
      state?: "OPEN" | "CLOSED" | "MERGED";
      draft?: boolean;
      head?: string;
      headOwner?: string;
      headSha?: string;
      checks?: unknown[];
      rollup?: string;
      behindBy?: number;
      comments?: unknown[];
      reviews?: unknown[];
      threads?: unknown[];
      dismissals?: unknown[];
      files?: Array<[path: string, additions: number, deletions: number, viewed: string]>;
      requests?: unknown[];
      labels?: Array<{ name: string; color: string; description: string | null }>;
      latestReviews?: unknown[];
      mergeability?: string;
      autoMerge?: boolean;
      queued?: boolean;
      removals?: unknown[];
      stackBase?: string;
      refused?: boolean;
    },
  ) {
    const state = values.state ?? "OPEN";
    const owner = repo.nameWithOwner.split("/")[0]!;
    const headOwner = values.headOwner ?? owner;
    const headSha = values.headSha ?? oid("a");
    const cross = headOwner !== owner;
    const branch = values.head ?? `feature-${number}`;
    const files = values.files ?? [["src/app.ts", 3, 1, "UNVIEWED"]];
    // A token that may not read checks or name a requested team.
    const forbidden = () =>
      new Refusal("FORBIDDEN", "Resource not accessible by personal access token");
    const rollup =
      values.checks === undefined
        ? null
        : {
            state: values.rollup ?? "SUCCESS",
            contexts: values.refused === true ? forbidden : contexts(values.checks),
          };
    const headCommit = {
      __typename: "Commit",
      id: `C_${number}_2`,
      oid: headSha,
      messageHeadline: "Second change",
      committedDate: day(values.updated),
      additions: 2,
      deletions: 1,
      changedFilesIfAvailable: 1,
      parents: connection([{}]),
      authors: connection([
        { name: values.author.login, avatarUrl: values.author.avatarUrl, user: values.author },
        { name: "Unlinked Writer", avatarUrl: "https://avatars.invalid/unlinked", user: null },
      ]),
      statusCheckRollup: rollup,
    };
    const merge = {
      ...headCommit,
      id: `C_${number}_1`,
      oid: oid("b"),
      messageHeadline: "Merge main",
      committedDate: day(3),
      parents: connection([{}, {}]),
      statusCheckRollup: null,
    };
    known(headCommit);
    known(merge);
    const pr = {
      __typename: "PullRequest",
      id: `PR_${repo.nameWithOwner}_${number}`,
      number,
      title: values.title,
      url: `https://${host}/${repo.nameWithOwner}/pull/${number}`,
      body: `Body of #${number}.\n\nSee #9.`,
      state,
      isDraft: values.draft ?? false,
      mergeable: values.mergeability ?? (state === "OPEN" ? "MERGEABLE" : "UNKNOWN"),
      mergeStateStatus: (values.behindBy ?? 0) > 0 ? "BEHIND" : "CLEAN",
      reviewDecision: values.reviews === undefined ? null : "CHANGES_REQUESTED",
      additions: files.reduce((sum, file) => sum + file[1], 0),
      deletions: files.reduce((sum, file) => sum + file[2], 0),
      changedFiles: files.length,
      createdAt: day(1),
      updatedAt: day(values.updated),
      mergedAt: state === "MERGED" ? day(values.updated) : null,
      closedAt: state === "OPEN" ? null : day(values.updated),
      mergeCommit: state === "MERGED" ? { oid: oid("c") } : null,
      mergedBy: state === "MERGED" ? hubot : null,
      headRefName: branch,
      baseRefName: "main",
      headRefOid: headSha,
      baseRefOid: oid("d"),
      isCrossRepository: cross,
      maintainerCanModify: cross,
      headRepositoryOwner: { __typename: "User", login: headOwner },
      headRepository: {
        id: cross ? `R_${headOwner}` : repo.id,
        name: repo.nameWithOwner.split("/")[1],
        nameWithOwner: `${headOwner}/${repo.nameWithOwner.split("/")[1]}`,
        viewerPermission: cross ? "READ" : repo.viewerPermission,
      },
      headRef: state === "OPEN" ? { id: `REF_${number}` } : null,
      author: values.author,
      autoMergeRequest: values.autoMerge === true ? { mergeMethod: "SQUASH" } : null,
      mergeQueueEntry: values.queued === true ? { state: "AWAITING_CHECKS", position: 2 } : null,
      isInMergeQueue: values.queued === true,
      isMergeQueueEnabled: false,
      viewerCanUpdate: true,
      viewerDidAuthor: values.author === octocat,
      viewerCanUpdateBranch: (values.behindBy ?? 0) > 0,
      viewerMergeBodyText: () =>
        `* Second change\n\nCo-authored-by: Claude <noreply@anthropic.com>`,
      reviewRequests: connection(
        values.refused === true
          ? [{ requestedReviewer: forbidden }]
          : (values.requests ?? []).map((requestedReviewer) => ({ requestedReviewer })),
      ),
      latestReviews: connection(values.latestReviews ?? []),
      latestOpinionatedReviews: connection([]),
      labels: connection(values.labels ?? []),
      commits: connection([{ commit: merge }, { commit: headCommit }]),
      comments: connection(values.comments ?? []),
      reviews: connection(values.reviews ?? []),
      reviewThreads: connection(values.threads ?? []),
      timelineItems: (args: { itemTypes?: string[]; first?: number; after?: string }) =>
        connection(
          args.itemTypes?.includes("REVIEW_DISMISSED_EVENT") === true
            ? (values.dismissals ?? [])
            : args.itemTypes?.includes("REMOVED_FROM_MERGE_QUEUE_EVENT") === true
              ? (values.removals ?? [])
              : [],
        )(args),
      files: connection(
        files.map(([path, additions, deletions, viewerViewedState]) => ({
          path,
          additions,
          deletions,
          viewerViewedState,
        })),
      ),
      stack:
        values.stackBase === undefined
          ? null
          : { number: 1, size: 2, baseRefName: values.stackBase },
      stackEntry: values.stackBase === undefined ? null : { position: 2 },
      statusCheckRollup: rollup,
      reactionGroups: reactions(["THUMBS_UP", true, [octocat, hubot]], ["EYES", false, []]),
      baseRef: {
        compare: () => ({ behindBy: values.behindBy ?? 0, aheadBy: 2 }),
        rules: connection([]),
        refUpdateRule: null,
      },
      repository: repo,
    };
    known(pr);
    repo.prs.set(number, pr);
    return pr;
  }

  function repository(nameWithOwner: string, viewerPermission: string) {
    const prs = new Map<number, PullRequest>();
    const labels = [
      { name: "bug", color: "d73a4a", description: "Broken" },
      { name: "enhancement", color: "a2eeef", description: null },
    ];
    const repo = {
      __typename: "Repository",
      id: `R_${nameWithOwner}`,
      nameWithOwner,
      viewerPermission,
      mergeCommitAllowed: true,
      squashMergeAllowed: true,
      rebaseMergeAllowed: false,
      autoMergeAllowed: true,
      prs,
      pullRequest: ({ number }: { number: number }) =>
        prs.get(number) ??
        new NotFound(`Could not resolve to a PullRequest with the number of ${number}.`),
      pullRequests: (args: {
        states?: string[];
        headRefName?: string;
        first?: number;
        after?: string;
      }) =>
        connection(
          [...prs.values()]
            .filter(
              (pr) =>
                args.states === undefined || args.states === null || args.states.includes(pr.state),
            )
            .filter((pr) => args.headRefName === undefined || pr.headRefName === args.headRefName)
            .toSorted((a, b) => b.number - a.number),
        )(args),
      issueOrPullRequest: ({ number }: { number: number }) =>
        prs.get(number) ?? new NotFound(`Could not resolve to an issue or pull request ${number}.`),
      labels: (args: { query?: string; first?: number; after?: string }) =>
        connection(labels.filter((l) => !args.query || l.name.includes(args.query)))(args),
      assignableUsers: (args: { query?: string; first?: number; after?: string }) =>
        connection([octocat, hubot].filter((u) => !args.query || u.login.includes(args.query)))(
          args,
        ),
      mentionableUsers: (args: { query?: string; first?: number; after?: string }) =>
        connection(
          [octocat, hubot, contributor].filter((u) => !args.query || u.login.includes(args.query)),
        )(args),
      ref: (args: { qualifiedName?: string }) => ({
        target: {
          __typename: "Commit",
          oid:
            [...prs.values()].find((pr) => `refs/heads/${pr.headRefName}` === args.qualifiedName)
              ?.headRefOid ?? oid("a"),
        },
        rules: connection([
          { type: "REQUIRED_LINEAR_HISTORY", parameters: null },
          {
            type: "PULL_REQUEST",
            parameters: {
              __typename: "PullRequestParameters",
              allowedMergeMethods: ["SQUASH", "MERGE"],
            },
          },
        ]),
        refUpdateRule: null,
      }),
      defaultBranchRef: { name: "main" },
    };
    repositories.set(nameWithOwner.toLowerCase(), repo);
    known(repo);
    return repo;
  }

  const widgets = repository("acme/widgets", "WRITE");
  const gadgets = repository("acme/gadgets", "READ");
  const inner = repository("acme/inner", "ADMIN");

  const reviewComment = (id: string, author: unknown, body: string, hour: number) =>
    known({
      __typename: "PullRequestReviewComment",
      id,
      pullRequest: () => widgets.prs.get(7),
      author,
      body,
      createdAt: day(4, hour),
      lastEditedAt: id.endsWith("1") ? day(4, hour + 1) : null,
      url: `https://${host}/acme/widgets/pull/7#discussion_${id}`,
      isMinimized: false,
      pullRequestReview: { url: `https://${host}/acme/widgets/pull/7#pullrequestreview-1` },
      reactionGroups: reactions(["HEART", false, [hubot]]),
    });
  const thread = (
    id: string,
    path: string,
    comments: ReturnType<typeof reviewComment>[],
    values: { resolved?: boolean; outdated?: boolean; line?: number | null; side?: string } = {},
  ) =>
    known({
      __typename: "PullRequestReviewThread",
      id,
      pullRequest: () => widgets.prs.get(7),
      isResolved: values.resolved ?? false,
      isOutdated: values.outdated ?? false,
      path,
      line: values.line === undefined ? 12 : values.line,
      diffSide: values.side ?? "RIGHT",
      comments: connection(comments),
    });
  const issueComment = (id: string, author: unknown, body: string, minimized = false) =>
    known({
      __typename: "IssueComment",
      id,
      pullRequest: () => widgets.prs.get(7),
      author,
      body,
      createdAt: day(3, 12),
      lastEditedAt: null,
      url: `https://${host}/acme/widgets/pull/7#issuecomment-${id}`,
      isMinimized: minimized,
      reactionGroups: reactions(["ROCKET", true, [octocat]]),
    });
  const review = (id: string, author: unknown, state: string, body: string, hour: number) =>
    known({
      __typename: "PullRequestReview",
      id,
      pullRequest: () => widgets.prs.get(7),
      author,
      state,
      body,
      submittedAt: day(4, hour),
      lastEditedAt: null,
      url: `https://${host}/acme/widgets/pull/7#pullrequestreview-${id}`,
      isMinimized: false,
      reactionGroups: reactions(),
    });

  const long = Array.from({ length: 12 }, (_, index) =>
    reviewComment(`long${index}`, index % 2 === 0 ? hubot : octocat, `Reply ${index}`, 11),
  );
  const changes = review("RV_1", hubot, "CHANGES_REQUESTED", "Please tidy this.", 8);
  const dismissed = review("RV_2", contributor, "DISMISSED", "", 9);

  pullRequest(widgets, 7, {
    title: "Add widget caching",
    author: octocat,
    updated: 20,
    rollup: "FAILURE",
    checks: [
      checkRun("build", "SUCCESS", "COMPLETED", 100),
      checkRun("lint", "FAILURE"),
      checkRun("e2e", null, "IN_PROGRESS"),
      checkRun("optional", "SKIPPED"),
      statusContext("coverage", "SUCCESS"),
      statusContext("deploy", "PENDING"),
    ],
    behindBy: 3,
    comments: [
      issueComment("IC_1", hubot, "Nice work."),
      issueComment("IC_2", dependabot, "Automated note.", true),
      issueComment("IC_3", octocat, "Thanks!"),
    ],
    reviews: [changes, dismissed],
    threads: [
      thread("RT_1", "src/app.ts", [reviewComment("RC_1", hubot, "Why?", 9)]),
      thread("RT_2", "src/cache.ts", long, { resolved: true, side: "LEFT" }),
      thread("RT_3", "src/old.ts", [reviewComment("RC_9", contributor, "Stale", 9)], {
        outdated: true,
        line: null,
      }),
    ],
    dismissals: [
      {
        __typename: "ReviewDismissedEvent",
        dismissalMessage: "Superseded",
        review: { id: "RV_2" },
      },
    ],
    files: [
      ["src/app.ts", 10, 2, "VIEWED"],
      ["src/cache.ts", 40, 0, "UNVIEWED"],
      ["docs/guide.md", 4, 4, "DISMISSED"],
      ["package-lock.json", 900, 100, "UNVIEWED"],
    ],
    requests: [hubot, team, dependabot],
    labels: [{ name: "enhancement", color: "a2eeef", description: null }],
    latestReviews: [
      { state: "CHANGES_REQUESTED", isMinimized: false, author: hubot },
      { state: "DISMISSED", isMinimized: false, author: contributor },
    ],
  });
  pullRequest(widgets, 8, {
    title: "Fix typo from a fork",
    author: contributor,
    updated: 18,
    draft: true,
    head: "typo",
    headOwner: "contributor",
    headSha: oid("e"),
    rollup: "PENDING",
    checks: [checkRun("build", "ACTION_REQUIRED", "COMPLETED", 200)],
  });
  pullRequest(widgets, 9, {
    title: "Bump lodash",
    author: dependabot,
    updated: 15,
    state: "MERGED",
    headSha: oid("f"),
  });
  pullRequest(widgets, 10, {
    title: "Abandoned idea",
    author: hubot,
    updated: 12,
    state: "CLOSED",
    headSha: oid("1"),
  });
  pullRequest(gadgets, 3, {
    title: "Gadget change",
    author: hubot,
    updated: 19,
    autoMerge: true,
    queued: true,
    stackBase: "release",
    removals: [
      {
        __typename: "RemovedFromMergeQueueEvent",
        id: "MQ_1",
        createdAt: day(6),
        reason: "  checks failed ",
      },
    ],
    checks: [
      checkRun("build", "CANCELLED", "COMPLETED", 5),
      checkRun("build", "SUCCESS", "COMPLETED", 6),
      checkRun("build", "NEUTRAL", "COMPLETED", 3, "Nightly"),
      checkRun("docs", "TIMED_OUT"),
      statusContext("ci", "SUCCESS"),
    ],
  });
  pullRequest(gadgets, 4, {
    title: "Checks the token cannot read",
    author: hubot,
    updated: 8,
    state: "CLOSED",
    rollup: "FAILURE",
    checks: [],
    refused: true,
  });
  pullRequest(inner, 2, { title: "Internal change", author: octocat, updated: 17 });

  const closedThreads = () => [
    thread(
      "PRRT_settled",
      "src/app.ts",
      [
        reviewComment(
          "PRRC_settled",
          hubot,
          `Why   here? <!-- a note\nnobody sees --> ${"\u{1F1EE}\u{1F1F3}".repeat(60)}`,
          9,
        ),
      ],
      { resolved: true },
    ),
    thread("PRRT_old", "src/old.ts", [reviewComment("PRRC_old", null, "Gone now.", 10)], {
      outdated: true,
    }),
    thread("PRRT_open", "src/app.ts", [reviewComment("PRRC_open", hubot, "Still open.", 11)]),
  ];

  if (options.stack !== undefined) {
    const [lower, upper] = options.stack;
    for (const [number, sha] of [
      [11, lower],
      [12, upper],
    ] as const) {
      pullRequest(widgets, number, {
        title: `Layer ${number}`,
        author: octocat,
        updated: 21,
        head: `layer-${number}`,
        headSha: sha,
        stackBase: "main",
        ...(options.reviewed === true && number === 12 ? { threads: closedThreads() } : {}),
      });
    }
  }

  if (options.shipped !== undefined) {
    pullRequest(widgets, 13, {
      title: "Already shipped",
      author: octocat,
      updated: 9,
      state: "MERGED",
      head: "shipped",
      headSha: options.shipped,
    });
  }
  const all = () => [...repositories.values()].flatMap((repo) => [...repo.prs.values()]);
  function search(args: { query: string; first?: number; after?: string }) {
    const terms = args.query.split(/\s+/);
    const values = (name: string) =>
      terms.filter((t) => t.startsWith(`${name}:`)).map((t) => t.slice(name.length + 1));
    const wanted = values("repo").map((r) => r.toLowerCase());
    const is = values("is");
    const author = values("author")[0]?.replaceAll('"', "");
    const found = all()
      .filter(
        (pr) => wanted.length === 0 || wanted.includes(pr.repository.nameWithOwner.toLowerCase()),
      )
      .filter((pr) => !is.includes("open") || pr.state === "OPEN")
      .filter((pr) => !is.includes("closed") || pr.state !== "OPEN")
      .filter((pr) => !is.includes("merged") || pr.state === "MERGED")
      .filter((pr) => !is.includes("unmerged") || pr.state !== "MERGED")
      .filter((pr) => !terms.includes("draft:true") || pr.isDraft)
      .filter((pr) => !terms.includes("draft:false") || !pr.isDraft)
      .filter((pr) => author === undefined || pr.author.login === author)
      .toSorted((a, b) => b.updatedAt.localeCompare(a.updatedAt));
    return connection(found)(args);
  }

  /** A pull request a mutation may change. */
  const target = (id: string) =>
    (nodes.get(id) as Record<string, unknown> | undefined) ??
    new NotFound("Could not resolve to a node with the global id.");
  const change = (id: string, values: Json) => {
    const pr = target(id);
    if (!(pr instanceof NotFound)) Object.assign(pr, values, { updatedAt: day(27) });
    return { pullRequest: pr, mergeQueueEntry: { pullRequest: pr } };
  };
  type Input<T> = { input: T };
  type Target = Input<{ pullRequestId: string }>;
  const mutations: Json = {
    markPullRequestReadyForReview: ({ input }: Target) =>
      change(input.pullRequestId, { isDraft: false }),
    convertPullRequestToDraft: ({ input }: Target) =>
      change(input.pullRequestId, { isDraft: true }),
    closePullRequest: ({ input }: Target) =>
      change(input.pullRequestId, { state: "CLOSED", closedAt: day(27) }),
    reopenPullRequest: ({ input }: Target) =>
      change(input.pullRequestId, { state: "OPEN", closedAt: null }),
    mergePullRequest: ({ input }: Target) =>
      change(input.pullRequestId, { state: "MERGED", mergedAt: day(27), closedAt: day(27) }),
    enablePullRequestAutoMerge: ({
      input,
    }: Input<{ pullRequestId: string; mergeMethod: string }>) =>
      change(input.pullRequestId, { autoMergeRequest: { mergeMethod: input.mergeMethod } }),
    disablePullRequestAutoMerge: ({ input }: Target) =>
      change(input.pullRequestId, { autoMergeRequest: null }),
    enqueuePullRequest: ({ input }: Target) =>
      change(input.pullRequestId, {
        isInMergeQueue: true,
        mergeQueueEntry: { state: "QUEUED", position: 1 },
      }),
    dequeuePullRequest: ({ input }: Input<{ id: string }>) =>
      change(input.id, { isInMergeQueue: false, mergeQueueEntry: null }),
    updatePullRequestBranch: ({ input }: Target) => change(input.pullRequestId, {}),
    revertPullRequest: () => ({ revertPullRequest: { id: "PR_revert" } }),
    updatePullRequest: ({ input }: Input<{ pullRequestId: string; title?: string }>) =>
      change(input.pullRequestId, input.title === undefined ? {} : { title: input.title }),
    addComment: () => ({ clientMutationId: null }),
    addPullRequestReviewThreadReply: () => ({ comment: { id: "RC_new" } }),
    resolveReviewThread: () => ({ thread: { isResolved: true } }),
    unresolveReviewThread: () => ({ thread: { isResolved: false } }),
    updateIssueComment: ({ input }: Input<{ id: string }>) => ({ issueComment: { id: input.id } }),
    updatePullRequestReviewComment: ({ input }: Input<{ pullRequestReviewCommentId: string }>) => ({
      pullRequestReviewComment: { id: input.pullRequestReviewCommentId },
    }),
    addReaction: ({ input }: Input<{ content: string }>) => ({
      reaction: { content: input.content },
    }),
    removeReaction: ({ input }: Input<{ content: string }>) => ({
      reaction: { content: input.content },
    }),
    markFileAsViewed: () => ({ clientMutationId: null }),
    unmarkFileAsViewed: () => ({ clientMutationId: null }),
    updateRefs: () => ({ clientMutationId: null }),
  };

  const viewer = octocat;
  const root: Json = {
    ...mutations,
    viewer,
    rateLimit: { cost: 1, remaining: 4999, limit: 5000, used: 1, resetAt: day(28) },
    repository: ({ owner, name }: { owner: string; name: string }) =>
      repositories.get(`${owner}/${name}`.toLowerCase()) ??
      new NotFound(`Could not resolve to a Repository with the name '${owner}/${name}'.`),
    search,
    node: ({ id }: { id: string }) => nodes.get(id) ?? new NotFound("Could not resolve to a node."),
    nodes: ({ ids }: { ids: string[] }) => ids.map((id) => nodes.get(id) ?? null),
  };

  // What the REST API serves. #7 changes these files; `package-lock.json` comes
  // without a patch, which is GitHub's way of withholding a large file's diff.
  const changed = [
    {
      filename: "src/app.ts",
      status: "modified",
      patch: "@@ -1 +1 @@\n-const a = 1;\n+const a = 2;",
    },
    { filename: "src/cache.ts", status: "added", patch: "@@ -0,0 +1 @@\n+export {};" },
    {
      filename: "docs/guide.md",
      previous_filename: "docs/old-guide.md",
      status: "renamed",
      patch: "@@ -1 +1 @@\n-Old\n+New",
    },
    { filename: "src/old.ts", status: "removed", patch: "@@ -1 +0,0 @@\n-gone" },
    { filename: "package-lock.json", status: "modified", patch: undefined },
  ].map((file) => ({ ...file, additions: 1, deletions: 1, sha: oid("2") }));
  const diffText = [
    "diff --git a/src/app.ts b/src/app.ts",
    "index 1111111..2222222 100644",
    "--- a/src/app.ts",
    "+++ b/src/app.ts",
    "@@ -1 +1 @@",
    "-const a = 1;",
    "+const a = 2;",
    "diff --git a/src/cache.ts b/src/cache.ts",
    "new file mode 100644",
    "index 0000000..3333333",
    "--- /dev/null",
    "+++ b/src/cache.ts",
    "@@ -0,0 +1 @@",
    "+export {};",
    "diff --git a/docs/old-guide.md b/docs/guide.md",
    "similarity index 90%",
    "rename from docs/old-guide.md",
    "rename to docs/guide.md",
    "@@ -1 +1 @@",
    "-Old",
    "+New",
    "diff --git a/src/old.ts b/src/old.ts",
    "deleted file mode 100644",
    "--- a/src/old.ts",
    "+++ /dev/null",
    "@@ -1 +0,0 @@",
    "-gone",
    "diff --git a/src/binary.bin b/src/binary.bin",
    "--- a/src/binary.bin",
    "+++ b/src/binary.bin",
    "diff --git a/src/big.ts b/src/big.ts",
    "--- a/src/big.ts",
    "+++ b/src/big.ts",
    "diff --git a/package-lock.json b/package-lock.json",
    "index 4444444..5555555 100644",
    "--- a/package-lock.json",
    "+++ b/package-lock.json",
    "@@ -1 +1 @@",
    `-${"x".repeat(1_200)}`,
    `+${"y".repeat(1_200)}`,
    "",
  ].join("\n");
  const workflowRun = (id: number, status: string, name: string | null) => ({
    id,
    status,
    name,
    html_url: `https://${host}/acme/widgets/actions/runs/${id}`,
    pull_requests: [],
  });
  const stacked = (number: number, ref: string, sha: string, state: string) => ({
    number,
    title: `Layer ${number}`,
    draft: number === 8,
    head: { ref, sha },
    state,
    merged_at: null,
  });
  const stack = {
    id: 5,
    number: 1,
    url: `https://api.${host}/repos/acme/widgets/stacks/1`,
    html_url: `https://${host}/acme/widgets/stacks/1`,
    base: { ref: "main" },
    pull_requests: [
      stacked(10, "feature-10", oid("1"), "closed"),
      stacked(8, "typo", oid("e"), "open"),
    ],
  };
  const artifacts = [
    {
      number: 1,
      name: "Plan",
      type: "generic",
      body: "# Plan\n\nDo it.",
      commit_oid: oid("a"),
      updated_at: day(6),
      updated_by_actor: { login: "hubot" },
    },
    {
      number: 2,
      name: "Report",
      type: "embedded_html",
      body: "<h1>Report</h1>",
      commit_oid: null,
      updated_at: day(7),
      updated_by_actor: null,
    },
  ];
  const missing = { status: 404, body: { message: "Not Found" } };

  function write(method: string, path: string) {
    const done = /^\/repos\/[^/]+\/[^/]+\/(.+)$/.exec(path)?.[1] ?? "";
    if (method === "POST" && /^issues\/\d+\/labels$/.test(done)) return { body: [] };
    if (method === "DELETE" && /^issues\/\d+\/labels\/.+$/.test(done)) return { body: [] };
    if (/^pulls\/\d+\/requested_reviewers$/.test(done)) return { status: 201, body: {} };
    if (method === "POST" && /^pulls\/\d+\/reviews$/.test(done)) return { body: { id: 1 } };
    if (method === "POST" && /^actions\/runs\/\d+\/approve$/.test(done)) {
      return { status: 201, body: {} };
    }
    if (method === "PUT" && /^pulls\/\d+\/merge-async$/.test(done)) {
      return { status: 202, body: { status: "pending", details: { uuid: "merge/1" } } };
    }
    return undefined;
  }

  function rest(method: string, url: URL, accept: string) {
    const path = url.pathname.replace(/^\/api\/v3/, "");
    if (method !== "GET") return write(method, path);
    if (path === "/user") {
      return { body: { login: "octocat", id: 42, node_id: "U_1", type: "User" } };
    }
    const match = /^\/repos\/([^/]+\/[^/]+)\/(.+)$/.exec(path);
    if (match === null) return undefined;
    const repo = repositories.get(match[1]!.toLowerCase());
    if (repo === undefined) return missing;
    const rest = match[2]!;
    if (rest.startsWith("pulls/") && rest.includes("/merge-async/")) {
      return { body: { status: "merged", details: {} } };
    }
    if (options.stack !== undefined && /^(stacks(\/2)?)$/.test(rest)) {
      const number = url.searchParams.get("pull_request");
      if (rest === "stacks/2" || number === "11" || number === "12") {
        const layer = (of: number) => {
          const pr = repo.prs.get(of)!;
          return {
            number: of,
            title: `Layer ${of}`,
            draft: pr.isDraft,
            head: { ref: pr.headRefName, sha: pr.headRefOid },
            state: pr.state === "OPEN" ? "open" : "closed",
            merged_at: pr.state === "MERGED" ? day(27) : null,
          };
        };
        const open = {
          id: 6,
          number: 2,
          url: `https://api.${host}/repos/acme/widgets/stacks/2`,
          base: { ref: "main" },
          pull_requests: [layer(11), layer(12)],
        };
        return { body: rest === "stacks" ? [open] : open };
      }
    }
    if (rest === "stacks") {
      const number = url.searchParams.get("pull_request");
      // #9 stands for a repository without stacks.
      if (number === "9") return missing;
      return { body: number === "8" || number === "10" ? [stack] : [] };
    }
    if (rest === "stacks/1") return { body: stack };
    if (rest === "actions/runs") {
      const sha = url.searchParams.get("head_sha");
      const runs =
        url.searchParams.get("status") === "action_required"
          ? sha === oid("e")
            ? [workflowRun(200, "completed", "CI")]
            : []
          : sha === oid("a")
            ? [workflowRun(100, "completed", "CI"), workflowRun(101, "queued", null)]
            : [];
      return { body: { total_count: runs.length, workflow_runs: runs } };
    }
    if (rest.startsWith("compare/")) return { body: { merge_base_commit: { sha: oid("3") } } };
    if (rest.startsWith("contents/")) {
      const file = decodeURIComponent(rest.slice("contents/".length));
      if (file === "src/binary.bin") return { body: "a\0b" };
      if (file === "src/big.ts") return { body: "x".repeat(1_100_000) };
      return { body: `${file} at ${url.searchParams.get("ref")}\n` };
    }
    const commit = /^commits\/([0-9a-f]+)$/.exec(rest);
    if (commit !== null) {
      if (accept.includes("diff")) return { body: diffText };
      return { body: { sha: commit[1], parents: [{ sha: oid("b") }], files: changed.slice(0, 2) } };
    }
    const pull = /^pulls\/(\d+)(?:\/(files|artifacts))?$/.exec(rest);
    if (pull === null) return undefined;
    const pr = repo.prs.get(Number(pull[1]));
    if (pr === undefined) return missing;
    if (pull[2] === "files") return { body: url.searchParams.get("page") === "1" ? changed : [] };
    if (pull[2] === "artifacts") {
      return url.searchParams.get("page") === "1"
        ? { headers: { link: '<https://api.invalid/next>; rel="next"' }, body: artifacts }
        : { body: [] };
    }
    if (accept.includes("diff")) return { body: diffText };
    return {
      body: { number: pr.number, base: { sha: pr.baseRefOid }, head: { sha: pr.headRefOid } },
    };
  }

  /** A pull request just opened on `acme/widgets`, so later reads find it. */
  const open = (number: number, values: { title: string; head: string; draft: boolean }) => {
    pullRequest(widgets, number, { ...values, author: octocat, updated: 9 });
  };

  return { viewer, root, rest, repositories, nodes, known, actors, contexts, open };
}

export type World = ReturnType<typeof createWorld>;
