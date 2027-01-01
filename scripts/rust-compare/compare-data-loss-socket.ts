#!/usr/bin/env node
// Puts the Node server and the Rust server, one after the other on a rebuilt copy
// of the same repositories, through three ways of losing a person's Git data:
// clearing a missing worktree while another is on an unplugged drive, indexing
// packs while a repack is writing them, and a file rewind that fails halfway.
// A step fails when the two differ, and also when either loses something.
//
//   node scripts/rust-compare/compare-data-loss-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("data-loss");

const work = NodePath.join(run, "work");
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  '[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[protocol "file"]\n\tallow = always\n[submodule]\n\trecurse = true\n',
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

// What the stand-in agent does to the folder while its next turn runs.
const edits = NodePath.join(run, "edits.mjs");
NodeFS.writeFileSync(
  NodePath.join(run, "codex.mjs"),
  `import * as fs from "node:fs";
if (!process.argv.includes("exec") && !process.argv.includes("mcp")) {
  process.stdin.on("data", (chunk) => {
    if (!String(chunk).includes('"turn/start"') || !fs.existsSync(${JSON.stringify(edits)})) return;
    const source = fs.readFileSync(${JSON.stringify(edits)}, "utf8");
    fs.rmSync(${JSON.stringify(edits)});
    new Function("fs", source)(fs);
  });
}
await import(${JSON.stringify(`file:///${NodePath.join(import.meta.dirname, "fake-codex.mjs").replaceAll("\\", "/")}`)});
`,
);
const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(fake, `@echo off\r\nnode "${NodePath.join(run, "codex.mjs")}" %*\r\n`);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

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
// Git 2.53 and later repack a partial clone instead of writing a multi-pack
// index, so only an older one can be asked for an index without the pack.
const indexes =
  Number(
    /git version \d+\.(\d+)/.exec(
      NodeChildProcess.execFileSync(realGit, ["--version"], { encoding: "utf8" }),
    )?.[1],
  ) < 53;
// While this file names a commit, a restore from that commit fails.
const failingRestore = NodePath.join(run, "failing-restore");

let commitSecond = 1_700_000_000;
function tryGit(cwd: string, gitArgs: string[], input?: string) {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
    GIT_AUTHOR_DATE: `${commitSecond} +0000`,
    GIT_COMMITTER_DATE: `${commitSecond} +0000`,
  };
  return NodeChildProcess.spawnSync("git", gitArgs, {
    cwd,
    env,
    encoding: "utf8",
    ...(input === undefined ? {} : { input }),
  });
}
function git(cwd: string, ...gitArgs: string[]): string {
  const result = tryGit(cwd, gitArgs);
  if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}
function write(file: string, content: string) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
}
const at = (...parts: string[]) => NodePath.join(work, ...parts);
const inLinked = (name: string) => JSON.stringify(at("linked", name));

function seed() {
  commitSecond = 1_700_000_000;
  const lib = at("lib-source");
  write(NodePath.join(lib, "lib.txt"), "lib\n");
  git(lib, "init");
  git(lib, "add", "-A");
  git(lib, "commit", "-m", "lib");

  const source = at("source");
  write(NodePath.join(source, "a.txt"), "one\n");
  write(NodePath.join(source, "staged.txt"), "committed\n");
  git(source, "init");
  git(source, "submodule", "add", lib, "lib");
  git(source, "add", "-A");
  git(source, "commit", "-m", "one");
  git(work, "clone", "--bare", source, at("origin.git"));
  git(work, "clone", at("origin.git"), at("repo"));
  git(at("repo"), "config", "user.name", "Compare");
  git(at("repo"), "config", "user.email", "compare@example.invalid");
  git(at("repo"), "worktree", "add", "-b", "linked", at("linked"));
  git(at("linked"), "submodule", "update", "--init");

  git(at("repo"), "worktree", "add", "-b", "gone", at("gone"));
  git(at("repo"), "worktree", "add", "-b", "away", at("away"));

  // A partial clone that background fetches have filled with small packs.
  const partial = at("partial");
  git(work, "clone", at("origin.git"), partial);
  git(partial, "config", "remote.origin.promisor", "true");
  const folder = NodePath.join(partial, ".git", "objects", "pack");
  for (let index = 0; index < 52; index++) {
    const oid = tryGit(partial, ["hash-object", "-w", "--stdin"], `blob ${index}\n`).stdout.trim();
    tryGit(partial, ["pack-objects", "--quiet", NodePath.join(folder, "pack")], `${oid}\n`);
  }
  git(partial, "prune-packed");
}

/** A pack a running repack has written and not renamed yet. */
function writeTemporaryPack(partial: string) {
  const folder = NodePath.join(partial, ".git", "objects", "pack");
  const blob = tryGit(partial, ["hash-object", "-w", "--stdin"], "repacking\n").stdout.trim();
  const written = tryGit(
    partial,
    ["pack-objects", "--quiet", NodePath.join(folder, ".tmp-4711-pack")],
    `${blob}\n`,
  ).stdout.trim();
  git(partial, "prune-packed");
  const files = NodeFS.readdirSync(folder).filter((name) => name.includes(written));
  if (files.length === 0) throw new Error("no temporary pack was written");
  return { blob, files: files.map((name) => NodePath.join(folder, name)) };
}

interface Check {
  readonly name: string;
  readonly value: unknown;
  /** What the value is when nothing was lost. */
  readonly safe?: unknown;
}

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(work, { recursive: true });
  seed();
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0)).stop();
    NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
  }
  const checks: Check[] = [];
  const check = (name: string, value: unknown, safe?: unknown) =>
    checks.push(safe === undefined ? { name, value } : { name, value, safe });
  const server = await start(kind, 0, [], {
    GIT_CONFIG_GLOBAL: NodePath.join(run, "gitconfig"),
    GIT_CONFIG_NOSYSTEM: "1",
    PATH: `${shim};${process.env.PATH}`,
    GIT_SHIM_REAL: realGit,
    GIT_SHIM_LOG: NodePath.join(run, `git-calls-${kind}.jsonl`),
    GIT_SHIM_FAIL: failingRestore,
  });
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) =>
      outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
    const failureOf = (result: Json) => result.failure ?? "ok";

    // A drive that is away looks like a deleted folder.
    NodeFS.rmSync(at("gone"), { recursive: true, force: true });
    NodeFS.renameSync(at("away"), at("away-unplugged"));
    const remove = async (path: string) =>
      failureOf(await call("vcs.removeWorktree", { cwd: at("repo"), path }));
    check("remove a deleted worktree", await remove(at("gone")), "ok");
    check("remove a path that was never a worktree", await remove(at("nowhere")), "ok");
    const registered = git(at("repo"), "worktree", "list", "--porcelain");
    check("the deleted worktree is forgotten", !registered.includes("refs/heads/gone"), true);
    check("the unplugged worktree stays registered", registered.includes("refs/heads/away"), true);
    NodeFS.renameSync(at("away-unplugged"), at("away"));
    check("it works once the drive is back", tryGit(at("away"), ["status", "--short"]).status, 0);

    const temporary = writeTemporaryPack(at("partial"));
    const midx = at("partial", ".git", "objects", "pack", "multi-pack-index");
    check(
      "refresh the status of a partial clone",
      failureOf(await call("vcs.refreshStatus", { cwd: at("partial") })),
      "ok",
    );
    for (const deadline = Date.now() + 60_000; !NodeFS.existsSync(midx); await sleep(200)) {
      if (Date.now() > deadline) break;
    }
    check("its packs are indexed", NodeFS.existsSync(midx), indexes ? true : undefined);
    check(
      "the index leaves the running repack's pack out",
      !NodeFS.existsSync(midx) || !NodeFS.readFileSync(midx).includes(".tmp-4711"),
      true,
    );
    // The repack ends: its temporary files are gone.
    for (const file of temporary.files) NodeFS.rmSync(file, { force: true });
    const after = tryGit(at("partial"), ["multi-pack-index", "verify"]);
    check("the index is sound after the repack ends", after.status, 0);

    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "c-repo",
      projectId: "repo",
      title: "repo",
      workspaceRoot: at("repo"),
    });
    const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
    const projection = async () => {
      const reply = await socket.call("orchestration.getThreadProjection", {
        threadId: "thread:rewind",
      });
      return (reply.exit as { value: { thread: Json; runs: Json[]; checkpoints: Json[] } }).value;
    };
    const settled = async (turns: number) => {
      for (const deadline = Date.now() + 90_000; ; await sleep(200)) {
        const found = await projection();
        if (
          found.runs.filter((entry) => entry.status === "completed").length === turns &&
          found.checkpoints.filter((entry) => entry.appRunOrdinal !== null).length >= turns
        )
          return found;
        if (Date.now() > deadline) throw new Error(`turn ${turns}: ${JSON.stringify(found.runs)}`);
      }
    };
    NodeFS.writeFileSync(edits, `fs.writeFileSync(${inLinked("a.txt")}, "first turn\\n");`);
    await socket.call("orchestration.launchThread", {
      commandId: "c-launch",
      threadId: "thread:rewind",
      projectId: "repo",
      title: "rewind",
      modelSelection,
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: {
        type: "existing_worktree",
        worktreePath: at("linked"),
        branch: "linked",
      },
      creationSource: "web",
      initialMessage: { messageId: "message:1", text: "Go.", attachments: [] },
    });
    await settled(1);
    NodeFS.writeFileSync(
      edits,
      `fs.writeFileSync(${inLinked("a.txt")}, "second turn\\n"); fs.writeFileSync(${inLinked("lib/lib.txt")}, "second turn in lib\\n");`,
    );
    await socket.call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "c-turn-2",
      threadId: "thread:rewind",
      messageId: "message:2",
      text: "Go.",
      attachments: [],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    const before = await settled(2);
    const first = before.checkpoints.find((entry) => entry.appRunOrdinal === 1) as Json;
    await sleep(1_500);

    // The person stages a change and keeps editing: only the index holds it.
    const stage = (folder: string, file: string) => {
      write(NodePath.join(folder, file), "staged\n");
      git(folder, "add", file);
      write(NodePath.join(folder, file), "edited after staging\n");
    };
    stage(at("linked"), "staged.txt");
    stage(at("linked", "lib"), "lib.txt");
    write(at("linked", "intended.txt"), "not added yet\n");
    git(at("linked"), "add", "--intent-to-add", "intended.txt");
    const staging = () => ({
      index: git(at("linked"), "show", ":staged.txt"),
      submodule: git(at("linked", "lib"), "show", ":lib.txt"),
      status: git(at("linked"), "status", "--porcelain").split("\n"),
      files: ["a.txt", "staged.txt", "lib/lib.txt", "intended.txt"].map((name) =>
        NodeFS.existsSync(at("linked", name))
          ? NodeFS.readFileSync(at("linked", name), "utf8")
          : null,
      ),
    });
    // Ignored by rules that the undo takes away again: in no snapshot, so it must leave them.
    const ignored = ["notes.local", "kept-build/out.bin"];
    write(at("linked", ".gitignore"), "*.local\nkept-build/\n");
    for (const name of ignored) write(at("linked", name), `${name}\n`);
    const keptIgnored = () =>
      ignored.map((name) =>
        NodeFS.existsSync(at("linked", name))
          ? NodeFS.readFileSync(at("linked", name), "utf8")
          : null,
      );

    const rewind = (commandId: string) =>
      call("orchestration.dispatchCommand", {
        type: "checkpoint.rollback",
        commandId,
        threadId: "thread:rewind",
        scopeId: first.scopeId as string,
        checkpointId: first.id as string,
        restoreFiles: true,
      });
    const staged = staging();
    write(failingRestore, git(at("linked"), "rev-parse", first.ref as string).trim());
    check("ask to rewind", failureOf(await rewind("c-rewind")), "ok");
    let failure: unknown = null;
    // Node tries a rewind five times before it records the failure.
    for (const deadline = Date.now() + 240_000; !failure; await sleep(200)) {
      failure = (await projection()).thread.rollbackFailure ?? null;
      if (Date.now() > deadline) break;
    }
    await sleep(1_500);
    check("the rewind reports that it failed", failure !== null, true);
    check("why it failed", (failure as Json | null)?.message);
    const kept = staging();
    check("the staged change survives", kept.index, staged.index);
    check("the submodule's staged change survives", kept.submodule, staged.submodule);
    check("staging is as before", kept.status, staged.status);
    check("files are as before", kept.files, staged.files);

    NodeFS.rmSync(failingRestore);
    check("rewind again", failureOf(await rewind("c-rewind-2")), "ok");
    for (const deadline = Date.now() + 240_000; ; await sleep(200)) {
      const found = await projection();
      if (found.runs.some((entry) => entry.status === "rolled_back")) break;
      if (Date.now() > deadline) break;
    }
    await sleep(1_500);
    // A rewind that works sets the index to the commit, as before, and puts
    // each submodule back from its own snapshot under the same name.
    check("after a rewind that works", staging());
    check(
      "what was ignored when the undo started stays",
      keptIgnored(),
      ignored.map((name) => `${name}\n`),
    );
    socket.close();
  } finally {
    if (process.env.SHOW_SERVER) console.log(server.output().slice(-6000));
    await server.stop();
  }
  NodeFS.rmSync(failingRestore, { force: true });
  for (let attempt = 0; ; attempt++) {
    try {
      NodeFS.renameSync(work, `${work}-${kind}`);
      break;
    } catch (error) {
      // A program the server started can outlive it for a moment.
      if (attempt === 100) throw error;
      await sleep(200);
    }
  }
  return checks;
}

const node = await scenario("node");
const rust = await scenario("rust");
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const expected = node[index] ?? { name: "missing", value: null };
  const actual = rust[index]?.value ?? null;
  const json = (value: unknown) => JSON.stringify(value);
  const lost = (value: unknown) => "safe" in expected && json(value) !== json(expected.safe);
  if (json(expected.value) === json(actual) && !lost(actual)) {
    console.log(`PASS ${expected.name}${args.includes("--show") ? ` ${json(actual)}` : ""}`);
  } else {
    failed++;
    console.log(
      `FAIL ${expected.name}\n  node=${json(expected.value)}${lost(expected.value) ? " (lost)" : ""}\n  rust=${json(actual)}${lost(actual) ? " (lost)" : ""}`,
    );
  }
}
console.log(`\nData loss comparison: ${node.length - failed} passed, ${failed} failed.`);
if (args.includes("--keep")) console.log(`Kept ${run}`);
else NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
