// Runs each package's tests on Windows and fails only on test files that are not
// listed in windows-known-failures.txt. WINDOWS_TEST_PACKAGE runs one package, or
// everything without a job of its own when empty; WINDOWS_TEST_SHARD is "1/4".
const { execSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const PARENTS = ["apps", "packages"];
const SINGLES = ["scripts", "evals", "oxlint-plugin-ocean"];
const OWN_JOB = ["apps/server", "apps/web"];
const onlyPackage = process.env.WINDOWS_TEST_PACKAGE ?? "";
const shard = process.env.WINDOWS_TEST_SHARD ?? "";
if (shard && !/^\d+\/\d+$/.test(shard)) throw new Error(`Invalid shard: ${shard}`);

const root = process.cwd();
const relative = (file) => path.relative(root, file).split(path.sep).join("/");

function packageDirs() {
  const dirs = PARENTS.filter((parent) => fs.existsSync(parent)).flatMap((parent) =>
    fs.readdirSync(parent).map((name) => `${parent}/${name}`),
  );
  return [...dirs, ...SINGLES]
    .filter((dir) => (onlyPackage ? dir === onlyPackage : !OWN_JOB.includes(dir)))
    .sort();
}

const listPath = path.join(__dirname, "windows-known-failures.txt");
const known = new Set(
  fs
    .readFileSync(listPath, "utf8")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("#")),
);

const reports = fs.mkdtempSync(path.join(os.tmpdir(), "windows-tests-"));
const results = new Map();
const broken = [];

/** Runs a package's tests and returns its report, or undefined when it wrote none. */
function runTests(dir, args, reportName) {
  const { test } = JSON.parse(fs.readFileSync(`${dir}/package.json`, "utf8")).scripts;
  const report = path.join(reports, `${reportName}.json`);
  let exitedCleanly = true;
  try {
    execSync(`${test} ${args} --reporter=default --reporter=json --outputFile.json="${report}"`, {
      cwd: dir,
      stdio: "inherit",
    });
  } catch {
    exitedCleanly = false;
  }
  try {
    return { exitedCleanly, files: JSON.parse(fs.readFileSync(report, "utf8")).testResults };
  } catch {
    return undefined;
  }
}

for (const [index, dir] of packageDirs().entries()) {
  const manifest = `${dir}/package.json`;
  if (!fs.existsSync(manifest)) continue;
  const script = JSON.parse(fs.readFileSync(manifest, "utf8")).scripts?.test;
  if (!script) continue;
  console.log(`\n=== ${dir}`);
  const run = runTests(dir, shard ? `--shard ${shard}` : "", index);
  if (!run) {
    broken.push(`${dir}: no test report`);
    continue;
  }
  const { exitedCleanly, files } = run;
  for (const file of files) results.set(relative(file.name), file.status);
  if (!exitedCleanly && !files.some((file) => file.status === "failed")) {
    broken.push(`${dir}: the run failed without a failing test file`);
  }
}

const failed = [...results].filter(([, status]) => status === "failed").map(([file]) => file);
const newlyFailing = failed.filter((file) => !known.has(file)).sort();

// Hosted Windows runners are slow enough that a timing-dependent test fails now and then, so a
// new failure counts only when the file fails again on its own. Many at once are a real break.
const MAX_RETRIED_FILES = 6;
const unstable = [];
if (newlyFailing.length <= MAX_RETRIED_FILES) {
  for (const [index, file] of newlyFailing.entries()) {
    const dir = packageDirs().find((candidate) => file.startsWith(`${candidate}/`));
    console.log(`\n=== retrying ${file}`);
    const run = runTests(dir, `"${file.slice(dir.length + 1)}"`, `retry-${index}`);
    const again = run?.files.find((result) => relative(result.name) === file);
    if (again && again.status !== "failed") unstable.push(file);
  }
}
const unexpected = newlyFailing.filter((file) => !unstable.includes(file));
const fixed = [...known].filter((file) => results.has(file) && results.get(file) !== "failed");
// Another job may have run the file, unless this one ran the whole package it is in.
const missing = [...known].filter(
  (file) => !shard && !results.has(file) && packageDirs().some((dir) => file.startsWith(`${dir}/`)),
);

const summary = [
  `Windows tests: ${results.size} files, ${failed.length} failed, ${unexpected.length} unexpected.`,
];
const section = (title, lines) => {
  if (lines.length) summary.push("", title, "```", ...lines, "```");
};
section("Failing and not on the list:", unexpected);
section("Failed once, then passed alone (unstable):", unstable);
section("Packages that could not be checked:", broken);
section("Listed but now passing (remove from the list):", fixed);
section("Listed but not run (remove from the list):", missing);
console.log(`\n${summary.join("\n")}`);
if (process.env.GITHUB_STEP_SUMMARY) {
  fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${summary.join("\n")}\n`);
}
for (const file of [...fixed, ...missing]) {
  console.log(`::warning::${file} is on the Windows known-failure list but did not fail.`);
}

for (const file of unstable) console.log(`::warning::${file} failed once, then passed alone.`);

if (results.size === 0) console.log("::error::No test files ran.");
process.exit(unexpected.length || broken.length || results.size === 0 ? 1 : 0);
