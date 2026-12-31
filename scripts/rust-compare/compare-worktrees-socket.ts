#!/usr/bin/env node
// Makes and removes worktrees through the Node server and the Rust server over
// their real sockets, one after the other on a rebuilt copy of the same
// repositories at the same paths, and compares replies, errors, what is on disk
// and what Git records.
//
//   node scripts/rust-compare/compare-worktrees-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("worktrees");

const work = NodePath.join(run, "work");
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  '[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[protocol "file"]\n\tallow = always\n',
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

let commitSecond = 1_700_000_000;
function git(cwd: string, ...gitArgs: string[]): string {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
    GIT_AUTHOR_DATE: `${commitSecond} +0000`,
    GIT_COMMITTER_DATE: `${commitSecond} +0000`,
  };
  const result = NodeChildProcess.spawnSync("git", gitArgs, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}
function write(file: string, content: string) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
}
function commit(cwd: string, message: string, files: Record<string, string>) {
  for (const [file, content] of Object.entries(files)) write(NodePath.join(cwd, file), content);
  git(cwd, "add", "-A");
  git(cwd, "commit", "-m", message);
}

const at = (...parts: string[]) => NodePath.join(work, ...parts);

function seed() {
  commitSecond = 1_700_000_000;
  const source = at("source");
  NodeFS.mkdirSync(source, { recursive: true });
  git(source, "init");
  commit(source, "one", { "file.txt": "one\n", "pkg/app.txt": "app\n", "keep/k.txt": "k\n" });
  git(source, "switch", "-c", "remote-feature");
  commit(source, "remote work", { "remote.txt": "remote\n" });
  git(source, "switch", "-c", "sparse", "main");
  commit(source, "sparse", {
    "ocean.json": '{ // chosen\n "worktreeSparsePatternsPath": "./sparse.patterns",\n}\n',
    "sparse.patterns": "/keep/\n",
  });
  git(source, "switch", "-c", "sparse-missing", "main");
  commit(source, "missing", { "ocean.json": '{"worktreeSparsePatternsPath":"nowhere"}' });
  git(source, "switch", "-c", "sparse-invalid", "main");
  commit(source, "invalid", {
    "ocean.json": '{"worktreeSparsePatternsPath":"nowhere","scripts":[{"name":""}]}',
  });
  git(source, "switch", "main");
  git(work, "clone", "--bare", source, at("origin.git"));
  const repo = at("repo");
  git(work, "clone", at("origin.git"), repo);
  for (const branch of ["sparse", "sparse-missing", "sparse-invalid"]) {
    git(repo, "branch", "--no-track", branch, `origin/${branch}`);
  }
  git(repo, "branch", "existing");
  git(repo, "branch", "twice");
  git(repo, "tag", "twice");
  git(repo, "worktree", "add", "-b", "held", at("linked"));
  write(at("repo", "scratch", "notes.txt"), "untracked\n");
  NodeFS.mkdirSync(at("plain"));

  const child = at("child");
  NodeFS.mkdirSync(child);
  git(child, "init");
  commit(child, "child", { "child.txt": "child\n" });
  const parent = at("parent");
  NodeFS.mkdirSync(parent);
  git(parent, "init");
  commit(parent, "parent", { "parent.txt": "parent\n" });
  git(parent, "submodule", "add", child, "lib");
  git(parent, "commit", "-m", "add lib");

  const hooked = at("hooked");
  git(work, "clone", at("origin.git"), hooked);
  write(NodePath.join(hooked, ".git", "hooks", "post-checkout"), "#!/bin/sh\nexit 1\n");

  const other = at("other");
  git(work, "clone", at("origin.git"), other);
  write(at("outside", "precious.txt"), "precious\n");
}

/** Every file below a folder, links named but never followed. */
function tree(root: string, prefix = ""): string[] {
  if (!NodeFS.existsSync(root)) return [];
  const found: string[] = [];
  for (const entry of NodeFS.readdirSync(root, { withFileTypes: true })) {
    const name = `${prefix}${entry.name}`;
    const path = NodePath.join(root, entry.name);
    if (entry.isSymbolicLink()) found.push(`${name} -> link`);
    else if (entry.name === ".git") found.push(name);
    else if (entry.isDirectory()) found.push(`${name}/`, ...tree(path, `${name}/`));
    else found.push(`${name} ${NodeFS.statSync(path).size}`);
  }
  return found.toSorted();
}

const shim = NodePath.join(run, "shim");
NodeFS.mkdirSync(shim);
NodeChildProcess.execFileSync("rustc", [
  "-O",
  "-o",
  NodePath.join(shim, "git.exe"),
  NodePath.join(import.meta.dirname, "git-shim.rs"),
]);
const realGit = NodeChildProcess.execFileSync("where", ["git"], { encoding: "utf8" })
  .split(/\r?\n/)[0]!
  .trim();
const callLog = (kind: Kind) => NodePath.join(run, `git-calls-${kind}.jsonl`);
const defaultDir = (kind: Kind) =>
  kind === "node" ? NodePath.join(run, "node", "worktrees") : NodePath.join(run, "worktrees");

function normaliser(kind: Kind) {
  const spellings = (folder: string) => [folder, folder.replaceAll("\\", "/")];
  const text = (value: string) => {
    let out = value;
    for (const [folder, name] of [
      [defaultDir(kind), "<worktrees>"],
      [run, "<run>"],
    ] as const) {
      for (const spelling of spellings(folder)) out = out.replaceAll(spelling, name);
    }
    return out
      .replaceAll(/ocean-create-[0-9a-f-]{36}/g, "ocean-create-<id>")
      .replaceAll(/\.removing-[A-Za-z0-9]{6}/g, ".removing-<n>");
  };
  const normalise = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(normalise);
    if (typeof value === "string") return text(value);
    if (value === null || typeof value !== "object") return value;
    return Object.fromEntries(
      Object.entries(value as Json)
        .filter(([name]) => name !== "traceId" && name !== "cause")
        .map(([name, item]) => [name, normalise(item)] as const)
        .toSorted(([a], [b]) => a.localeCompare(b)),
    );
  };
  return { text, normalise };
}

/** The next side gets the same repositories at the same paths. */
async function moveAside(kind: Kind) {
  for (let attempt = 0; ; attempt++) {
    try {
      NodeFS.renameSync(work, `${work}-${kind}`);
      return;
    } catch (error) {
      // A Git the server started can outlive it for a moment.
      if (attempt === 100) throw error;
      await sleep(200);
    }
  }
}

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(work, { recursive: true });
  seed();
  const steps: Array<[string, unknown]> = [];
  const { text, normalise } = normaliser(kind);
  const record = (name: string, value: unknown) => steps.push([name, normalise(value)]);
  const server = await start(kind, 0, [], {
    PATH: `${shim};${process.env.PATH}`,
    GIT_SHIM_REAL: realGit,
    GIT_SHIM_LOG: callLog(kind),
  });
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const reply = await socket.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string; success?: Json };
      // A rejected payload differs only in its wording.
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
      return (result.success as { worktree?: { path: string } } | undefined)?.worktree?.path;
    };
    const local = (path: string | undefined) =>
      (path ?? "").replace("<worktrees>", defaultDir(kind)).replace("<run>", run);
    const records = (name: string, repo = at("repo")) => {
      // Git sorts by path, and the two default folders sort differently beside the others.
      const listed = git(repo, "worktree", "list", "--porcelain").trim().split("\n\n");
      record(`${name}: worktrees`, (normalise(listed) as string[]).toSorted());
      record(`${name}: branches`, git(repo, "branch", "-a", "-vv").split("\n"));
      record(
        `${name}: branch config`,
        NodeChildProcess.spawnSync("git", ["config", "--get-regexp", "^branch\\."], {
          cwd: repo,
          encoding: "utf8",
        }).stdout.split("\n"),
      );
    };
    const disk = (name: string) =>
      record(`${name}: on disk`, [...tree(defaultDir(kind)), ...tree(at("elsewhere"))]);
    const create = async (name: string, payload: Json) => {
      const made = await call(name, "vcs.createWorktree", {
        cwd: at("repo"),
        path: null,
        ...payload,
      });
      return local(made);
    };
    const remove = (name: string, path: string, more: Json = {}, cwd = at("repo")) =>
      call(name, "vcs.removeWorktree", { cwd, path, ...more });

    const topic = await create("new branch", {
      refName: "main",
      newRefName: "topic/one-with-a-rather-long-name",
      baseRefName: "main",
    });
    const tracked = await create("from a remote branch", {
      refName: "origin/remote-feature",
      newRefName: "mine",
      baseRefName: "origin/remote-feature",
    });
    const existing = await create("existing branch", { refName: "existing" });
    await create("branch and tag share a name", { refName: "twice", newRefName: "from-twice" });
    await create("branch held elsewhere", { refName: "held" });
    await create("new name taken", { refName: "main", newRefName: "mine" });
    await create("option-like ref", { refName: "--force" });
    await create("option-like new name", { refName: "main", newRefName: "-x" });
    await create("unknown ref", { refName: "nothing", newRefName: "from-nothing" });
    await create("blank ref", { refName: "  " });
    await create("no path field", { refName: "main", path: undefined });
    records("after branches");
    disk("after branches");

    await create("tracked subfolder", {
      cwd: at("repo", "pkg"),
      refName: "main",
      newRefName: "from-pkg",
    });
    await create("untracked subfolder", {
      cwd: at("repo", "scratch"),
      refName: "main",
      newRefName: "from-scratch",
    });
    await create("plain folder", { cwd: at("plain"), refName: "main", newRefName: "nope" });
    await create("given path", { refName: "main", newRefName: "at-path", path: "../nowhere" });
    const explicit = at("elsewhere", "explicit");
    git(at("repo"), "worktree", "add", "-b", "explicit", explicit, "main");
    await create("sparse", { refName: "sparse", newRefName: "sparse-copy" });
    await create("sparse without its file", { refName: "sparse-missing", newRefName: "nope2" });
    await create("sparse in an invalid file", { refName: "sparse-invalid", newRefName: "full" });
    await create("submodules", { cwd: at("parent"), refName: "main", newRefName: "with-lib" });
    await create("failing hook", { cwd: at("hooked"), refName: "main", newRefName: "hook" });
    records("after shapes");
    records("hooked", at("hooked"));
    records("parent", at("parent"));
    disk("after shapes");

    // A folder left behind does not block the name.
    await remove("remove for reuse", topic, { force: true });
    write(NodePath.join(topic, "stale.txt"), "stale\n");
    const second = await create("name taken by a folder", {
      refName: "topic/one-with-a-rather-long-name",
    });
    disk("after reuse");

    write(NodePath.join(existing, "file.txt"), "changed\n");
    await remove("modified without force", existing);
    git(existing, "checkout", "--", "file.txt");
    write(NodePath.join(existing, "new.txt"), "new\n");
    await remove("untracked without force", existing);
    git(at("repo"), "config", "status.showUntrackedFiles", "no");
    await remove("untracked hidden by config", existing);
    git(at("repo"), "config", "--unset", "status.showUntrackedFiles");
    await remove("force not a boolean", existing, { force: "yes" });
    git(at("repo"), "worktree", "lock", existing);
    await remove("locked", existing, { force: true });
    git(at("repo"), "worktree", "unlock", existing);
    git(at("repo"), "worktree", "lock", "--reason", "keeping this", existing);
    await remove("locked with a reason", existing);
    git(at("repo"), "worktree", "unlock", existing);
    git(
      at("repo"),
      "worktree",
      "lock",
      "--reason",
      "ocean-create-01234567-89ab-4def-8123-456789abcdef",
      existing,
    );
    await remove("locked by a creation", existing, { force: true });
    git(at("repo"), "worktree", "unlock", existing);
    disk("after refusals");

    await remove("not a worktree", at("plain"), { force: true });
    await remove("the main checkout", at("repo"), { force: true });
    await remove("another repository's worktree", existing, { force: true }, at("other"));
    await remove("another repository", at("other"), { force: true });
    await remove("missing path", at("nowhere"), { force: true });

    // A junction inside the worktree must go without touching what it points at.
    NodeFS.symlinkSync(at("outside"), NodePath.join(existing, "junction"), "junction");
    NodeFS.symlinkSync(at("outside"), NodePath.join(existing, "file-link"), "junction");
    await remove("untracked junction without force", existing);
    await remove("with a junction", existing, { force: true });
    record("outside after junction", tree(at("outside")));

    // The worktree itself reached through a junction.
    NodeFS.symlinkSync(tracked, at("alias"), "junction");
    await remove("through a junction", at("alias"));
    record("alias after", [NodeFS.existsSync(tracked), tree(at("alias"))]);

    await remove("relative path", "../elsewhere/explicit");
    record("explicit after", [NodeFS.existsSync(explicit)]);
    NodeFS.rmSync(second, { recursive: true, force: true });
    await remove("folder deleted by hand", second);
    records("after removals");
    disk("after removals");

    const submodule = `${defaultDir(kind)}/parent`;
    const lib = NodeFS.readdirSync(submodule).map((name) => NodePath.join(submodule, name))[0]!;
    await remove("with a submodule", lib, {}, at("parent"));
    await remove("with a submodule forced", lib, { force: true }, at("parent"));

    await call("chosen folder", "server.updateSettings", {
      patch: { worktreesDirectory: at("elsewhere"), worktreeSubmodules: "none" },
    });
    steps.pop();
    await create("in the chosen folder", { refName: "main", newRefName: "chosen" });
    await create("submodules off", { cwd: at("parent"), refName: "main", newRefName: "no-lib" });
    disk("chosen folder");

    const bound = await create("for a thread", { refName: "main", newRefName: "bound" });
    const owned = await create("for a project", { refName: "main", newRefName: "owned" });
    await call("project", "projects.mutate", {
      type: "project.create",
      commandId: "c-project",
      projectId: "p-repo",
      title: "Repo",
      workspaceRoot: at("repo"),
    });
    await call("inner project", "projects.mutate", {
      type: "project.create",
      commandId: "c-inner",
      projectId: "p-inner",
      title: "Inner",
      workspaceRoot: NodePath.join(owned, "pkg"),
    });
    steps.splice(-2);
    await socket.call("orchestration.launchThread", {
      commandId: "c-launch",
      threadId: "thread:bound",
      projectId: "p-repo",
      title: "Bound",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      workspaceStrategy: { type: "existing_worktree", worktreePath: bound, branch: "bound" },
      creationSource: "web",
    });
    await remove("used by a thread", bound, { force: true });
    await remove("used by a project", owned, { force: true });
    disk("in use");
    socket.close();
  } finally {
    await server.stop();
  }
  await moveAside(kind);
  return { steps, text };
}

const node = await scenario("node");
const rust = await scenario("rust");
let failed = 0;
for (let index = 0; index < Math.max(node.steps.length, rust.steps.length); index++) {
  const [name, expected] = node.steps[index] ?? ["missing", null];
  const actual = rust.steps[index]?.[1] ?? null;
  if (JSON.stringify(expected) === JSON.stringify(actual)) {
    console.log(
      args.includes("--show") ? `PASS ${name} ${JSON.stringify(actual)}` : `PASS ${name}`,
    );
  } else {
    failed++;
    console.log(
      `FAIL ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}

/** The settings each command was started with, one entry per distinct set. */
function gitCalls(kind: Kind, text: (value: string) => string) {
  const calls = new Map<string, Set<string>>();
  for (const line of NodeFS.readFileSync(callLog(kind), "utf8").split("\n").filter(Boolean)) {
    const call = JSON.parse(line) as { args: string[]; env: Record<string, string> };
    const home = kind === "node" ? NodePath.join(run, "node") : NodePath.join(run, "rust-state");
    const clean = (value: string) =>
      text(value)
        .replaceAll(text(home), "<home>")
        .replaceAll(/[^=" ]*[\\/]ocean-review-index-[^ ]*/g, "<review-index>")
        .replaceAll(/tmp_objdir-ocean-status-[A-Za-z0-9-]+/g, "tmp_objdir-ocean-status-<n>")
        // A background fetch's private folder has a random name.
        .replaceAll(/tmp_objdir-ocean-(?!status-)[A-Za-z0-9]+/g, "tmp_objdir-ocean-<n>");
    const command = call.args.map(clean).join(" ");
    const seen = calls.get(command) ?? new Set<string>();
    calls.set(command, seen);
    seen.add(
      JSON.stringify(
        Object.entries(call.env)
          .filter(([name]) => !name.startsWith("GIT_SHIM") && name !== "GIT_CEILING_DIRECTORIES")
          // The second index refresh runs on a copy only when the first one was
          // too quick, which is a matter of timing.
          .filter(([, value]) => !value.endsWith(".ocean-refresh"))
          .map(([name, value]) => `${name}=${clean(value)}`)
          .toSorted(),
      ),
    );
  }
  return calls;
}
const nodeCalls = gitCalls("node", node.text);
const rustCalls = gitCalls("rust", rust.text);
let unlike = 0;
for (const [command, seen] of rustCalls) {
  const expected = nodeCalls.get(command);
  const wrong = [...seen].filter((env) => !expected?.has(env));
  if (wrong.length === 0) continue;
  unlike++;
  console.log(`FAIL git ${command}`);
  if (!expected) console.log("  Node never runs this");
  else console.log(`  node=${[...expected][0]}\n  rust=${wrong[0]}`);
}
console.log(`\nGit commands: ${rustCalls.size - unlike} started alike, ${unlike} not.`);
console.log(`Worktree comparison: ${node.steps.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed + unlike > 0) process.exit(1);
