#!/usr/bin/env node
// Writes the GraphQL documents the Rust server sends to GitHub and Linear, and
// the shape each answer must have, taken from the definitions the Node server uses.
//
//   node scripts/rust-contracts/export-github-queries.ts
//   then `cargo fmt` and `vp fmt` on what it wrote.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone code generator.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const source = "../../packages/source-control-github/src/server";
const modules = await Promise.all(
  [
    "issues",
    "pullRequestBatches",
    "pullRequestListings",
    "pullRequestMutations",
    "pullRequestReads",
    "pullRequestReviews",
    "sourceControlProvider",
    "stackActions",
  ].map((name) => import(`${source}/${name}.graphql.ts`)),
);
interface Ast {
  readonly _tag: string;
  readonly literal?: unknown;
  readonly indexSignatures?: ReadonlyArray<unknown>;
  readonly annotations?: { readonly expected?: string };
  readonly checks?: ReadonlyArray<{
    readonly annotations?: {
      readonly title?: string;
      readonly message?: string;
      readonly expected?: string;
    };
  }>;
  readonly context?: { readonly isOptional?: boolean };
  readonly propertySignatures?: ReadonlyArray<{ readonly name: string; readonly type: Ast }>;
  readonly types?: ReadonlyArray<Ast>;
  readonly rest?: ReadonlyArray<Ast>;
}
const operations = Object.assign({}, ...modules) as Record<
  string,
  { document?: unknown; result?: { readonly ast: Ast } }
>;

/**
 * A result schema as `answer_shapes.rs` reads it. Unknown enum values pass, as
 * they do in the decoders: GitHub adds them.
 */
function shape(ast: Ast): unknown {
  switch (ast._tag) {
    case "Objects":
      // A record of anything, such as an attachment's metadata.
      if (ast.indexSignatures?.length) return "*";
      return Object.fromEntries(
        ast.propertySignatures!.map(({ name, type }) => [
          type.context?.isOptional === true ? `${name}?` : name,
          shape(type),
        ]),
      );
    case "Arrays":
      return ["a", shape(ast.rest![0]!)];
    case "Union":
      return ["u", ...ast.types!.map(shape)];
    case "Literal":
      return ["l", ast.literal];
    case "Unknown":
    case "Any":
      return "*";
    case "Declaration":
      // `Schema.Json`, the one declared type the queries use.
      if (ast.annotations?.expected === "JSON value") return "*";
      throw new Error(`No shape for a declared ${ast.annotations?.expected}`);
    case "Boolean":
      return "b";
    case "Number":
      // GraphQL's `Int` is checked to be one; a `Float` takes any finite number.
      return ast.checks?.some((check) => check.annotations?.expected?.includes("integer"))
        ? "i"
        : "n";
    case "Null":
      return null;
    case "String": {
      const other = ast.checks?.find((check) => check.annotations?.title === "otherTypename");
      // Its message quotes the type names that have a branch of their own.
      return other === undefined
        ? "s"
        : ["n", ...[...other.annotations!.message!.matchAll(/"([^"]+)"/g)].map((m) => m[1])];
    }
    default:
      throw new Error(`No shape for ${ast._tag}`);
  }
}

const wanted = [
  "IssueViewer",
  "IssueSearch",
  "IssueSearchWithStatus",
  "IssueDetail",
  "IssueDetailWithStatus",
  "IssueLinkMetadata",
  "IssueCollections",
  "IssueComments",
  "IssueNodeId",
  "IssueStatuses",
  "SetIssueStatus",
  "IssueCommentScope",
  "IssueTemplates",
  "IssueCandidates",
  "AddReaction",
  "RemoveReaction",
  "LabelCandidates",
  "PullRequestActivity",
  "PullRequestBaseMergeRules",
  "PullRequestCheckContexts",
  "PullRequestCommitStats",
  "PullRequestConversation",
  "PullRequestCore",
  "PullRequestCoreEnterprise",
  "PullRequestFileStats",
  "PullRequestFilesViewed",
  "PullRequestHeads",
  "PullRequestList",
  "PullRequestMergeability",
  "PullRequestPreview",
  "PullRequestSearch",
  "PullRequestSearchWithStacks",
  "PullRequestSearchMoved",
  "PullRequestStats",
  "PullRequestSummary",
  "PullRequestSummaryWithStacks",
  "PullRequestWatchFingerprint",
  "PullRequestStackMembership",
  "ReactorNames",
  "RepositoryAuthors",
  "RepositoryLabels",
  "RepositoryReferences",
  "ReviewDismissals",
  "ReviewThreadComments",
  "ConversationThreadComments",
  "ReviewThreadPages",
  "ReviewThreads",
  "ReviewerCandidates",
  "RoutingIdentityViewer",
  "ViewerPermissions",
  "PullRequestsByHead",
  "PullRequestByNumber",
  "AddComment",
  "AddReviewThreadReply",
  "ClosePullRequest",
  "ConvertPullRequestToDraft",
  "DeletePullRequestBranch",
  "DequeuePullRequest",
  "DisablePullRequestAutoMerge",
  "DisableStackAutoMerge",
  "EnablePullRequestAutoMerge",
  "EnqueuePullRequest",
  "MarkPullRequestReadyForReview",
  "MergePullRequest",
  "PullRequestActionState",
  "PullRequestActionStateEnterprise",
  "PullRequestBranchAccess",
  "PullRequestBranchToDelete",
  "PullRequestMergeMessage",
  "PullRequestNodeId",
  "PullRequestSourceBranch",
  "PullRequestSubject",
  "ReopenPullRequest",
  "ResolveReviewThread",
  "RevertPullRequest",
  "SetFileViewed",
  "UnresolveReviewThread",
  "UpdateIssueComment",
  "UpdatePullRequest",
  "UpdatePullRequestBranch",
  "UpdateReviewComment",
];

function constants(
  names: ReadonlyArray<string>,
  from: typeof operations,
  visibility = "pub(crate)",
) {
  return names.map((name) => {
    const document = from[name]?.document;
    if (typeof document !== "string") throw new Error(`No GraphQL document named ${name}`);
    const constant = name.replace(/(?<=[a-z])(?=[A-Z])/g, "_").toUpperCase();
    return `${visibility} const ${constant}: (&str, &str) = (\n    "${name}",\n    r#"${document}"#,\n);`;
  });
}
const header = "//! GENERATED by scripts/rust-contracts/export-github-queries.ts. Do not edit.";
const lines = constants(wanted, operations);
NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/github_queries.rs"),
  `${header}\n\n${lines.join("\n")}\n`,
);
const shapes = Object.fromEntries(
  wanted.map((name) => [name, shape(operations[name]!.result!.ast)]),
);
// Listings are read leniently: one bad row is left out, not the whole page.
const lenient = (await import(`${source}/gitHubPullRequestJson.ts`)) as typeof operations;
for (const name of [
  "PullRequestSearch",
  "PullRequestSearchWithStacks",
  "PullRequestSearchMoved",
  "PullRequestList",
]) {
  shapes[name] = shape(lenient[`Lenient${name}`]!.result!.ast);
}
const rows = ["u", ["a", "*"], null];
shapes.PullRequestsByHead = { repository: ["u", { pullRequests: { nodes: rows } }, null] };
shapes.PullRequestByNumber = { repository: ["u", { pullRequest: "*" }, null] };
const listings = (await import(`${source}/pullRequestListings.graphql.ts`)) as Record<
  string,
  { readonly ast: Ast }
>;
for (const name of ["PullRequestRow", "PullRequestRowDotCom", "PullRequestRowChecks"]) {
  shapes[name] = shape(listings[name]!.ast);
}
// The one REST answer checked this way, as `RawWorkflowRunsSchema` declares it.
// `j` is any safe integer: run ids are past 32 bits.
const text = ["u", "s", null];
shapes.WorkflowRuns = {
  workflow_runs: [
    "a",
    {
      id: "j",
      "pull_requests?": ["a", { number: "j" }],
      "name?": text,
      "html_url?": text,
      "status?": text,
    },
  ],
};
const linear =
  (await import("../../packages/issue-tracker-linear/src/server/LinearApi.graphql.ts")) as typeof operations;
const sent = [
  "OceanViewer",
  "OceanIssues",
  "OceanIssue",
  "OceanComments",
  "OceanTeam",
  "OceanIssueCreate",
  "OceanIssueUpdate",
  "OceanCommentCreate",
  "OceanReactionCreate",
  "OceanReactionDelete",
  "OceanIssueReactions",
  "OceanCommentReactions",
];
NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/linear_queries.rs"),
  `${header}\n\n${constants(sent, linear).join("\n")}\n`,
);
for (const name of sent) shapes[name] = shape(linear[name]!.result!.ast);
NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/answer_shapes.json"),
  `${JSON.stringify(shapes)}\n`,
);
