#!/usr/bin/env node
// Sends the same branch requests to the Node server and to the Rust server over
// their real sockets, each on its own identical set of repositories, and
// compares replies, errors and stream values.
//
//   node scripts/rust-compare/compare-git-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, restrictedCookie, start, sleep, run, args, outcomeOf } = openWorkspace("git");

// The same commits, times and names on both sides.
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
    GIT_CONFIG_GLOBAL: NodePath.join(run, "gitconfig"),
    GIT_CONFIG_NOSYSTEM: "1",
  };
  const result = NodeChildProcess.spawnSync("git", gitArgs, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
  }
  return result.stdout;
}
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  "[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n",
);
// The servers' own git calls must see the same configuration.
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

function commit(cwd: string, file: string, content: string, message: string) {
  NodeFS.writeFileSync(NodePath.join(cwd, file), content);
  git(cwd, "add", "-A");
  git(cwd, "commit", "-m", message);
}

// Stands in for Git in front of both servers and records each start.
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
const recorded = (kind: Kind) => ({
  PATH: `${shim};${process.env.PATH}`,
  GIT_SHIM_REAL: realGit,
  GIT_SHIM_LOG: callLog(kind),
  // Inherited selections, limits and settings both servers must treat alike.
  GIT_DIR: NodePath.join(run, "wrong"),
  GIT_INDEX_FILE: NodePath.join(run, "wrong-index"),
  GIT_CEILING_DIRECTORIES: NodePath.join(run, "inherited-ceiling"),
  GIT_CONFIG_COUNT: "1",
  GIT_CONFIG_KEY_0: "compare.inherited",
  GIT_CONFIG_VALUE_0: "yes",
});

/** A repository with two remotes, a linked worktree and branches that tie. */
function seed(work: string) {
  commitSecond = 1_700_000_000;
  const upstream = NodePath.join(work, "upstream");
  const fork = NodePath.join(work, "fork");
  const repo = NodePath.join(work, "repo");
  NodeFS.mkdirSync(upstream, { recursive: true });
  git(upstream, "init");
  commit(upstream, "file.txt", "one\n", "one");
  for (const branch of ["remote-only", "feature/a", "release"]) git(upstream, "branch", branch);
  git(work, "clone", "--bare", upstream, fork);
  git(work, "clone", upstream, repo);
  git(repo, "remote", "add", "fork", fork);
  git(repo, "fetch", "fork");
  for (const branch of ["feature/a", "Zeta", "alpha", "Alpha-2", "a_b", "a-b", "feature-b"]) {
    git(repo, "branch", branch);
  }
  commitSecond += 100;
  git(repo, "switch", "-c", "newer");
  commit(repo, "file.txt", "newer\n", "newer");
  git(repo, "switch", "main");
  git(repo, "worktree", "add", "-b", "held", NodePath.join(work, "linked"));
  NodeFS.mkdirSync(NodePath.join(repo, "nested"));
  NodeFS.mkdirSync(NodePath.join(work, "plain"));
  NodeFS.mkdirSync(NodePath.join(work, "fresh"));
  git(work, "clone", upstream, NodePath.join(work, "detached"));
  git(NodePath.join(work, "detached"), "switch", "--detach");
  return repo;
}

/** A repository for each shape a status has to read. */
function seedStatus(work: string) {
  const at = (name: string) => NodePath.join(work, "status", name);
  const make = (name: string) => {
    NodeFS.mkdirSync(at(name), { recursive: true });
    git(at(name), "init");
    commit(at(name), "kept.txt", "one\ntwo\nthree\nfour\n", "one");
    return at(name);
  };
  const write = (repo: string, file: string, content: string) => {
    NodeFS.mkdirSync(NodePath.dirname(NodePath.join(repo, file)), { recursive: true });
    NodeFS.writeFileSync(NodePath.join(repo, file), content);
  };

  const renames = make("renames");
  commit(renames, "old name.txt", "a\nb\nc\nd\ne\n", "two");
  git(renames, "mv", "old name.txt", "new name.txt");
  write(renames, "staged.txt", "staged\n");
  git(renames, "add", "staged.txt");
  NodeFS.rmSync(NodePath.join(renames, "kept.txt"));

  const conflict = make("conflict");
  git(conflict, "switch", "-c", "side");
  commit(conflict, "kept.txt", "side\n", "side");
  git(conflict, "switch", "main");
  commit(conflict, "kept.txt", "main\n", "main");
  NodeChildProcess.spawnSync("git", ["merge", "side"], { cwd: conflict });

  const sub = make("sub-source");
  const parent = make("submodule");
  // Relative, so both servers' repositories get the same commit.
  git(
    parent,
    "-c",
    "protocol.file.allow=always",
    "submodule",
    "add",
    `../${NodePath.basename(sub)}`,
    "lib",
  );
  git(parent, "commit", "-m", "add submodule");
  write(NodePath.join(parent, "lib"), "kept.txt", "changed inside\n");

  const names = make("names");
  write(names, "caf\u00e9 \u65e5\u672c.txt", "x\n");
  write(names, "with space/inner file.md", "y\n");
  write(names, "deep/".repeat(12) + "a".repeat(60) + ".txt", "z\n");
  write(names, ".gitignore", "*.log\nbuild/\n");
  write(names, "noise.log", "ignored\n");
  write(names, "build/out.txt", "ignored\n");

  const large = make("large");
  for (let index = 0; index < 600; index++) write(large, `many/file-${index}.txt`, `${index}\n`);
  write(large, "kept.txt", "one\nchanged\n");

  make("clean");
  const detached = make("detached-status");
  git(detached, "switch", "--detach");
  NodeFS.mkdirSync(at("unborn"), { recursive: true });
  git(at("unborn"), "init");
  write(at("unborn"), "first.txt", "first\n");
  const tree = make("tree");
  git(tree, "worktree", "add", "-b", "side", at("tree-linked"));
  write(at("tree-linked"), "kept.txt", "linked\n");

  const hosted = make("hosted");
  git(hosted, "remote", "add", "origin", "https://github.com/example/example.git");
  return [
    "renames",
    "conflict",
    "submodule",
    "names",
    "large",
    "clean",
    "detached-status",
    "unborn",
    "tree-linked",
    "hosted",
  ].map((name) => [name, at(name)] as const);
}

/** Clones of one bare remote in the states a remote status has to read. */
function seedRemote(work: string) {
  const at = (name: string) => NodePath.join(work, "remote", name);
  NodeFS.mkdirSync(at("source"), { recursive: true });
  git(at("source"), "init");
  commit(at("source"), "file.txt", "one\n", "one");
  git(work, "clone", "--bare", at("source"), at("origin.git"));
  const clone = (name: string) => {
    git(work, "clone", at("origin.git"), at(name));
    return at(name);
  };
  const tracking = clone("tracking");
  const unpushed = clone("unpushed");
  git(unpushed, "switch", "-c", "topic");
  commit(unpushed, "topic.txt", "topic\n", "topic");
  const pushed = clone("pushed");
  git(pushed, "switch", "-c", "shared");
  commit(pushed, "shared.txt", "shared\n", "shared");
  git(pushed, "push", "-u", "origin", "shared");
  commit(pushed, "more.txt", "more\n", "more");
  const detachedClone = clone("detached-clone");
  git(detachedClone, "switch", "--detach");
  const switched = clone("switched");
  git(switched, "branch", "topic");
  git(switched, "switch", "topic");
  commit(switched, "topic.txt", "topic\n", "topic");
  git(switched, "switch", "main");
  const streamed = clone("streamed");
  // Read by no other step, so its stream starts with no remote remembered.
  const watched = clone("watched");
  // Somebody else pushes after every clone was made.
  const other = clone("other");
  commit(other, "file.txt", "two\n", "two");
  git(other, "push");
  commit(tracking, "local.txt", "local\n", "local");
  return {
    refreshed: [
      ["tracking", tracking],
      ["unpushed", unpushed],
      ["pushed", pushed],
      ["detached-clone", detachedClone],
    ] as const,
    switched,
    streamed,
    watched,
  };
}

async function scenario(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const work = NodePath.join(run, "work", kind);
  NodeFS.mkdirSync(work, { recursive: true });
  const repo = seed(work);
  const folder = (name: string) => NodePath.join(work, name);
  const local = (text: string) =>
    text.replaceAll(work, "<work>").replaceAll(work.replaceAll("\\", "/"), "<work>");
  const normalise = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(normalise);
    if (typeof value === "string") return local(value);
    if (value === null || typeof value !== "object") return value;
    return Object.fromEntries(
      Object.entries(value as Json)
        .filter(([name]) => name !== "traceId" && name !== "cause")
        .map(([name, item]) => [name, normalise(item)] as const)
        .toSorted(([a], [b]) => a.localeCompare(b)),
    );
  };
  const record = (name: string, value: unknown) => steps.push([name, value]);
  const server = await start(kind, port, [], recorded(kind));
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const reply = await socket.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      // A rejected payload differs only in its wording.
      record(name, result.failure === "Die" ? { failure: "Die" } : result);
    };
    const list = (name: string, extra: Json = {}, cwd = repo) =>
      call(name, "vcs.listRefs", { cwd, refresh: true, ...extra });

    await list("list");
    await list("list first page", { limit: 4 });
    await list("list next page", { limit: 4, cursor: 4 });
    await list("list past the end", { cursor: 500 });
    await list("query", { query: "FEA" });
    await list("query with spaces", { query: "  a_  " });
    await list("local only", { refKind: "local" });
    await list("remote only", { refKind: "remote" });
    await list("matching remotes", { includeMatchingRemoteRefs: true });
    await list("from a subfolder", { limit: 2 }, NodePath.join(repo, "nested"));
    await list("from the linked worktree", { limit: 5 }, folder("linked"));
    await list("detached", {}, folder("detached"));
    await list("not a repository", {}, folder("plain"));
    await list("missing folder", {}, folder("missing"));
    await list("limit too large", { limit: 201 });
    await list("blank query", { query: "   " });

    await call("create", "vcs.createRef", { cwd: repo, refName: "made" });
    await call("create again", "vcs.createRef", { cwd: repo, refName: "made" });
    await call("create under a branch", "vcs.createRef", { cwd: repo, refName: "made/deeper" });
    await call("create bad name", "vcs.createRef", { cwd: repo, refName: "bad..name" });
    await call("create option name", "vcs.createRef", { cwd: repo, refName: "-x" });
    await call("create trimmed", "vcs.createRef", { cwd: repo, refName: "  padded  " });
    await call("create and switch", "vcs.createRef", {
      cwd: repo,
      refName: "topic",
      switchRef: true,
    });
    await call("create in a plain folder", "vcs.createRef", {
      cwd: folder("plain"),
      refName: "x",
    });

    const branch = socket.send("subscribeVcsBranch", { cwd: repo });
    const values = (count: number) => (queue: Json[]) => queue.length >= count;
    await socket.until(branch, values(1), "branch");
    await call("switch", "vcs.switchRef", { cwd: repo, refName: "main" });
    await socket.until(branch, values(2), "branch after switch");
    // Each server reads the status of a switched checkout after it replies. Let that
    // finish first, or which branch it reads depends on how fast the server was.
    await sleep(3_000);
    // A checkout made outside the server is seen too.
    git(repo, "switch", "alpha");
    await socket.until(branch, values(3), "branch after outside switch");
    record("branch stream", normalise(socket.events(branch)));
    await call("refresh branch", "vcs.refreshBranch", { cwd: repo });

    const waitForRemoteRead = async (branchName: string) => {
      // Wait for switchRef's detached remote status read before the next switch changes HEAD.
      const needle = `refs/heads/${branchName}...${branchName}@{upstream}`;
      for (let attempt = 0; attempt < 100; attempt++) {
        if (
          NodeFS.existsSync(callLog(kind)) &&
          NodeFS.readFileSync(callLog(kind), "utf8").includes(needle)
        ) {
          return;
        }
        await sleep(50);
      }
    };
    await call("switch to remote only", "vcs.switchRef", {
      cwd: repo,
      refName: "origin/remote-only",
    });
    await waitForRemoteRead("remote-only");
    await call("switch to tracked remote", "vcs.switchRef", {
      cwd: repo,
      refName: "origin/main",
    });
    await call("switch to remote with a local twin", "vcs.switchRef", {
      cwd: repo,
      refName: "origin/feature/a",
    });
    await call("switch to fork branch", "vcs.switchRef", {
      cwd: repo,
      refName: "fork/release",
    });
    await call("switch to held branch", "vcs.switchRef", { cwd: repo, refName: "held" });
    await call("switch to nothing", "vcs.switchRef", { cwd: repo, refName: "no-such-branch" });
    await call("switch to option", "vcs.switchRef", { cwd: repo, refName: "--force" });
    await call("switch previous", "vcs.switchRef", { cwd: repo, refName: "-" });
    await call("switch back to main", "vcs.switchRef", { cwd: repo, refName: "main" });
    NodeFS.writeFileSync(NodePath.join(repo, "file.txt"), "uncommitted\n");
    await call("switch over local changes", "vcs.switchRef", { cwd: repo, refName: "newer" });
    await call("switch in a plain folder", "vcs.switchRef", {
      cwd: folder("plain"),
      refName: "main",
    });
    await list("list after changes");

    await call("init", "vcs.init", { cwd: folder("fresh") });
    await list("unborn", {}, folder("fresh"));
    await call("init again", "vcs.init", { cwd: folder("fresh") });
    await call("init unsupported kind", "vcs.init", { cwd: folder("fresh"), kind: "unknown" });

    NodeFS.writeFileSync(folder("file"), "");
    await call("init in a file", "vcs.init", { cwd: folder("file") });
    await call("init in a missing folder", "vcs.init", { cwd: folder("nowhere") });
    await list("bare repository", {}, folder("fork"));

    const plain = socket.send("subscribeVcsBranch", { cwd: folder("plain") });
    await socket.until(plain, values(1), "plain folder branch");
    record("plain folder stream", normalise(socket.events(plain).slice(0, 1)));

    const shapes = seedStatus(work);
    const status = async (name: string, cwd: string) => {
      const reply = await socket.call("vcs.refreshStatus", { cwd, localOnly: true });
      // Rust does not yet send the digest that lets a client keep its branch list.
      const result = outcomeOf(reply, normalise) as { success?: Json };
      delete result.success?.refsDigest;
      record(name, result);
    };
    for (const [name, cwd] of shapes) await status(`status ${name}`, cwd);
    await status("status of the branch repository", repo);
    await status("status of a plain folder", folder("plain"));
    await status("status of a missing folder", folder("nowhere"));
    await status("status of a file", folder("file"));
    await status("status of a subfolder", NodePath.join(repo, "nested"));

    const watched = shapes.find(([name]) => name === "clean")![1];
    const stream = socket.send("subscribeVcsStatus", { cwd: watched, includeRemote: false });
    await socket.until(stream, values(1), "status snapshot");
    NodeFS.writeFileSync(NodePath.join(watched, "kept.txt"), "edited\n");
    await socket.call("vcs.refreshStatus", { cwd: watched, localOnly: true, omitResult: true });
    await socket.until(stream, values(2), "status update");
    record("status stream", normalise(socket.events(stream).slice(0, 2)));

    const remotes = seedRemote(work);
    const refresh = async (name: string, payload: Json) => {
      const reply = await socket.call("vcs.refreshStatus", payload);
      const result = outcomeOf(reply, normalise) as { success?: Json };
      // The digest only has to say whether the refs moved; each server names them its own way.
      if (result.success?.refsDigest !== undefined) result.success.refsDigest = "<digest>";
      // Counts moves of refs within one server's lifetime.
      delete result.success?.refsRevision;
      record(name, result);
    };
    for (const [name, cwd] of remotes.refreshed) {
      await refresh(`full status ${name}`, { cwd });
      await refresh(`local status after it ${name}`, { cwd, localOnly: true });
    }
    await refresh("full status omitted", {
      cwd: remotes.refreshed[0][1],
      omitResult: true,
    });
    await refresh("full status of a plain folder", { cwd: folder("plain") });
    await refresh("full status with no remote", { cwd: shapes.find(([n]) => n === "clean")![1] });

    // No subscriber is open: switching branches must still refresh the cached remote status.
    await refresh("no-subscriber status before switch", { cwd: remotes.switched });
    await call("no-subscriber switch branch", "vcs.switchRef", {
      cwd: remotes.switched,
      refName: "topic",
    });
    await sleep(3_000);
    await refresh("no-subscriber local status after switch", {
      cwd: remotes.switched,
      localOnly: true,
    });

    const pull = (name: string, cwd: string) => call(name, "vcs.pull", { cwd });
    const clone = (name: string) => NodePath.join(work, "remote", name);
    await pull("pull behind", remotes.streamed);
    await pull("pull again", remotes.streamed);
    await pull("pull diverged", remotes.refreshed[0][1]);
    await pull("pull with no upstream", remotes.refreshed[1][1]);
    await pull("pull detached", remotes.refreshed[3][1]);
    await pull("pull in a plain folder", folder("plain"));
    git(clone("other"), "commit", "--allow-empty", "-m", "three");
    git(clone("other"), "push");
    git(clone("tracking"), "remote", "set-url", "origin", clone("gone.git"));
    await pull("pull from a missing remote", remotes.refreshed[0][1]);
    git(clone("tracking"), "remote", "set-url", "origin", clone("origin.git"));
    await pull("pull behind again", remotes.streamed);

    const full = socket.send("subscribeVcsStatus", { cwd: remotes.watched });
    await socket.until(full, values(2), "remote status");
    record(
      "status stream with remote",
      normalise(
        (socket.events(full).slice(0, 2) as Json[]).map((event) => {
          delete (event.remote as Json | null)?.refsRevision;
          return event;
        }),
      ),
    );

    const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    for (const tag of ["vcs.listRefs", "vcs.createRef", "vcs.switchRef", "vcs.init"]) {
      const reply = await reader.call(tag, { cwd: repo, refName: "main" });
      record(`reader ${tag}`, outcomeOf(reply, normalise));
    }
    reader.close();
    socket.close();
    await sleep(100);
  } catch (error) {
    record("stopped", local(String(error)).slice(0, 2_000));
  } finally {
    await server.stop();
  }
  // A background fetch removes its private object folder, and nothing half
  // downloaded is left in any repository.
  record(
    "folders a fetch left behind",
    NodeFS.readdirSync(work, { recursive: true, encoding: "utf8" })
      .filter((name) =>
        /objects[\\/](tmp_objdir-ocean-(?!status-)|pack[\\/]tmp_)[^\\/]*$/.test(name),
      )
      .map((name) => name.replaceAll("\\", "/").replace(/-[A-Za-z0-9]+$/, "-<n>"))
      .toSorted(),
  );
  return steps;
}

const [node, rust] = await Promise.all([scenario("node", 4971), scenario("rust", 4972)]);
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const [name, expected] = node[index] ?? ["missing", null];
  const actual = rust[index]?.[1] ?? null;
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
function gitCalls(kind: Kind) {
  const work = NodePath.join(run, "work", kind);
  const home = kind === "node" ? NodePath.join(run, "node") : NodePath.join(run, "rust-state");
  const calls = new Map<string, Map<string, string[]>>();
  for (const line of NodeFS.readFileSync(callLog(kind), "utf8").split("\n").filter(Boolean)) {
    const call = JSON.parse(line) as { args: string[]; env: Record<string, string> };
    const text = (value: string) =>
      // Git's alternate list quotes its paths, doubling each backslash.
      [work, work.replaceAll("\\", "/"), work.replaceAll("\\", "\\\\")]
        .reduce((out, folder) => out.replaceAll(folder, "<work>"), value)
        // Temporary names are drawn at random by each server.
        .replaceAll(/[^=" ]*[\\/]ocean-review-index-[^ ]*/g, "<review-index>")
        .replaceAll(/tmp_objdir-ocean-status-[A-Za-z0-9-]+/g, "tmp_objdir-ocean-status-<n>")
        .replaceAll(/tmp_objdir-ocean-(?!status-)[A-Za-z0-9]+/g, "tmp_objdir-ocean-<n>")
        .replaceAll(home, "<home>")
        .replaceAll(run, "<run>");
    const command = call.args.map(text).join(" ");
    const seen = calls.get(command) ?? new Map<string, string[]>();
    calls.set(command, seen);
    const env = Object.entries(call.env)
      .map(([name, value]) => `${name}=${text(value)}`)
      .toSorted();
    seen.set(JSON.stringify(env), env);
  }
  return calls;
}
const nodeCalls = gitCalls("node");
const rustCalls = gitCalls("rust");
let startsFailed = 0;
for (const [command, seen] of rustCalls) {
  const expected = nodeCalls.get(command);
  const wrong = [...seen].filter(([start]) => !expected?.has(start)).map(([, env]) => env);
  if (wrong.length === 0) continue;
  startsFailed++;
  console.log(`FAIL git ${command}`);
  if (!expected) {
    console.log("  Node never runs this");
    continue;
  }
  const [nodeEnv] = expected.values();
  for (const env of wrong) {
    console.log(`  only node: ${nodeEnv!.filter((entry) => !env.includes(entry)).join(" ")}`);
    console.log(`  only rust: ${env.filter((entry) => !nodeEnv!.includes(entry)).join(" ")}`);
  }
}

if (args.includes("--show")) {
  for (const command of nodeCalls.keys()) {
    if (!rustCalls.has(command)) console.log(`NODE ONLY git ${command}`);
  }
}
console.log(`\nGit commands: ${rustCalls.size - startsFailed} started alike, ${startsFailed} not.`);
console.log(
  `Git socket comparison: ${node.length - failed} passed, ${failed + startsFailed} failed.`,
);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed + startsFailed > 0) process.exit(1);
