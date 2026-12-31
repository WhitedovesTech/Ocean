#!/usr/bin/env node
// Lets the Node server and the Rust server finish removals that could not be
// done at once, and compares what is left: a deleted chat whose agent session
// is still live, and a worktree whose Git metadata cannot be deleted yet. A
// step fails when the two differ, and also when either removed something it
// had to keep or kept something that had to go. The agent is the scripted
// stand-in.
//
//   node scripts/rust-compare/compare-cleanup-recovery-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, outcomeOf } = openWorkspace("cleanup-recovery");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const providers = { codex: { binaryPath: fake }, claudeAgent: { enabled: false } };
const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
const rules = {
  worktreeKeepWhen: "uncommitted-changes",
  worktreeAfterDays: null,
  worktreeSettledAfterDays: null,
  worktreeOnMerge: false,
  worktreeOnDelete: true,
  worktreeUnchanged: false,
};

const baseOf = (kind: Kind) => NodePath.join(run, kind);
const stateOf = (kind: Kind) => NodePath.join(baseOf(kind), "userdata");
const flags = (kind: Kind) => (kind === "rust" ? ["--state-dir", stateOf(kind)] : []);
const git = (cwd: string, ...args: string[]) =>
  NodeChildProcess.execFileSync(
    "git",
    [
      "-c",
      "user.name=Compare",
      "-c",
      "user.email=compare@example.invalid",
      "-c",
      "core.autocrlf=false",
      ...args,
    ],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  ).trim();

async function side(kind: Kind) {
  const state = stateOf(kind);
  NodeFS.mkdirSync(NodePath.dirname(state), { recursive: true });
  // The Rust server makes its state folder itself and refuses one in use.
  if (kind === "rust") await (await start(kind, 0, flags(kind))).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({ providers, storageCleanup: rules }),
  );

  const repo = NodePath.join(run, "work", kind, "repo");
  NodeFS.mkdirSync(repo, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(repo, "a.txt"), "one\n");
  git(repo, "init", "-q", "-b", "main");
  git(repo, "add", "-A");
  git(repo, "commit", "-q", "-m", "one");
  const managed = NodePath.join(baseOf(kind), "worktrees", "repo");
  const paths = Object.fromEntries(
    ["session", "left", "taken"].map((name) => {
      const path = NodePath.join(managed, name);
      git(repo, "worktree", "add", "-q", "-b", `wt/${name}`, path, "main");
      return [name, path];
    }),
  ) as Record<"session" | "left" | "taken", string>;
  const admin = (name: string) => NodePath.join(repo, ".git", "worktrees", name);
  const recorded = () => {
    const file = NodePath.join(state, "storage-cleanup-leftovers.json");
    if (!NodeFS.existsSync(file)) return [];
    const records = JSON.parse(NodeFS.readFileSync(file, "utf8")) as Array<{ adminDir: string }>;
    return records.map((record) => NodePath.basename(record.adminDir)).toSorted();
  };

  const seen: Record<string, unknown> = {};
  const unsafe: string[] = [];
  const expect = (name: string, value: unknown, wanted: unknown) => {
    seen[name] = value;
    if (JSON.stringify(value) !== JSON.stringify(wanted)) {
      unsafe.push(`${name}: ${JSON.stringify(value)}`);
    }
  };
  const until = async (done: () => boolean, wait = 90_000) => {
    for (const deadline = Date.now() + wait; !done() && Date.now() < deadline;) await sleep(500);
  };
  const server = await start(kind, 0, flags(kind));
  // A process in a folder keeps Windows from deleting it.
  const holders: NodeChildProcess.ChildProcess[] = [];
  try {
    const socket = await connect(server);
    const dispatch = async (command: Json) => {
      const reply = outcomeOf(
        await socket.call("orchestration.dispatchCommand", command),
        (value) => value,
      ) as { failure?: unknown };
      if (reply.failure !== undefined) {
        throw new Error(`${kind} ${JSON.stringify(command)}: ${JSON.stringify(reply.failure)}`);
      }
    };
    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "project",
      projectId: "repo",
      title: "repo",
      workspaceRoot: repo,
    });
    for (const [name, path] of Object.entries(paths)) {
      await dispatch({
        type: "thread.create",
        createdBy: "user",
        creationSource: "web",
        commandId: `create-${name}`,
        threadId: name,
        projectId: "repo",
        title: name,
        modelSelection,
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: `wt/${name}`,
        worktreePath: path,
      });
    }
    const remove = (name: string) =>
      dispatch({ type: "thread.delete", commandId: `delete-${name}`, threadId: name });

    // Deleted in the middle of a turn. The agent process is shared and lives
    // on in this folder, so the pass the deletion starts keeps it; only the
    // session's end can start the one that removes it.
    await dispatch({
      type: "message.dispatch",
      commandId: "run",
      threadId: "session",
      messageId: "m-run",
      text: "keep this turn open, then exit",
      attachments: [],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    await sleep(8_000);
    await remove("session");
    await sleep(6_000);
    expect("kept while the agent lives", NodeFS.existsSync(paths.session), true);
    await until(() => !NodeFS.existsSync(paths.session));
    expect("stayed after the agent ended", NodeFS.existsSync(paths.session), false);

    for (const name of ["left", "taken"] as const) {
      holders.push(
        NodeChildProcess.spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], {
          cwd: admin(name),
          stdio: "ignore",
        }),
      );
    }
    await sleep(1_000);
    await remove("left");
    await remove("taken");
    await until(() => recorded().length === 2);
    await sleep(3_000);
    expect("checkouts left", [paths.left, paths.taken].filter(NodeFS.existsSync).length, 0);
    expect("leftovers written down", recorded(), ["left", "taken"]);

    for (const holder of holders) holder.kill();
    await sleep(2_000);
    // A newer worktree takes the name of one leftover.
    NodeFS.rmSync(admin("taken"), { recursive: true, force: true });
    const newer = NodePath.join(managed, "elsewhere", "taken");
    git(repo, "worktree", "add", "-q", "-b", "wt/newer", newer, "main");
    const pass = socket.send("server.runStorageCleanup", {});
    await socket.until(pass, (queue) => queue.length > 0, "a cleanup pass", 240_000);
    await sleep(2_000);
    expect("the free leftover stayed", NodeFS.existsSync(admin("left")), false);
    expect("the taken name is still there", NodeFS.existsSync(admin("taken")), true);
    expect("the newer worktree works", git(newer, "rev-parse", "--abbrev-ref", "HEAD"), "wt/newer");
    seen["leftovers still written down"] = recorded();
    socket.close();
  } finally {
    for (const holder of holders) holder.kill();
    if (process.env.DEBUG_CLEANUP) console.log(server.output().slice(-3000));
    await server.stop();
  }
  return { seen, unsafe };
}

const node = await side("node");
const rust = await side("rust");
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node.seen), ...Object.keys(rust.seen)])) {
  const [left, right] = [JSON.stringify(node.seen[name]), JSON.stringify(rust.seen[name])];
  if (left === right) passed += 1;
  else {
    failed += 1;
    console.log(`DIFFER  ${name}\n  node=${left}\n  rust=${right}`);
  }
}
for (const [kind, result] of [
  ["node", node],
  ["rust", rust],
] as const) {
  for (const problem of result.unsafe) {
    failed += 1;
    console.log(`UNSAFE  ${kind}: ${problem}`);
  }
}
console.log(`Cleanup recovery socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
