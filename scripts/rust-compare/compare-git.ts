#!/usr/bin/env node
// Compares Rust ocean-git operations and undo snapshots against direct git state
// on isolated temporary repositories (never touches owner repos or worktrees).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness driving git and a spawned Rust probe binary.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";

import * as ServerConfig from "../../apps/server/src/config.ts";
import * as GitVcsDriver from "../../apps/server/src/vcs/GitVcsDriver.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const probe = getFlag("--probe");
const outDir =
  getFlag("--out-dir") ??
  NodePath.join(process.env.OCEAN_TEST_PARENT ?? NodeOS.tmpdir(), "ocean-git-compare");
if (!probe || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}
const probeBin: string = probe;

function runGit(cwd: string, gitArgs: string[], allowNonZero = false): string {
  const res = NodeChildProcess.spawnSync(
    "git",
    ["-c", "core.quotepath=false", "-c", "core.longpaths=true", ...gitArgs],
    { cwd, encoding: "utf8" },
  );
  if (!allowNonZero && res.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")} failed (${res.status}): ${res.stderr}`);
  }
  return res.stdout ?? "";
}

function runProbe(probeArgs: string[]): Record<string, unknown> {
  const out = NodeChildProcess.execFileSync(probeBin, probeArgs, { encoding: "utf8" });
  return JSON.parse(out) as Record<string, unknown>;
}

function snapshotGitState(cwd: string) {
  const statusRaw = runGit(cwd, [
    "status",
    "--porcelain=v2",
    "--branch",
    "--ignored=matching",
    "-z",
  ]);
  const indexRaw = runGit(cwd, ["ls-files", "--stage", "-z"]);
  const refsRaw = runGit(cwd, ["for-each-ref", "--format=%(refname) %(objectname)"]);
  return {
    statusEntries: statusRaw
      .split("\0")
      .filter((s) => s.length > 0 && !s.startsWith("#"))
      .sort(),
    indexEntries: indexRaw
      .split("\0")
      .filter((s) => s.length > 0)
      .sort(),
    refs: refsRaw
      .split(/\r?\n/)
      .filter((s) => s.length > 0)
      .sort(),
  };
}

function normalizeStatus(entries: string[]): {
  tracked: string[];
  untracked: string[];
  ignored: string[];
} {
  return {
    tracked: entries.filter((e) => !e.startsWith("? ") && !e.startsWith("! ")),
    untracked: entries.filter((e) => e.startsWith("? ")),
    ignored: entries.filter((e) => e.startsWith("! ")),
  };
}

function assertEqualState(
  label: string,
  expected: ReturnType<typeof snapshotGitState>,
  actual: ReturnType<typeof snapshotGitState>,
  opts?: { ignoreCheckpointRefs?: boolean; ignoreCommitOids?: boolean },
) {
  const normRefs = (refs: string[]) =>
    refs
      .filter((r) => !opts?.ignoreCheckpointRefs || !r.startsWith("refs/ocean/"))
      .map((r) => (opts?.ignoreCommitOids ? r.split(" ")[0]! : r));
  const normIndex = (idx: string[]) =>
    idx.map((e) => (opts?.ignoreCommitOids ? e.replace(/\s[0-9a-f]{40}\s/, " <oid> ") : e));
  const expStatus = normalizeStatus(expected.statusEntries);
  const actStatus = normalizeStatus(actual.statusEntries);
  const ok =
    JSON.stringify(normRefs(expected.refs)) === JSON.stringify(normRefs(actual.refs)) &&
    JSON.stringify(normIndex(expected.indexEntries)) ===
      JSON.stringify(normIndex(actual.indexEntries)) &&
    JSON.stringify(expStatus.tracked) === JSON.stringify(actStatus.tracked) &&
    JSON.stringify(expStatus.untracked) === JSON.stringify(actStatus.untracked) &&
    JSON.stringify(expStatus.ignored) === JSON.stringify(actStatus.ignored);
  check(
    label,
    ok,
    ok
      ? `refs=${normRefs(actual.refs).length} index=${actual.indexEntries.length} tracked=${actStatus.tracked.length} untracked=${actStatus.untracked.length} ignored=${actStatus.ignored.length}`
      : JSON.stringify({
          expRefs: normRefs(expected.refs),
          actRefs: normRefs(actual.refs),
          expIndex: normIndex(expected.indexEntries),
          actIndex: normIndex(actual.indexEntries),
          expStatus,
          actStatus,
        }),
  );
}

let passed = 0;
let failed = 0;
const check = (name: string, ok: boolean, detail: string) => {
  if (ok) {
    console.log(`PASS ${name}: ${detail}`);
    passed++;
  } else {
    console.log(`FAIL ${name}: ${detail}`);
    failed++;
  }
};

function runProbeRaw(probeArgs: string[]) {
  const res = NodeChildProcess.spawnSync(probeBin, probeArgs, { encoding: "utf8" });
  return {
    status: res.status,
    stdout: res.stdout ?? "",
    stderr: res.stderr ?? "",
  };
}

type StatusOptions = {
  includeDivergence?: boolean;
  includeNumstat?: boolean;
  includeBranchChanges?: boolean;
  fullStatCheck?: boolean;
};

const STATUS_ERROR_FIELDS = [
  "operation",
  "command",
  "cwd",
  "argumentCount",
  "exitCode",
  "stdoutLength",
  "stderrLength",
  "reason",
  "detail",
] as const;

function normalizeGitError(error: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const key of STATUS_ERROR_FIELDS) {
    const value = error[key];
    if (value !== undefined) out[key] = value;
  }
  return out;
}

async function nodeStatusDetailsLocal(
  cwd: string,
  options?: StatusOptions,
): Promise<{ ok: true; json: string } | { ok: false; json: string }> {
  const layer = GitVcsDriver.layer.pipe(
    Layer.provideMerge(ServerConfig.layerTest(process.cwd(), { prefix: "ocean-git-compare-" })),
    Layer.provideMerge(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const program = Effect.gen(function* () {
    const driver = yield* GitVcsDriver.GitVcsDriver;
    return yield* driver.statusDetailsLocal(cwd, options);
  }).pipe(Effect.provide(layer));
  const result = await Effect.runPromise(Effect.result(program));
  if (Result.isSuccess(result)) {
    return { ok: true, json: JSON.stringify(result.success) };
  }
  return {
    ok: false,
    json: JSON.stringify(normalizeGitError(result.failure as unknown as Record<string, unknown>)),
  };
}

async function compareStatus(name: string, cwd: string, options: StatusOptions = {}) {
  const probeArgs = ["status-local", "--cwd", cwd];
  if (options.includeDivergence === false) probeArgs.push("--no-include-divergence");
  if (options.includeNumstat === false) probeArgs.push("--no-include-numstat");
  if (options.includeBranchChanges === true) probeArgs.push("--include-branch-changes");
  if (options.fullStatCheck === true) probeArgs.push("--full-stat-check");
  const rust = runProbeRaw(probeArgs);
  const node = await nodeStatusDetailsLocal(cwd, options);
  const actual = rust.stdout.replace(/\r?\n$/, "");
  const expectedExit = node.ok ? 0 : 2;
  const ok = rust.status === expectedExit && actual === node.json;
  check(
    `status.${name}${node.ok ? "" : ".error"}`,
    ok,
    ok
      ? `jsonLen=${actual.length}${node.ok ? "" : ` exit=${rust.status}`}`
      : JSON.stringify({
          rustExit: rust.status,
          rustStderr: rust.stderr,
          rust: actual,
          node: node.json,
        }),
  );
}

NodeFS.rmSync(outDir, { recursive: true, force: true });
NodeFS.mkdirSync(outDir, { recursive: true });

try {
  // 1. Unborn branch, spaces, Unicode, ignored, untracked, CRLF.
  const repo = NodePath.join(outDir, "repo with spaces 日本語");
  NodeFS.mkdirSync(repo, { recursive: true });
  runGit(repo, ["init", "-b", "main"]);
  runGit(repo, ["config", "user.name", "Test User"]);
  runGit(repo, ["config", "user.email", "test@example.invalid"]);
  runGit(repo, ["config", "core.autocrlf", "true"]);
  NodeFS.writeFileSync(NodePath.join(repo, ".gitignore"), "*.log\n");
  NodeFS.writeFileSync(NodePath.join(repo, "ignored.log"), "ignore me\n");
  NodeFS.writeFileSync(NodePath.join(repo, "hello world.txt"), "line1\r\nline2\r\n");
  NodeFS.writeFileSync(NodePath.join(repo, "café 日本語.txt"), "こんにちは\n");

  const stUnborn = runProbe(["status", "--cwd", repo]) as {
    unborn: boolean;
    branch: string | null;
    entries: Array<{ path: string; xy: string; kind: string }>;
  };
  const gitUnborn = snapshotGitState(repo);
  check(
    "unborn.status",
    stUnborn.unborn === true &&
      stUnborn.branch === "main" &&
      stUnborn.entries.length === gitUnborn.statusEntries.length &&
      stUnborn.entries.some((e) => e.path === "café 日本語.txt" && e.kind === "untracked") &&
      stUnborn.entries.some((e) => e.path === "ignored.log" && e.kind === "ignored"),
    `entries=${stUnborn.entries.length} git=${gitUnborn.statusEntries.length}`,
  );

  // Capture checkpoint on unborn branch must not disturb index, worktree, or user refs.
  const beforeCpUnborn = snapshotGitState(repo);
  const cpUnborn = runProbe(["capture", "--cwd", repo, "--ref", "refs/ocean/scope-a/cp0"]) as {
    status: string;
    commitOid?: string;
  };
  const afterCpUnborn = snapshotGitState(repo);
  check(
    "checkpoint.unborn",
    cpUnborn.status === "captured" && typeof cpUnborn.commitOid === "string",
    JSON.stringify(cpUnborn),
  );
  assertEqualState("checkpoint.unborn.noSideEffects", beforeCpUnborn, afterCpUnborn, {
    ignoreCheckpointRefs: true,
  });

  // Initial capture in a fresh scope is exempt even when over --max-bytes.
  const bigInitBytes = NodeCrypto.randomBytes(4096);
  NodeFS.writeFileSync(NodePath.join(repo, "init-random.bin"), bigInitBytes);
  const cpInitExempt = runProbe([
    "capture",
    "--cwd",
    repo,
    "--ref",
    "refs/ocean/exempt-scope/cp0",
    "--max-bytes",
    "1024",
  ]) as { status: string; newObjectBytes?: number };
  check(
    "checkpoint.initialExemptOverLimit",
    cpInitExempt.status === "captured" && (cpInitExempt.newObjectBytes ?? 0) > 1024,
    JSON.stringify(cpInitExempt),
  );
  NodeFS.rmSync(NodePath.join(repo, "init-random.bin"), { force: true });

  // Stage and unstage on unborn branch compared directly against Node-driven git mirror.
  const mirror = NodePath.join(outDir, "mirror with spaces 日本語");
  NodeFS.cpSync(repo, mirror, { recursive: true });
  runProbe(["stage", "--cwd", repo, "--file", ".gitignore", "--file", "hello world.txt"]);
  runGit(mirror, ["add", "-A", "--", ".gitignore", "hello world.txt"]);
  assertEqualState("unborn.stage.exact", snapshotGitState(mirror), snapshotGitState(repo), {
    ignoreCheckpointRefs: true,
  });
  runProbe(["unstage", "--cwd", repo, "--file", "hello world.txt"]);
  runGit(mirror, ["rm", "--cached", "-r", "--", "hello world.txt"]);
  assertEqualState("unborn.unstage.exact", snapshotGitState(mirror), snapshotGitState(repo), {
    ignoreCheckpointRefs: true,
  });

  // First commit + long path (>260 chars on Windows) compared against Node-driven mirror.
  const longDir = NodePath.join(
    repo,
    "deep_dir_segment_123456789012345678901234567890",
    "nested_segment_123456789012345678901234567890",
    "inner_segment_123456789012345678901234567890",
    "leaf_segment_123456789012345678901234567890",
  );
  const longRel =
    "deep_dir_segment_123456789012345678901234567890/nested_segment_123456789012345678901234567890/inner_segment_123456789012345678901234567890/leaf_segment_123456789012345678901234567890/long_file_name_123456789012345678901234567890.txt";
  const longFull = `\\\\?\\${NodePath.resolve(longDir, "long_file_name_123456789012345678901234567890.txt")}`;
  NodeFS.mkdirSync(`\\\\?\\${NodePath.resolve(longDir)}`, { recursive: true });
  NodeFS.writeFileSync(longFull, "long path content\n");
  const mirrorLongDir = NodePath.join(
    mirror,
    "deep_dir_segment_123456789012345678901234567890",
    "nested_segment_123456789012345678901234567890",
    "inner_segment_123456789012345678901234567890",
    "leaf_segment_123456789012345678901234567890",
  );
  NodeFS.mkdirSync(`\\\\?\\${NodePath.resolve(mirrorLongDir)}`, { recursive: true });
  NodeFS.writeFileSync(
    `\\\\?\\${NodePath.resolve(mirrorLongDir, "long_file_name_123456789012345678901234567890.txt")}`,
    "long path content\n",
  );
  runProbe([
    "stage",
    "--cwd",
    repo,
    "--file",
    "hello world.txt",
    "--file",
    "café 日本語.txt",
    "--file",
    longRel,
  ]);
  runGit(mirror, ["add", "-A", "--", "hello world.txt", "café 日本語.txt", longRel]);
  const c1 = runProbe(["commit", "--cwd", repo, "--message", "initial commit"]) as { oid: string };
  runGit(mirror, ["commit", "-m", "initial commit"]);
  assertEqualState("commit.longPath.exact", snapshotGitState(mirror), snapshotGitState(repo), {
    ignoreCheckpointRefs: true,
    ignoreCommitOids: true,
  });
  const branchesOut = runProbe(["branches", "--cwd", repo]) as unknown as Array<{
    name: string;
    oid: string;
    current: boolean;
  }>;
  check(
    "commit.and.branches.longPath",
    typeof c1.oid === "string" &&
      longFull.length > 260 &&
      branchesOut.some((b) => b.name === "main" && b.oid === c1.oid && b.current),
    `oid=${c1.oid} longLen=${longFull.length}`,
  );

  // Worktree add, list, remove.
  const wtPath = NodePath.join(outDir, "wt feature space");
  runProbe([
    "worktree-add",
    "--cwd",
    repo,
    "--path",
    wtPath,
    "--branch",
    "feat/space-wt",
    "--create-branch",
  ]);
  const wts = runProbe(["worktrees", "--cwd", repo]) as unknown as Array<{
    path: string;
    branch: string | null;
  }>;
  check(
    "worktree.add.list",
    wts.length === 2 && wts.some((w) => w.branch === "feat/space-wt"),
    `count=${wts.length}`,
  );
  runProbe(["worktree-remove", "--cwd", repo, "--path", wtPath]);
  const wtsAfter = runProbe(["worktrees", "--cwd", repo]) as unknown as Array<unknown>;
  check("worktree.remove", wtsAfter.length === 1, `count=${wtsAfter.length}`);

  // Edit tracked + add untracked + diff + capture + 256MB cap simulation + restore w/ unconditional safety copy.
  NodeFS.writeFileSync(NodePath.join(repo, "hello world.txt"), "line1\r\nMODIFIED\r\n");
  NodeFS.writeFileSync(NodePath.join(repo, "temp-extra.txt"), "B".repeat(50_000));
  const diffRes = runProbe(["diff", "--cwd", repo]) as {
    patch: string;
    numstat: Array<{ path: string; additions: number; deletions: number }>;
  };
  check(
    "diff.and.numstat",
    diffRes.patch.includes("MODIFIED") && diffRes.numstat.some((n) => n.path === "hello world.txt"),
    JSON.stringify(diffRes.numstat),
  );

  const beforeCp1 = snapshotGitState(repo);
  const cp1 = runProbe(["capture", "--cwd", repo, "--ref", "refs/ocean/scope-a/cp1"]) as {
    status: string;
  };
  assertEqualState("checkpoint.cp1.noSideEffects", beforeCp1, snapshotGitState(repo), {
    ignoreCheckpointRefs: true,
  });

  // Non-initial capture exceeding cap must be skipped without creating ref or leaking scratch dirs.
  NodeFS.writeFileSync(NodePath.join(repo, "big-blob.bin"), NodeCrypto.randomBytes(64_000));
  const beforeSkip = snapshotGitState(repo);
  const skipped = runProbe([
    "capture",
    "--cwd",
    repo,
    "--ref",
    "refs/ocean/scope-a/cp-skipped",
    "--max-bytes",
    "1024",
  ]) as { status: string; observedBytes?: number };
  const afterSkip = snapshotGitState(repo);
  const refsAfterSkip = runProbe(["list-checkpoints", "--cwd", repo]) as { refs: string[] };
  const leakedScratch = NodeFS.readdirSync(NodePath.join(repo, ".git", "objects")).filter((n) =>
    n.startsWith("tmp_objdir-"),
  );
  check(
    "checkpoint.overLimitSkipped",
    cp1.status === "captured" &&
      skipped.status === "skippedTooLarge" &&
      (skipped.observedBytes ?? 0) > 60_000 &&
      !refsAfterSkip.refs.includes("refs/ocean/scope-a/cp-skipped") &&
      leakedScratch.length === 0,
    JSON.stringify({ skipped, leakedScratch }),
  );
  assertEqualState("checkpoint.skipped.noSideEffects", beforeSkip, afterSkip);

  // Restore to cp0 must ALWAYS create safety copy (even when workspace exceeds cap) and never delete old refs.
  const restored = runProbe([
    "restore",
    "--cwd",
    repo,
    "--ref",
    "refs/ocean/scope-a/cp0",
    "--safety-ref",
    "refs/ocean/scope-a/safety-before-restore",
  ]) as { safetyCommitOid?: string; restoredCommitOid?: string };
  const refsAfterRestore = runProbe(["list-checkpoints", "--cwd", repo]) as { refs: string[] };
  const restoredText = NodeFS.readFileSync(NodePath.join(repo, "hello world.txt"), "utf8");
  const bigGone = !NodeFS.existsSync(NodePath.join(repo, "big-blob.bin"));
  const ignoredKept = NodeFS.existsSync(NodePath.join(repo, "ignored.log"));
  check(
    "checkpoint.restore.safetyAndNoAutoDelete",
    Boolean(restored.safetyCommitOid) &&
      restoredText.includes("line2") &&
      !restoredText.includes("MODIFIED") &&
      bigGone &&
      ignoredKept &&
      refsAfterRestore.refs.includes("refs/ocean/scope-a/cp0") &&
      refsAfterRestore.refs.includes("refs/ocean/scope-a/cp1") &&
      refsAfterRestore.refs.includes("refs/ocean/scope-a/safety-before-restore"),
    JSON.stringify(refsAfterRestore.refs),
  );

  // Checkpoint diff between safety snapshot and cp0 sees big-blob.bin.
  const cpDiff = runProbe([
    "diff-checkpoints",
    "--cwd",
    repo,
    "--from",
    "refs/ocean/scope-a/cp0",
    "--to",
    "refs/ocean/scope-a/safety-before-restore",
  ]) as { patch: string };
  check(
    "checkpoint.diff",
    cpDiff.patch.includes("big-blob.bin") && cpDiff.patch.includes("MODIFIED"),
    `patchLen=${cpDiff.patch.length}`,
  );

  // 2. Submodule + LFS repository test.
  const subSrc = NodePath.join(outDir, "sub-src");
  NodeFS.mkdirSync(subSrc, { recursive: true });
  runGit(subSrc, ["init", "-b", "main"]);
  runGit(subSrc, ["config", "user.name", "Test User"]);
  runGit(subSrc, ["config", "user.email", "test@example.invalid"]);
  NodeFS.writeFileSync(NodePath.join(subSrc, "sub.txt"), "sub-v1\n");
  runGit(subSrc, ["add", "."]);
  runGit(subSrc, ["commit", "-m", "sub init"]);

  const lfsRepo = NodePath.join(outDir, "lfs-and-sub");
  NodeFS.mkdirSync(lfsRepo, { recursive: true });
  runGit(lfsRepo, ["init", "-b", "main"]);
  runGit(lfsRepo, ["config", "user.name", "Test User"]);
  runGit(lfsRepo, ["config", "user.email", "test@example.invalid"]);
  runGit(lfsRepo, ["lfs", "install", "--local"]);
  runGit(lfsRepo, ["lfs", "track", "*.bin"]);
  runGit(lfsRepo, ["-c", "protocol.file.allow=always", "submodule", "add", subSrc, "deps/sub"]);
  NodeFS.writeFileSync(NodePath.join(lfsRepo, "asset.bin"), Buffer.alloc(2048, 0x7a));
  runGit(lfsRepo, ["add", "."]);
  runGit(lfsRepo, ["commit", "-m", "add lfs and submodule"]);

  const lfsStatus = runProbe(["status", "--cwd", lfsRepo]) as { entries: unknown[] };
  const lfsBefore = snapshotGitState(lfsRepo);
  const lfsCp = runProbe(["capture", "--cwd", lfsRepo, "--ref", "refs/ocean/lfs/cp0"]) as {
    status: string;
  };
  const asset2Bytes = NodeCrypto.randomBytes(4096);
  const asset2Sha = NodeCrypto.createHash("sha256").update(asset2Bytes).digest("hex");
  NodeFS.writeFileSync(NodePath.join(lfsRepo, "asset2.bin"), asset2Bytes);
  const lfsCp2 = runProbe(["capture", "--cwd", lfsRepo, "--ref", "refs/ocean/lfs/cp1"]) as {
    status: string;
    newObjectBytes?: number;
  };
  const lfsObjPath = NodePath.join(
    lfsRepo,
    ".git",
    "lfs",
    "objects",
    asset2Sha.slice(0, 2),
    asset2Sha.slice(2, 4),
    asset2Sha,
  );
  const lfsObjPublished = NodeFS.existsSync(lfsObjPath);
  check(
    "submodule.and.lfs.capture",
    lfsStatus.entries.length === 0 &&
      lfsCp.status === "captured" &&
      lfsCp2.status === "captured" &&
      lfsObjPublished &&
      lfsBefore.statusEntries.length === 0,
    JSON.stringify({ lfsCp, lfsCp2, lfsObjPublished }),
  );

  // 3. READ-ONLY status parity: Node statusDetailsLocal vs Rust status-local.
  const statusRoot = NodePath.join(outDir, "status");
  NodeFS.mkdirSync(statusRoot, { recursive: true });
  const setupRepo = (name: string, initArgs: string[] = ["init", "-b", "main"]) => {
    const repo = NodePath.join(statusRoot, name);
    NodeFS.mkdirSync(repo, { recursive: true });
    runGit(repo, initArgs);
    runGit(repo, ["config", "user.name", "Compare"]);
    runGit(repo, ["config", "user.email", "compare@example.invalid"]);
    runGit(repo, ["config", "commit.gpgsign", "false"]);
    return repo;
  };
  const writeRepoFile = (repo: string, rel: string, data: string | Uint8Array) => {
    const target = NodePath.join(repo, ...rel.split("/"));
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, data);
  };
  const commitRepoAll = (repo: string, message: string) => {
    runGit(repo, ["add", "-A"]);
    runGit(repo, ["commit", "-m", message]);
  };

  // Non-repository: plain directory, missing path, and a file path.
  const plainDir = NodePath.join(statusRoot, "plain dir");
  NodeFS.mkdirSync(plainDir, { recursive: true });
  await compareStatus("nonRepo.directory", plainDir);
  await compareStatus("nonRepo.missing", NodePath.join(statusRoot, "missing path"));
  const fileCwd = NodePath.join(statusRoot, "file-not-dir");
  NodeFS.writeFileSync(fileCwd, "not a directory\n");
  await compareStatus("nonRepo.file", fileCwd);

  // Unborn branch with untracked/ignored files, nested roots, and config variations.
  const unborn = setupRepo("unborn");
  writeRepoFile(unborn, ".gitignore", "*.log\nignored-dir/\n");
  writeRepoFile(unborn, "ignored.log", "ignore me\n");
  writeRepoFile(unborn, "ignored-dir/secret.txt", "ignore dir\n");
  writeRepoFile(unborn, "hello world.txt", "line1\nline2\n");
  writeRepoFile(unborn, "café 日本語.txt", "こんにちは\n");
  writeRepoFile(unborn, "nested/deep/untracked.txt", "nested\n");
  await compareStatus("unborn.default", unborn);
  await compareStatus("unborn.noNumstat", unborn, { includeNumstat: false });
  await compareStatus("unborn.noDivergence", unborn, { includeDivergence: false });
  await compareStatus("unborn.branchChanges", unborn, { includeBranchChanges: true });
  await compareStatus("unborn.branchChanges.noNumstat", unborn, {
    includeBranchChanges: true,
    includeNumstat: false,
  });
  runGit(unborn, ["config", "status.showuntrackedfiles", "no"]);
  await compareStatus("unborn.showUntracked.no", unborn);
  runGit(unborn, ["config", "status.showuntrackedfiles", "all"]);
  await compareStatus("unborn.showUntracked.all", unborn);
  runGit(unborn, ["config", "--unset", "status.showuntrackedfiles"]);
  runGit(unborn, ["config", "core.fsmonitor", "true"]);
  runGit(unborn, ["config", "core.untrackedCache", "true"]);
  await compareStatus("unborn.statusConfig", unborn, { includeDivergence: false });
  runGit(unborn, ["config", "core.trustctime", "false"]);
  await compareStatus("unborn.statusConfig.untrustedCtime", unborn, {
    includeDivergence: false,
  });
  runGit(unborn, ["config", "core.checkstat", "minimal"]);
  await compareStatus("unborn.statusConfig.minimalStat", unborn, {
    includeDivergence: false,
  });

  // Clean main repository, plus working changes covering renames, deletions, Unicode paths,
  // binary-extension classification, and untracked roots.
  const working = setupRepo("working changes 日本語");
  const binaryExtensionFiles = [
    "doc.docx",
    "sheet.xlsx",
    "slides.pptx",
    "notes.odt",
    "sheet.ods",
    "slides.odp",
    "doc.rtf",
    "book.epub",
    "nb.ipynb",
    "archive.zip",
    "bundle.jar",
    "archive.tar",
    "archive.gz",
    "archive.tgz",
    "disk.dmg",
    "data.sqlite",
    "data.sqlite3",
    "data.db",
    "readme.pdf",
    "font.ttf",
    "font.otf",
    "font.woff",
    "font.woff2",
    "photo.png",
    "photo.jpg",
    "pic.svg",
    "clip.mp4",
    "clip.webm",
    "clip.mkv",
    "clip.mov",
    "clip.avi",
    "song.mp3",
    "song.wav",
    "song.ogg",
    "song.flac",
    "song.m4a",
  ];
  writeRepoFile(working, ".gitignore", "*.log\n");
  writeRepoFile(working, "keep.txt", "one\ntwo\n");
  writeRepoFile(working, "delete-me.txt", "gone\nline\n");
  writeRepoFile(working, "staged-delete.txt", "remove me\n");
  writeRepoFile(working, "staged.txt", "base\n");
  writeRepoFile(working, "rename-me.txt", "rename\ncontent\n");
  writeRepoFile(working, "dir/nested.txt", "nested\n");
  for (const file of binaryExtensionFiles) {
    writeRepoFile(working, `ext/${file}`, "alpha\nbeta\ngamma\n");
  }
  commitRepoAll(working, "initial working files");
  await compareStatus("clean.main", working);
  await compareStatus("clean.main.branchChanges", working, { includeBranchChanges: true });
  writeRepoFile(working, "keep.txt", "one\ntwo\nthree\nfour\n");
  writeRepoFile(working, "staged.txt", "base\nchanged\n");
  runGit(working, ["add", "--", "staged.txt"]);
  NodeFS.rmSync(NodePath.join(working, "delete-me.txt"), { force: true });
  runGit(working, ["rm", "--quiet", "--", "staged-delete.txt"]);
  NodeFS.mkdirSync(NodePath.join(working, "renamed"), { recursive: true });
  runGit(working, ["mv", "--", "rename-me.txt", "renamed/renamed file.txt"]);
  for (const file of binaryExtensionFiles) {
    writeRepoFile(working, `ext/${file}`, "alpha\nbeta\ngamma\ndelta\n");
  }
  writeRepoFile(working, "untracked new file.txt", "new\nthree\nlines\n");
  writeRepoFile(working, "nested/new/deep.txt", "deep\n");
  writeRepoFile(working, "café untracked.txt", "unicode\n");
  writeRepoFile(working, "ignored.log", "ignored\n");
  writeRepoFile(working, "Zed.txt", "z\n");
  writeRepoFile(working, "file2.txt", "2\n");
  writeRepoFile(working, "file10.txt", "10\n");
  await compareStatus("working.default", working);
  await compareStatus("working.noNumstat", working, { includeNumstat: false });
  await compareStatus("working.noDivergence", working, { includeDivergence: false });
  await compareStatus("working.branchChanges", working, { includeBranchChanges: true });
  await compareStatus("working.branchChanges.noNumstat", working, {
    includeBranchChanges: true,
    includeNumstat: false,
  });
  await compareStatus("working.subdir", NodePath.join(working, "dir"));
  await compareStatus("working.subdir.branchChanges", NodePath.join(working, "dir"), {
    includeBranchChanges: true,
  });

  // Remote/default branch, divergence, dangling upstream, and base-ref configurations.
  const bare = NodePath.join(statusRoot, "origin.git");
  NodeFS.mkdirSync(bare, { recursive: true });
  runGit(bare, ["init", "--bare", "-b", "main"]);
  const remoteRepo = setupRepo("remote-repo");
  writeRepoFile(remoteRepo, "root.txt", "root\n");
  commitRepoAll(remoteRepo, "remote initial");
  runGit(remoteRepo, ["remote", "add", "origin", bare]);
  runGit(remoteRepo, ["push", "-u", "origin", "main"]);
  runGit(remoteRepo, ["remote", "set-head", "origin", "--auto"]);
  await compareStatus("remote.clean", remoteRepo);
  const upstreamClone = NodePath.join(statusRoot, "upstream-clone");
  runGit(statusRoot, ["clone", bare, upstreamClone]);
  runGit(upstreamClone, ["config", "user.name", "Compare"]);
  runGit(upstreamClone, ["config", "user.email", "compare@example.invalid"]);
  writeRepoFile(upstreamClone, "upstream.txt", "upstream\n");
  commitRepoAll(upstreamClone, "upstream commit");
  runGit(upstreamClone, ["push", "origin", "main"]);
  runGit(remoteRepo, ["fetch", "origin"]);
  await compareStatus("remote.behind", remoteRepo);
  writeRepoFile(remoteRepo, "local.txt", "local\n");
  commitRepoAll(remoteRepo, "local commit");
  await compareStatus("remote.aheadBehind", remoteRepo);
  await compareStatus("remote.aheadBehind.branchChanges", remoteRepo, {
    includeBranchChanges: true,
  });

  runGit(remoteRepo, ["checkout", "-b", "feature/x"]);
  writeRepoFile(remoteRepo, "feature.txt", "feature\n");
  commitRepoAll(remoteRepo, "feature commit");
  await compareStatus("feature.noConfig", remoteRepo);
  await compareStatus("feature.noConfig.branchChanges", remoteRepo, {
    includeBranchChanges: true,
  });
  runGit(remoteRepo, ["config", "branch.feature/x.ocean-merge-base", "main"]);
  await compareStatus("feature.mergeBase", remoteRepo);
  await compareStatus("feature.mergeBase.branchChanges", remoteRepo, {
    includeBranchChanges: true,
  });
  runGit(remoteRepo, ["config", "branch.feature/x.ocean-merge-base", "origin/main"]);
  await compareStatus("feature.mergeBase.remote", remoteRepo);
  runGit(remoteRepo, ["config", "--unset", "branch.feature/x.ocean-merge-base"]);
  runGit(remoteRepo, ["config", "branch.feature/x.gh-merge-base", "main"]);
  await compareStatus("feature.ghMergeBase", remoteRepo);
  runGit(remoteRepo, ["config", "--unset", "branch.feature/x.gh-merge-base"]);
  runGit(remoteRepo, [
    "config",
    "branch.feature/x.ocean-merge-base-ref",
    "refs/remotes/origin/main",
  ]);
  await compareStatus("feature.mergeBaseRef", remoteRepo);
  await compareStatus("feature.mergeBaseRef.branchChanges", remoteRepo, {
    includeBranchChanges: true,
  });
  runGit(remoteRepo, ["config", "--unset", "branch.feature/x.ocean-merge-base-ref"]);
  runGit(remoteRepo, ["branch", "--set-upstream-to=origin/main", "feature/x"]);
  await compareStatus("feature.trackedUpstream", remoteRepo);
  await compareStatus("feature.trackedUpstream.branchChanges", remoteRepo, {
    includeBranchChanges: true,
  });

  const dangling = setupRepo("dangling-upstream");
  writeRepoFile(dangling, "root.txt", "root\n");
  commitRepoAll(dangling, "initial");
  runGit(dangling, ["checkout", "-b", "dangling"]);
  writeRepoFile(dangling, "dangling.txt", "dangling\n");
  commitRepoAll(dangling, "dangling commit");
  runGit(dangling, ["config", "branch.dangling.remote", "origin"]);
  runGit(dangling, ["config", "branch.dangling.merge", "refs/heads/deleted"]);
  await compareStatus("danglingUpstream", dangling);
  await compareStatus("danglingUpstream.branchChanges", dangling, {
    includeBranchChanges: true,
  });

  // Detached HEAD, orphan branch with no common base, linked worktree, lock, corrupt index.
  const detached = setupRepo("detached");
  writeRepoFile(detached, "root.txt", "root\n");
  commitRepoAll(detached, "initial");
  runGit(detached, ["checkout", "--detach", "HEAD"]);
  writeRepoFile(detached, "root.txt", "root\nchanged\n");
  writeRepoFile(detached, "extra.txt", "extra\n");
  await compareStatus("detached", detached);
  await compareStatus("detached.branchChanges", detached, { includeBranchChanges: true });

  const orphan = setupRepo("orphan");
  writeRepoFile(orphan, "main.txt", "main\n");
  commitRepoAll(orphan, "main commit");
  runGit(orphan, ["checkout", "--orphan", "orphan"]);
  runGit(orphan, ["rm", "-rf", "--cached", "--", "."]);
  NodeFS.rmSync(NodePath.join(orphan, "main.txt"), { force: true });
  writeRepoFile(orphan, "orphan.txt", "orphan\n");
  commitRepoAll(orphan, "orphan commit");
  runGit(orphan, ["config", "branch.orphan.ocean-merge-base", "main"]);
  await compareStatus("orphan", orphan);
  await compareStatus("orphan.branchChanges", orphan, { includeBranchChanges: true });

  const wtMain = setupRepo("worktree-main");
  writeRepoFile(wtMain, "root.txt", "root\n");
  commitRepoAll(wtMain, "initial");
  const linkedWtPath = NodePath.join(statusRoot, "linked worktree 日本語");
  runGit(wtMain, ["worktree", "add", "-b", "wt-branch", linkedWtPath]);
  writeRepoFile(linkedWtPath, "linked.txt", "linked\n");
  writeRepoFile(linkedWtPath, "root.txt", "root\nchanged\n");
  await compareStatus("linkedWorktree", linkedWtPath);
  await compareStatus("linkedWorktree.branchChanges", linkedWtPath, {
    includeBranchChanges: true,
  });

  const locked = setupRepo("locked");
  writeRepoFile(locked, "root.txt", "root\n");
  commitRepoAll(locked, "initial");
  const lockPath = NodePath.join(locked, ".git", "index.lock");
  NodeFS.writeFileSync(lockPath, "");
  await compareStatus("lockedIndex", locked);
  NodeFS.rmSync(lockPath, { force: true });

  const corrupt = setupRepo("corrupt-index");
  writeRepoFile(corrupt, "root.txt", "root\n");
  commitRepoAll(corrupt, "initial");
  writeRepoFile(corrupt, "root.txt", "root\nchanged\n");
  NodeFS.writeFileSync(NodePath.join(corrupt, ".git", "index"), "not a git index\n");
  await compareStatus("corruptIndex", corrupt);

  // Confirm refs/ocean prefix invariant: no non-ocean temp refs leaked.
  const allRefs = runGit(lfsRepo, ["for-each-ref", "--format=%(refname)"])
    .split(/\r?\n/)
    .filter(Boolean);
  check(
    "refs.oceanPrefixOnly",
    allRefs.includes("refs/ocean/lfs/cp0") &&
      allRefs.includes("refs/ocean/lfs/cp1") &&
      allRefs.every((r) => r === "refs/heads/main" || r.startsWith("refs/ocean/")),
    JSON.stringify(allRefs),
  );
} finally {
  NodeFS.rmSync(outDir, { recursive: true, force: true });
}

console.log(`\nGit comparison summary: ${passed} passed, ${failed} failed.`);
if (failed > 0) {
  process.exit(1);
}
