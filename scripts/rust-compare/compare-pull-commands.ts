#!/usr/bin/env node
// Compares what a shell command did to pull requests, how a failing check's
// log is found and cut, and where review comments sit in a diff: Node's reading
// (`PullRequestSyncReactor.ts`, `PullRequestProvider.ts`) against the Rust server's, over generated
// scripts with quotes, heredocs, wrappers and the output they printed. Only
// GitHub's commands: the Rust server reads no other host.
//   node scripts/rust-compare/compare-pull-commands.ts --probe <commands_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";

import { changeRequestsCreatedBy } from "../../apps/server/src/orchestration-v2/PullRequestSyncReactor.ts";
import {
  gitHubActionsJobId,
  tailLogLines,
} from "../../packages/source-control-core/src/server/PullRequestProvider.ts";
import { reviewPositionsInPatch } from "../../apps/server/src/pullRequest/pullRequestReviewPosition.ts";
import { isChangeRequestCloseCommand } from "../../apps/server/src/sourceControl/sourceControlDefinitions.ts";
import { canonical } from "./steps.ts";

let state = 0x6a09e667;
const next = (below: number) => {
  state ^= state << 13;
  state ^= state >>> 17;
  state ^= state << 5;
  return (state >>> 0) % below;
};
const pick = <T>(items: ReadonlyArray<T>) => items[next(items.length)]!;
const some = <T>(items: ReadonlyArray<T>, least: number, most: number) =>
  Array.from({ length: least + next(most - least + 1) }, () => pick(items));

const URLS = [
  "https://github.com/o/r/pull/12",
  "https://github.com/O/R/pull/13",
  "https://github.com/o/r/pull/12/files",
  "http://ghe.example.com:8080/a/b.git/pull/1?x=1",
  "https://github.com/o/r/issues/12",
  "https://github.com/o/r/pull/abc",
  "https://github.com/pull/12",
];

const PIECES = [
  "gh pr create --fill",
  "gh pr new -t 'x y'",
  'gh pr create --body "see gh pr create"',
  "gh pr create#x",
  "GH_TOKEN=x timeout 60 gh pr create",
  "env nohup gh pr create",
  "if true; then gh pr create; fi",
  "{ gh pr create; }",
  "echo gh pr create",
  "echo 'gh pr create'",
  'echo "gh pr create"',
  "# gh pr create",
  "gh pr view 12",
  "gh pr view #13",
  "gh pr view https://github.com/o/r/pull/13",
  "printf 'https://github.com/o/r/pull/12'",
  "gh pr list",
  "gh pr status",
  "gh api repos/o/r/pulls",
  "gh search prs x",
  "gh pr merge 12 --squash",
  "gh pr close 12",
  "gh stack merge",
  "gh stack push",
  "git push -u origin x",
  "git -C repo push",
  "git commit -m 'gh pr create'",
  "cat <<'EOF'\nhttps://github.com/o/r/pull/12\ngh pr create\nEOF",
  'gh pr create --body "$(cat <<EOF\nFixes #12 and "more"\nEOF\n)"',
  "cat <<-X | gh pr create -F -\n  body 13\n  X",
  "cat <<<'gh pr create'",
  'echo \\"; gh pr create',
  "echo $'a\\'b' && gh pr create",
  "echo 'unclosed; gh pr create",
  "true",
  "cd dir",
];

const SEPARATORS = [" && ", "; ", " || ", " | ", "\n", " & "];

function script(): string {
  const parts = some(PIECES, 1, 4);
  return parts.reduce(
    (all, part, index) => (index === 0 ? part : all + pick(SEPARATORS) + part),
    "",
  );
}

const quoted = (text: string) => `'${text.replaceAll("'", `'\\''`)}'`;
const doubled = (text: string) => `"${text.replace(/["\\$`]/g, "\\$&")}"`;

function input(): string {
  const inner = script();
  switch (next(8)) {
    case 0:
      return `/bin/zsh -lc ${quoted(inner)}`;
    case 1:
      return `bash -c ${doubled(inner)}`;
    case 2:
      return `sh -lc ${quoted(inner)} > log`;
    case 3:
      return `pwsh -NoProfile -Command ${doubled(inner)}`;
    case 4:
      return `"C:\\Program Files\\PowerShell\\7\\pwsh.exe" -c '${inner.replaceAll("'", "''")}'`;
    default:
      return inner;
  }
}

function output(): string {
  return some(
    [...URLS, "Creating pull request", "", "  ", "see https://github.com/o/r/pull/12 now"],
    0,
    4,
  )
    .map((line) => (next(6) === 0 ? `  ${line}  ` : line))
    .join(pick(["\n", "\n", "\r\n"]));
}

const CHECKS = [
  "https://github.com/o/r/actions/runs/5/job/42",
  "https://github.com/o/r/actions/runs/5/jobs/42?pr=1",
  "https://github.com/o/r/actions/runs/5/job/42#step:1:2",
  "https://github.com/o/r/actions/runs/5/job/42x",
  "https://github.com/o/r/actions/runs/x/job/42",
  "https://github.com/o/r/runs/77",
  "https://github.com/o/r/runs/77/",
  "http://github.com/o/r/runs/77",
  "https://github.com/o/runs/77",
  "https://github.com/o/r/actions/runs/5",
  "https://ci.invalid/build",
  "",
];

/** A log whose lines and length fall on either side of the cut. */
function log(): string {
  const line = () =>
    pick(["", "a", "error: x", "\u{1F600}", "é", "\r"]) +
    pick(["", "y".repeat(next(40)), "z".repeat(next(9_000)), "w".repeat(31_990 + next(20))]);
  return Array.from({ length: next(6) }, line).join("\n") + pick(["", "\n", "\n\n"]);
}

const PATHS = ["a.ts", "src/b c.ts", "old.ts", "sp\u00e9.ts"];

const header = (side: string, path: string) =>
  path === "sp\u00e9.ts"
    ? `"${side}/sp\\303\\251.ts"`
    : `${side}/${path}${path.includes(" ") ? "\t" : ""}`;

/** A patch of a few files: renames, added and removed files, and source lines that look like headers. */
function patch(): string {
  const lines = () =>
    Array.from({ length: next(8) }, () =>
      pick(["+x", "-y", " z", "+++ b/a.ts", "--- a/a.ts", " @@", "", "\\ No newline", "+\r"]),
    );
  const files = Array.from({ length: next(4) }, () => {
    const from = pick(PATHS);
    const to = next(3) === 0 ? pick(PATHS) : from;
    const old = next(6) === 0 ? "/dev/null" : header("a", from);
    const new_ = next(6) === 0 ? "/dev/null" : header("b", to);
    const hunks = Array.from({ length: next(3) }, () => [
      pick([
        `@@ -${1 + next(9)},${next(5)} +${1 + next(9)},${next(5)} @@ fn x() {`,
        `@@ -${1 + next(9)} +${1 + next(9)} @@`,
        "@@ broken @@",
      ]),
      ...lines(),
    ]).flat();
    return [`diff --git a/${from} b/${to}`, `--- ${old}`, `+++ ${new_}`, ...hunks];
  });
  return files.flat().join(pick(["\n", "\n", "\r\n"])) + pick(["", "\n"]);
}

const comments = () =>
  Array.from({ length: next(4) }, (_, index) => ({
    path: pick(PATHS),
    line: 1 + next(12),
    ...(next(3) === 0 ? { startLine: 1 + next(12) } : {}),
    ...(next(2) === 0 ? { side: pick(["new", "old"] as const) } : {}),
    body: `c${index}`,
  }));

/** Node's tool, for one page of the diff. */
function placed(patchText: string, asked: ReturnType<typeof comments>) {
  const locate = reviewPositionsInPatch(patchText, asked);
  const shown: boolean[] = [];
  const drafts = asked.map((comment) => {
    const side = comment.side ?? "new";
    const end = locate(comment.path, comment.line, side);
    const start =
      comment.startLine === undefined ? undefined : locate(comment.path, comment.startLine, side);
    shown.push(end !== null);
    if (end === null || start === null) return null;
    return {
      path: comment.path,
      ...(end.oldPath === undefined ? {} : { oldPath: end.oldPath }),
      position: end.position,
      ...(start === undefined ? {} : { startPosition: start.position }),
      body: comment.body,
    };
  });
  return { placed: drafts, shown };
}

const args = process.argv.slice(2);
const probe = args[args.indexOf("--probe") + 1];
if (!args.includes("--probe") || !probe) throw new Error("Pass --probe <commands_probe.exe>");

const cases = Array.from({ length: 20_000 }, (_, index) => ({
  input: input(),
  output: output(),
  check: pick(CHECKS),
  // Long logs are slow to send, so only some cases carry one.
  log: index % 10 === 0 ? log() : "one\ntwo\nthree\n",
  lines: 1 + next(7),
  patch: patch(),
  comments: comments(),
}));
const rust = JSON.parse(
  NodeChildProcess.execFileSync(probe, [], {
    input: JSON.stringify(cases),
    encoding: "utf8",
    maxBuffer: 256 * 1024 * 1024,
  }),
) as Array<unknown>;

let failed = 0;
let created = 0;
let closes = 0;
let anchored = 0;
for (const [index, given] of cases.entries()) {
  const node = {
    ...placed(given.patch, given.comments),
    created: changeRequestsCreatedBy(given.input, given.output),
    closes: isChangeRequestCloseCommand(given.input),
    job: gitHubActionsJobId(given.check),
    tail: tailLogLines(given.log, given.lines),
  };
  if (node.created.length > 0) created++;
  if (node.closes) closes++;
  anchored += node.placed.filter((draft) => draft !== null).length;
  if (canonical(node) === canonical(rust[index])) continue;
  if (failed++ < 5) {
    console.log(
      `FAIL ${JSON.stringify(given)}\n  node=${canonical(node)}\n  rust=${canonical(rust[index])}`,
    );
  }
}
console.log(
  `Pull request command, check log and review placement comparison: ${cases.length - failed} passed, ${failed} failed (${created} opened one, ${closes} merged or closed, ${anchored} comments placed).`,
);
if (failed > 0) process.exitCode = 1;
