#!/usr/bin/env node
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- A one-shot CI check; synchronous Node APIs keep it small.
// Fails when a tracked file name or line carries a name of the project Ocean is based on. The one
// exception is that project's licence notice, which the law requires. `--strict`, which CI uses,
// also fails the name as a bare word in prose; without it those lines are only counted.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { carriesUpstreamName, upstreamNamesIn } from "./lib/upstream-names.ts";

const root = NodePath.resolve(import.meta.dirname, "..");
const strict = process.argv.includes("--strict");

/** The bare capitalised word, as in a product name in a sentence. Sticky: matched where found. */
const PROSE = /(?<![A-Za-z0-9_$./\\-])T[3](?![A-Za-z0-9_$/\\])(?!\.[A-Za-z_$])(?!-[A-Za-z])/y;
/** Translated compounds hyphenate the name, as German and Swedish do. */
const COMPOUND_PROSE = /(?<![A-Za-z0-9_$./\\-])T[3](?![A-Za-z0-9_$/\\])(?!\.[A-Za-z_$])/y;

/** The one file allowed to carry the name. */
const NOTICE = /^third-party-licenses\/t[3]-code\.txt$/;
/** Lines that exist only to ship the notice. */
const NOTICE_LINES: ReadonlyArray<readonly [file: string, line: RegExp]> = [
  ["third-party-licenses.config.json", /the source code Ocean is based on/],
  ["third-party-licenses.config.json", /third-party-licenses\/t[3]-code\.txt/],
  ["scripts/build-desktop-artifact.ts", /third-party-licenses\/t[3]-code\.txt/],
];

const files = NodeChildProcess.execFileSync("git", ["ls-files", "-z"], {
  cwd: root,
  encoding: "utf8",
  maxBuffer: 1 << 28,
})
  .split("\0")
  .filter((file) => file !== "" && !NOTICE.test(file));

const failures: Array<string> = [];
const prose: Array<string> = [];

for (const file of files) {
  if (carriesUpstreamName(file)) failures.push(`${file}: file name`);
  let data: Buffer;
  try {
    data = NodeFS.readFileSync(NodePath.join(root, file));
  } catch {
    continue;
  }
  if (data.subarray(0, 8000).includes(0)) continue;
  const lines = data.toString("utf8").split("\n");
  for (const [index, line] of lines.entries()) {
    const positions = upstreamNamesIn(line);
    if (positions.length === 0) continue;
    const prosePattern = file.includes("/i18n/translations/") ? COMPOUND_PROSE : PROSE;
    const onlyProse = positions.every((at) => {
      prosePattern.lastIndex = at;
      return prosePattern.test(line);
    });
    if (NOTICE_LINES.some(([owner, pattern]) => owner === file && pattern.test(line))) continue;
    (onlyProse ? prose : failures).push(`${file}:${index + 1}: ${line.trim().slice(0, 160)}`);
  }
}

if (process.argv.includes("--list-prose")) console.log(prose.join("\n"));
if (prose.length > 0) {
  console.log(
    `${prose.length} lines of visible text still name it (${new Set(prose.map((entry) => entry.split(":")[0])).size} files); run with --list-prose to see them.`,
  );
}
if (strict) failures.push(...prose);
if (failures.length > 0) {
  console.error(failures.join("\n"));
  console.error(`\n${failures.length} names must be removed.`);
  process.exitCode = 1;
} else {
  console.log("No upstream names outside the licence notice.");
}
