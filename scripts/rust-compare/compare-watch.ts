#!/usr/bin/env node
// Compares what a watch makes of a read of its pull request, and the messages
// it wakes a thread with: Node's `pullRequestWatch.ts` against the Rust server's.
//   node scripts/rust-compare/compare-watch.ts --probe <watch_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";

import type { PullRequestComment } from "@ocean/contracts";

import {
  combinePullRequestWatchWakes,
  evaluatePullRequestWatch,
  pullRequestWatchEndMessage,
  pullRequestWatchMessage,
} from "../../apps/server/src/orchestration-v2/pullRequestWatch.ts";
import { canonical } from "./steps.ts";

let state = 0x1b873593;
const next = (below: number) => {
  state ^= state << 13;
  state ^= state >>> 17;
  state ^= state << 5;
  return (state >>> 0) % below;
};
const pick = <T>(items: ReadonlyArray<T>) => items[next(items.length)]!;
const some = <T>(items: ReadonlyArray<T>, most: number) =>
  Array.from({ length: next(most + 1) }, () => pick(items));
const maybe = <T>(value: T) => (next(3) === 0 ? {} : value);

const BASE = Date.parse("2026-06-01T12:00:00.000Z");
const at = () => new Date(BASE + (next(9) - 4) * pick([1_000, 60_000, 400_000])).toISOString();

const NAMES = ["build", "test", "lint", "docs", "e2e", "a (linux)", ""];
const RUN = "https://github.com/o/r/actions/runs/11";
const URLS = [
  null,
  `${RUN}/job/1`,
  RUN,
  "https://github.com/o/r/actions/runs/12/job/9",
  "https://ci.example/1",
  "",
];
const STATUSES = [
  "success",
  "success",
  "failure",
  "cancelled",
  "pending",
  "action-required",
  "skipped",
  "neutral",
];

/** Pieces of the Markdown comments are made of. */
const PIECES = [
  "Looks good.",
  " ",
  "\n",
  "\n\n",
  "\r\n",
  "`<b>`",
  "``a ` b``",
  "`unclosed <i>",
  "```\n<div>kept</div>\n```",
  "~~~ts\nconst a: Array<code> = [];\n~~~",
  "    <p>indented</p>",
  "\t<p>tabbed</p>",
  "Vec<code> and </code>",
  "<details><summary>More</summary>",
  "</details>",
  "<a href=\"x>y\" title='<'>link</a>",
  "<br/>",
  "<hr />",
  "<h3>Title</h3>",
  "<h7>not a tag</h7>",
  "<B>UPPER</B>",
  "Promise<T>",
  "a < b > c",
  "<!-- hidden <b> -->",
  "<!-- unclosed",
  "<img src=x",
  "👩‍👩‍👧‍👦",
  "🇺🇳",
  "e\u0301",
  "က\u102b",
  "\u00a0\u2028\ufeff",
  "word ".repeat(12),
  "x".repeat(60),
  "é".repeat(70),
  "😀".repeat(40),
];

const CODEX = [
  '{"code_review":{"status":"running","has_any_findings":null,"has_unresolved_findings":false}}',
  '{"code_review":{"status":"running","has_any_findings":true,"has_unresolved_findings":false}}',
  '{"code_review":{"status":"running","has_any_findings":false}}',
  '{"code_review":{"status":"running","has_any_findings":null,"has_unresolved_findings":null},"security_review":null}',
  '{"code_review":{"status":"running","has_any_findings":null,"has_unresolved_findings":null},"security_review":{"commit_sha":null,"status":null,"has_any_findings":null,"has_unresolved_findings":null}}',
  '{"code_review":{"status":"running","has_any_findings":null,"has_unresolved_findings":null},"security_review":{"status":"done"}}',
  "not json",
];

function body(): string {
  switch (next(10)) {
    case 0:
      return `<!-- codex-pull-request-review-summary -->${pick(["\n", " ", ""])}<!-- codex-review-state:v1 ${pick(CODEX)} -->\n<details><summary><strong>Codex Review Summary</strong>: ${pick(["🔄 Running", "Done"])}</summary>`;
    case 1:
      return `<!-- This is an auto-generated reply by CodeRabbit -->\n<details>\n<summary>${pick(["✅ Actions performed", "Action performed", "a Actions performed"])}</summary>\n\n${pick(["", "<dl><dd><br> "])}${pick(["Full review triggered.", "Review triggered.", "Review skipped."])}`;
    default:
      return some(PIECES, 9).join(pick(["", " ", "\n"]));
  }
}

const LOGINS = [
  "me",
  "Me",
  "bob",
  "coderabbitai[bot]",
  "CodeRabbitAI",
  "chatgpt-codex-connector[bot]",
];
let remarkCount = 0;
function remark(): PullRequestComment {
  remarkCount++;
  return {
    id: pick(["r1", "r2", `r${remarkCount}`]),
    kind: pick(["issue-comment", "review-comment", "review"]),
    author: next(8) === 0 ? null : { login: pick(LOGINS), avatarUrl: null },
    body: body(),
    createdAt: at(),
    ...maybe({ editedAt: at() }),
    path: pick([null, "src/a.ts"]),
    reviewState: pick([null, "approved", "changes-requested"]),
    url: pick([null, "", "https://github.com/o/r/pull/1#x"]),
  } as unknown as PullRequestComment;
}

const check = () => ({
  name: pick(NAMES),
  status: pick(STATUSES),
  url: pick(URLS),
  ...maybe({ required: next(3) === 0 }),
  ...(next(12) === 0 ? { placeholder: true } : {}),
});

function made() {
  const watch = {
    startedAt: at(),
    headSha: pick([null, "aaaaaaaaaa", "bbbbbbbbbb"]),
    failedChecks: some(NAMES, 2),
    passed: next(2) === 0,
    passedChecks: some(NAMES, 3),
    ...maybe({ owedChecks: some(NAMES, 2) }),
    ...maybe({ awaitingApproval: some([RUN, "docs", "e2e"], 2) }),
    ...maybe({ approvalAnnounced: next(2) === 0 }),
    remarksThrough: at(),
    remarkIds: some(["r1", "r2"], 2),
    conflicting: next(3) === 0,
    ...maybe({ rebaseRequired: next(2) === 0 }),
    ...maybe({ mergeQueueRemovalId: pick([null, "q1", "q2"]) }),
    wakes: pick([0, 0, 1, 8, 9, 10]),
    ...(next(4) === 0 ? { awaitingBaseline: pick(["all", "checks"]) } : {}),
    ...maybe({
      checksAwaitedSince: pick([null, at(), new Date(BASE - 16 * 60_000).toISOString()]),
    }),
    ...maybe({ checksPending: next(2) === 0 }),
    ...maybe({ until: pick(["merged", "green"]) }),
  };
  const detail = {
    capabilities: next(2) === 0 ? { checksAlwaysReport: next(2) === 0 } : {},
    ...maybe({ headSha: pick(["aaaaaaaaaa", "bbbbbbbbbb"]) }),
    checks: next(4) === 0 ? [] : Array.from({ length: next(6) + 1 }, check),
    mergeability: pick(["mergeable", "conflicting", "unknown"]),
    ...maybe({ viewer: "me" }),
    author: next(8) === 0 ? null : { login: pick(["me", "bob"]) },
    ...maybe({ rebaseRequired: next(2) === 0 }),
    ...(next(3) === 0
      ? {
          mergeQueueRemoval: {
            id: pick(["q1", "q2"]),
            reason: pick([null, "merged", "failed_checks"]),
            removedAt: at(),
          },
        }
      : {}),
  };
  return {
    watch,
    detail,
    remarks: next(4) === 0 ? null : Array.from({ length: next(next(6) === 0 ? 14 : 4) }, remark),
    now: BASE + pick([0, 1, 60_000, 16 * 60_000]),
    number: 1 + next(999),
    url: "https://github.com/o/r/pull/1",
    baseBranch: pick(["main", "release/1"]),
    ended: {
      state: pick(["merged", "closed"]),
      baseBranch: "main",
      ...maybe({ mergeCommitSha: pick(["0123456789abcdef", "", null]) }),
      ...maybe({ mergedBy: pick([{ login: "bob" }, null]) }),
    },
    bodies: Array.from({ length: 6 }, remark),
  };
}

const shown = (wake: { text: string; notification: unknown }) => ({
  text: wake.text,
  notification: wake.notification,
});

function answer(given: ReturnType<typeof made>) {
  const report = evaluatePullRequestWatch(
    given.watch as never,
    given.detail as never,
    given.remarks,
    given.now,
  );
  const about = { number: given.number, url: given.url, baseBranch: given.baseBranch };
  const news = pullRequestWatchMessage({ ...about, headSha: report.next.headSha, report });
  const ended = pullRequestWatchEndMessage({ ...about, detail: given.ended as never });
  return {
    kinds: report.changes.map((change) => change.kind),
    next: report.next,
    exhausted: report.exhausted,
    news: shown(news),
    ended: shown(ended),
    combined: shown(combinePullRequestWatchWakes([news, ended])),
    quoted: given.bodies.map(
      (one) =>
        pullRequestWatchMessage({
          ...about,
          headSha: null,
          report: {
            changes: [{ kind: "remarks", remarks: [one] }],
            next: report.next,
            exhausted: false,
          },
        }).text,
    ),
  };
}

const args = process.argv.slice(2);
const probe = args[args.indexOf("--probe") + 1];
if (!args.includes("--probe") || !probe) throw new Error("Pass --probe <watch_probe.exe>");

const input = Array.from({ length: 20_000 }, made);
const rust = JSON.parse(
  NodeChildProcess.execFileSync(probe, [], {
    input: JSON.stringify(input),
    encoding: "utf8",
    maxBuffer: 1024 * 1024 * 1024,
  }),
) as Array<Record<string, unknown>>;

let failed = 0;
let printed = 0;
const kinds = new Set<string>();
let exhausted = 0;
for (const [index, given] of input.entries()) {
  // The server is handed the same JSON.
  const node = answer(JSON.parse(JSON.stringify(given)) as ReturnType<typeof made>);
  for (const kind of node.kinds) kinds.add(kind);
  if (node.exhausted) exhausted++;
  const wrong = Object.entries(node).filter(
    ([key, value]) => canonical(value) !== canonical(rust[index]![key]),
  );
  if (wrong.length === 0) continue;
  failed++;
  if (printed++ < 3) {
    console.log(
      `FAIL case ${index}:\n  ${wrong
        .map(([key, value]) => {
          const ours = canonical(rust[index]![key]);
          const theirs = canonical(value);
          let from = 0;
          while (from < ours.length && ours[from] === theirs[from]) from++;
          from = Math.max(0, from - 80);
          return `${key}: node=…${theirs.slice(from, from + 200)}\n  rust=…${ours.slice(from, from + 200)}`;
        })
        .join("\n  ")}`,
    );
  }
}
console.log(
  `Watch comparison: ${input.length - failed} passed, ${failed} failed (${kinds.size} kinds of news, ${exhausted} watches given up).`,
);
if (failed > 0) process.exitCode = 1;
