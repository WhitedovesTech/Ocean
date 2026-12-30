#!/usr/bin/env node
// Reads the newest Rust Compare workflow run for a branch from GitHub's public
// REST API without a token, prints the script table and failed script names,
// and respects the public rate limit.
//
//   node scripts/rust-compare/ci-status.ts <branch>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch, effecttsgo/global-date -- Standalone CLI status helper.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const WORKFLOW_FILE = "rust-compare.yml";
const REPO_ROOT = NodePath.resolve(import.meta.dirname, "..", "..");
const LOW_RATE_LIMIT = 5;

function parseRepoSlug(url: string): string | undefined {
  const match = url.trim().match(/github\.com[:/]([^/\s]+\/[^/\s.]+?)(?:\.git)?\/?$/i);
  return match?.[1];
}

function resolveRepository(): string {
  const serverPkg = NodePath.join(REPO_ROOT, "apps", "server", "package.json");
  if (NodeFS.existsSync(serverPkg)) {
    const pkg = JSON.parse(NodeFS.readFileSync(serverPkg, "utf8")) as {
      repository?: string | { url?: string };
    };
    const raw = typeof pkg.repository === "string" ? pkg.repository : pkg.repository?.url;
    const slug = raw ? parseRepoSlug(raw) : undefined;
    if (slug) return slug;
  }
  const remote = NodeChildProcess.spawnSync("git", ["remote", "get-url", "origin"], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  const slug = remote.status === 0 ? parseRepoSlug(remote.stdout) : undefined;
  if (slug) return slug;
  throw new Error("Could not determine GitHub repository from package.json or git remote origin.");
}

type RateLimit = { remaining: number | null; resetAt: number | null };
const rateLimit: RateLimit = { remaining: null, resetAt: null };

function updateRateLimit(headers: Headers): void {
  const remaining = headers.get("x-ratelimit-remaining");
  const reset = headers.get("x-ratelimit-reset");
  if (remaining !== null) rateLimit.remaining = Number(remaining);
  if (reset !== null) rateLimit.resetAt = Number(reset) * 1000;
}

function formatReset(resetAt: number | null): string {
  if (resetAt === null) return "unknown time";
  const minutes = Math.max(0, Math.ceil((resetAt - Date.now()) / 60_000));
  return `${new Date(resetAt).toISOString()} (in ~${minutes}m)`;
}

async function githubGet<T>(path: string): Promise<T> {
  const response = await fetch(`https://api.github.com${path}`, {
    headers: {
      Accept: "application/vnd.github+json",
      "User-Agent": "ocean-rust-compare-ci-status",
    },
  });
  updateRateLimit(response.headers);
  if ((response.status === 403 || response.status === 429) && rateLimit.remaining === 0) {
    throw new Error(
      `GitHub public API rate limit reached. Resets at ${formatReset(rateLimit.resetAt)}.`,
    );
  }
  if (response.status === 429) {
    const retryAfter = response.headers.get("retry-after");
    throw new Error(
      `GitHub public API rate limit reached${retryAfter ? ` (retry after ${retryAfter}s)` : ""}.`,
    );
  }
  if (!response.ok) {
    throw new Error(`GitHub API ${response.status} for ${path}`);
  }
  return (await response.json()) as T;
}

function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "-";
  const seconds = Math.round(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

type WorkflowRun = {
  id: number;
  run_number: number;
  status: string;
  conclusion: string | null;
  head_sha: string;
  html_url: string;
  created_at: string;
  updated_at: string;
};

type Job = {
  id: number;
  name: string;
  status: string;
  conclusion: string | null;
  started_at: string | null;
  completed_at: string | null;
};

type Annotation = {
  title: string | null;
  message: string;
  annotation_level: string;
};

type CompactRow = [
  script: string,
  statusCode: string,
  passed: number,
  failed: number,
  known: number,
  durationMs: number,
  reason: string,
  retried?: number,
  firstDurationMs?: number,
];

const STATUS_NAMES: Record<string, string> = {
  p: "passed",
  f: "failed",
  u: "unstable",
  s: "skipped",
  n: "not_run",
};

function readFromGit(branchArg: string): void {
  const name = branchArg.startsWith("ci/rust-") ? branchArg.slice("ci/rust-".length) : branchArg;
  if (!/^[A-Za-z0-9._-]+$/.test(name)) {
    console.error(`Invalid branch name '${branchArg}' (expected ci/rust-<name>).`);
    process.exitCode = 1;
    return;
  }
  const sourceBranch = `ci/rust-${name}`;
  const resultsBranch = `ci-results/${name}`;
  const remote = NodeChildProcess.spawnSync(
    "git",
    ["ls-remote", "origin", `refs/heads/${sourceBranch}`, `refs/heads/${resultsBranch}`],
    { cwd: REPO_ROOT, encoding: "utf8" },
  );
  if (remote.status !== 0) {
    console.error(`git ls-remote failed: ${(remote.stderr || remote.stdout).trim()}`);
    process.exitCode = 1;
    return;
  }
  const refs = new Map<string, string>();
  for (const line of remote.stdout.split(/\r?\n/)) {
    const [sha, ref] = line.trim().split(/\s+/);
    if (sha && ref) refs.set(ref, sha);
  }
  const liveSourceSha = refs.get(`refs/heads/${sourceBranch}`);
  const resultsSha = refs.get(`refs/heads/${resultsBranch}`);
  if (!resultsSha) {
    console.log(
      `No ${resultsBranch} branch published yet${liveSourceSha ? `; run for ${sourceBranch} (${liveSourceSha.slice(0, 10)}) may still be going.` : "."}`,
    );
    return;
  }
  const fetched = NodeChildProcess.spawnSync(
    "git",
    ["fetch", "--no-tags", "--depth=1", "origin", resultsBranch],
    { cwd: REPO_ROOT, encoding: "utf8" },
  );
  if (fetched.status !== 0) {
    console.error(`git fetch failed: ${(fetched.stderr || fetched.stdout).trim()}`);
    process.exitCode = 1;
    return;
  }
  const metaOut = NodeChildProcess.spawnSync("git", ["show", "FETCH_HEAD:meta.json"], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  const summaryOut = NodeChildProcess.spawnSync("git", ["show", "FETCH_HEAD:summary.md"], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  if (summaryOut.status !== 0) {
    console.error(`Could not read summary.md from ${resultsBranch}.`);
    process.exitCode = 1;
    return;
  }
  let meta:
    | {
        sourceCommit?: string;
        branch?: string;
        runId?: string;
        runNumber?: string;
        url?: string;
        shortRun?: boolean;
        status?: string;
        finishedAt?: string;
      }
    | undefined;
  if (metaOut.status === 0) {
    try {
      meta = JSON.parse(metaOut.stdout) as typeof meta;
    } catch {
      // Ignore malformed metadata and still print summary.md.
    }
  }
  const resultCommit = meta?.sourceCommit ?? "";
  console.log(`Results branch: ${resultsBranch} (${resultsSha.slice(0, 10)})`);
  console.log(
    `Source branch:  ${sourceBranch}${liveSourceSha ? ` (${liveSourceSha.slice(0, 10)})` : " (missing)"}`,
  );
  if (meta) {
    console.log(
      `Results commit: ${resultCommit.slice(0, 10) || "unknown"} | status=${meta.status ?? "unknown"} | finished=${meta.finishedAt ?? "unknown"}`,
    );
    if (meta.runNumber || meta.url) {
      console.log(
        `Run:            #${meta.runNumber ?? "?"} (${meta.runId ?? "?"}) ${meta.url ?? ""}`,
      );
    }
  }
  if (liveSourceSha && resultCommit && liveSourceSha !== resultCommit) {
    console.log(
      `\nNOTE: a newer commit (${liveSourceSha.slice(0, 10)}) is on ${sourceBranch}; its run may still be going.`,
    );
  } else if (!liveSourceSha) {
    console.log(`\nNOTE: ${sourceBranch} does not exist on origin.`);
  }
  console.log(`\n${summaryOut.stdout.trimEnd()}`);
  if (meta?.status === "failed") process.exitCode = 1;
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  if (args[0] === "--git") {
    const target = args[1];
    if (!target || target.startsWith("-")) {
      console.error("Usage: node scripts/rust-compare/ci-status.ts --git ci/rust-<name>");
      process.exitCode = 1;
      return;
    }
    readFromGit(target);
    return;
  }
  const branch = args[0];
  if (!branch || branch.startsWith("-")) {
    console.error("Usage: node scripts/rust-compare/ci-status.ts [--git] <branch>");
    process.exitCode = 1;
    return;
  }

  const repo = resolveRepository();
  let runsResponse: { workflow_runs: WorkflowRun[] };
  try {
    runsResponse = await githubGet<{ workflow_runs: WorkflowRun[] }>(
      `/repos/${repo}/actions/workflows/${WORKFLOW_FILE}/runs?branch=${encodeURIComponent(branch)}&per_page=1`,
    );
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("GitHub API 404 ")) {
      console.log(`No ${WORKFLOW_FILE} workflow found yet on ${repo} (branch '${branch}').`);
      if (rateLimit.remaining !== null) {
        console.log(
          `GitHub public API rate limit remaining: ${rateLimit.remaining} (resets ${formatReset(rateLimit.resetAt)}).`,
        );
      }
      return;
    }
    throw error;
  }
  const run = runsResponse.workflow_runs[0];
  if (!run) {
    console.log(`No ${WORKFLOW_FILE} runs found for ${repo} branch '${branch}'.`);
    return;
  }

  const runMs =
    run.status === "completed" ? Date.parse(run.updated_at) - Date.parse(run.created_at) : NaN;
  console.log(`Repo:       ${repo}`);
  console.log(`Branch:     ${branch}`);
  console.log(`Run:        #${run.run_number} (${run.id}) ${run.head_sha.slice(0, 10)}`);
  console.log(
    `Status:     ${run.status} / ${run.conclusion ?? "pending"} (${formatDuration(runMs)})`,
  );
  console.log(`URL:        ${run.html_url}`);

  const jobsResponse = await githubGet<{ jobs: Job[] }>(
    `/repos/${repo}/actions/runs/${run.id}/jobs?per_page=100`,
  );
  console.log("\nJobs:");
  for (const job of jobsResponse.jobs) {
    const duration =
      job.started_at && job.completed_at
        ? formatDuration(Date.parse(job.completed_at) - Date.parse(job.started_at))
        : "-";
    console.log(
      `  ${job.name.padEnd(22)} ${job.status.padEnd(12)} ${(job.conclusion ?? "-").padEnd(10)} ${duration}`,
    );
  }

  const rows: Array<{
    script: string;
    status: string;
    passed: number;
    failed: number;
    known: number;
    durationMs: number;
    reason: string;
    retried: boolean;
    firstDurationMs: number;
  }> = [];
  const checkErrors: string[] = [];
  const scriptErrors: string[] = [];
  const notRunNames: string[] = [];

  const targetJobs = jobsResponse.jobs.filter(
    (job) =>
      /^Compare \d+$/.test(job.name) ||
      (job.name === "Rust test & clippy" && job.conclusion === "failure") ||
      job.name === "Summary",
  );
  let skippedAnnotations = false;
  for (const job of targetJobs) {
    if (job.status !== "completed") continue;
    if (rateLimit.remaining !== null && rateLimit.remaining <= LOW_RATE_LIMIT) {
      skippedAnnotations = true;
      break;
    }
    const annotations = await githubGet<Annotation[]>(
      `/repos/${repo}/check-runs/${job.id}/annotations?per_page=100`,
    );
    for (const annotation of annotations) {
      const title = annotation.title ?? "";
      if (title.startsWith("rust-compare-shard-")) {
        try {
          const parsed = JSON.parse(annotation.message) as CompactRow[];
          for (const [
            script,
            code,
            passed,
            failed,
            known,
            durationMs,
            reason,
            retried = 0,
            firstDurationMs = 0,
          ] of parsed) {
            rows.push({
              script,
              status: STATUS_NAMES[code] ?? code,
              passed,
              failed,
              known,
              durationMs,
              reason,
              retried: retried === 1,
              firstDurationMs,
            });
          }
        } catch {
          // Ignore truncated or unexpected annotation payloads.
        }
      } else if (
        title === "cargo-test-failed" ||
        title === "cargo-test-detail" ||
        title === "cargo-clippy-failed"
      ) {
        checkErrors.push(`[${title}] ${annotation.message}`);
      } else if (title === "rust-compare-failed") {
        scriptErrors.push(annotation.message);
      } else if (title === "rust-compare-not-run") {
        for (const name of annotation.message.split(",").map((s) => s.trim())) {
          if (name) notRunNames.push(name);
        }
      }
    }
  }

  for (const name of notRunNames) {
    if (rows.some((row) => row.script === name)) continue;
    rows.push({
      script: name,
      status: "not_run",
      passed: 0,
      failed: 0,
      known: 0,
      durationMs: 0,
      reason: "shard cancelled or did not report",
      retried: false,
      firstDurationMs: 0,
    });
  }

  if (checkErrors.length > 0) {
    console.log("\nRust test & clippy failures:");
    for (const line of checkErrors) console.log(`  ${line}`);
  }

  if (rows.length > 0) {
    rows.sort((a, b) => a.script.localeCompare(b.script));
    console.log("\n| Script | Passed | Failed | Known differences | Unstable | Time |");
    console.log("| --- | ---: | ---: | ---: | ---: | ---: |");
    let totalPassed = 0;
    let totalFailed = 0;
    let totalKnown = 0;
    let totalUnstable = 0;
    let totalMs = 0;
    for (const row of rows) {
      totalPassed += row.passed;
      totalFailed += row.status === "failed" ? Math.max(1, row.failed) : row.failed;
      totalKnown += row.known;
      totalMs += row.durationMs;
      const unstable = row.status === "unstable";
      if (unstable) totalUnstable += 1;
      const retryNote =
        row.retried && row.status === "failed" && row.firstDurationMs > 0
          ? `, retried once (${formatDuration(row.firstDurationMs)} + ${formatDuration(row.durationMs - row.firstDurationMs)})`
          : row.retried && row.status === "failed"
            ? ", retried once"
            : "";
      const label =
        row.status === "not_run"
          ? `${row.script} (not run: ${row.reason})`
          : row.status === "failed"
            ? `${row.script} (FAIL${row.reason ? `: ${row.reason}` : ""}${retryNote})`
            : row.status === "skipped"
              ? `${row.script} (skipped${row.reason ? `: ${row.reason}` : ""})`
              : row.script;
      const countCell = (value: number) => (row.status === "not_run" ? "-" : String(value));
      console.log(
        `| ${label} | ${countCell(row.passed)} | ${countCell(row.failed)} | ${countCell(row.known)} | ${unstable ? "yes" : row.retried ? "retried" : ""} | ${row.status === "not_run" ? "-" : formatDuration(row.durationMs)} |`,
      );
    }
    console.log(
      `| **Total** | **${totalPassed}** | **${totalFailed}** | **${totalKnown}** | **${totalUnstable}** | **${formatDuration(totalMs)}** |`,
    );

    const failedScripts = rows.filter((row) => row.status === "failed").map((row) => row.script);
    const unstableScripts = rows
      .filter((row) => row.status === "unstable")
      .map((row) => row.script);
    const notRunScripts = rows.filter((row) => row.status === "not_run").map((row) => row.script);
    if (failedScripts.length > 0) {
      console.log(`\nFailed scripts (${failedScripts.length}): ${failedScripts.join(", ")}`);
    }
    if (unstableScripts.length > 0) {
      console.log(`Unstable scripts (${unstableScripts.length}): ${unstableScripts.join(", ")}`);
    }
    if (notRunScripts.length > 0) {
      console.log(`Not run (${notRunScripts.length}): ${notRunScripts.join(", ")}`);
    }
    if (scriptErrors.length > 0) {
      console.log("\nFailure details:");
      for (const detail of scriptErrors) console.log(`  ${detail}`);
    }
  } else {
    const failedJobs = jobsResponse.jobs
      .filter((job) => job.conclusion === "failure")
      .map((job) => job.name);
    if (failedJobs.length > 0) {
      console.log(`\nFailed jobs: ${failedJobs.join(", ")}`);
    }
    console.log("\nNo per-script annotation data available yet (run may still be in progress).");
  }

  if (skippedAnnotations) {
    console.log(
      `\nStopped reading further job annotations to preserve GitHub public rate limit (${rateLimit.remaining} left, resets ${formatReset(rateLimit.resetAt)}).`,
    );
  } else if (rateLimit.remaining !== null) {
    console.log(
      `\nGitHub public API rate limit remaining: ${rateLimit.remaining} (resets ${formatReset(rateLimit.resetAt)}).`,
    );
  }
}

await main();
