#!/usr/bin/env node
// Lets the Node server and the Rust server remove task folders and worktrees,
// and compares what ran and what is left: the project's `remove` layout command
// (approved or not, failing, or from a session that may not run it), a failed
// launch rolled back, access lowered while a command waits its turn, and
// junctions inside checkouts, whose targets must never be touched.
//
//   node scripts/rust-compare/compare-task-folder-removal-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";

const workspace = openWorkspace("task-folder-removal");
const { sleep, run, connect, restrictedCookie, outcomeOf } = workspace;
const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
const slashed = (path: string) => path.replaceAll("\\", "/");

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
const write = (file: string, content: string) => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
};
function repository(folder: string) {
  write(NodePath.join(folder, "a.txt"), "one\n");
  write(NodePath.join(folder, ".gitignore"), "linked\n");
  git(folder, "init", "-q", "-b", "main");
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "one");
  return folder;
}

// Behaviour is switched by files beside the scripts, so the approved text stays.
const CREATE = `const fs = require("node:fs");
const cp = require("node:child_process");
const path = require("node:path");
const flag = (name) => fs.existsSync(path.join(__dirname, name));
const project = process.env.OCEAN_WORKTREE_PROJECT_PATH;
const branch = process.env.OCEAN_WORKTREE_BRANCH;
fs.appendFileSync(path.join(__dirname, "create.log"), branch + "\\n");
if (flag("slow")) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 12000);
if (flag("chatty")) process.stdout.write("x".repeat(400000));
fs.mkdirSync(project, { recursive: true });
for (const repo of process.env.OCEAN_WORKTREE_REPOSITORIES.split(/\\r?\\n/).filter(Boolean)) {
  const dest = path.join(project, path.basename(repo));
  cp.execFileSync("git", ["worktree", "add", "-q", "-b", branch, dest, "HEAD"], { cwd: repo });
  fs.symlinkSync(path.join(__dirname, "precious"), path.join(dest, "linked"), "junction");
}
if (flag("create-fails")) process.exit(1);
`;
const REMOVE = `const fs = require("node:fs");
const path = require("node:path");
const project = process.env.OCEAN_WORKTREE_PROJECT_PATH;
fs.appendFileSync(path.join(__dirname, "remove.log"), JSON.stringify({
  branch: process.env.OCEAN_WORKTREE_BRANCH,
  checkout: fs.existsSync(path.join(project, "api", "a.txt")),
}) + "\\n");
if (fs.existsSync(path.join(__dirname, "remove-fails"))) process.exit(1);
`;

async function side(kind: Kind) {
  const base = NodePath.join(run, kind + "-files");
  const lay = NodePath.join(base, "lay");
  const api = repository(NodePath.join(lay, "api"));
  const plain = repository(NodePath.join(base, "plain"));
  const precious = NodePath.join(base, "precious", "keep.txt");
  write(precious, "mine\n");
  write(NodePath.join(base, "create.cjs"), CREATE);
  write(NodePath.join(base, "remove.cjs"), REMOVE);
  const command = (name: string) => `node "${slashed(NodePath.join(base, name))}"`;
  const create = command("create.cjs");
  const removal = command("remove.cjs");
  write(
    NodePath.join(lay, "ocean.json"),
    JSON.stringify({ worktreeLayout: { create, remove: removal } }),
  );
  const flag = (name: string, on: boolean) =>
    on ? write(NodePath.join(base, name), "") : NodeFS.rmSync(NodePath.join(base, name));

  const agent = await openAgent(workspace, kind, {
    threads: ["full"],
    held: ["full"],
    project: plain,
  });
  const seen: Record<string, unknown> = {};
  const unsafe: string[] = [];
  const tidy = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null, (key, part: unknown) => (key === "cause" ? undefined : part))
        .replaceAll(JSON.stringify(base).slice(1, -1), "<base>")
        .replaceAll(slashed(base), "<base>")
        .replaceAll(JSON.stringify(run).slice(1, -1), "<run>")
        .replaceAll(slashed(run), "<run>")
        // A task folder's name ends in a random id.
        .replaceAll(/-[0-9a-f]{16}/g, "-<id>")
        // Each server picks its own folder names under its own worktrees folder.
        .replaceAll(
          /<run>[\\/]+(node|rust-state)?[\\/]*(userdata[\\/]+)?worktrees/g,
          "<worktrees>",
        ),
    );
  const lines = (name: string) => {
    const file = NodePath.join(base, name);
    if (!NodeFS.existsSync(file)) return [];
    const found = NodeFS.readFileSync(file, "utf8").split("\n").filter(Boolean);
    NodeFS.rmSync(file);
    return found;
  };
  const branches = () => git(api, "branch", "--format=%(refname:short)").split("\n").toSorted();

  try {
    await agent.call("projects.mutate", {
      type: "project.create",
      commandId: "lay",
      projectId: "lay",
      title: "lay",
      workspaceRoot: lay,
    });
    const approve = (kindOf: string, text: string) =>
      agent.call("workspace.approveLayoutCommands", {
        projectId: "lay",
        approvals: [{ kind: kindOf, command: text }],
      });
    await approve("create", create);

    const thread = async (id: string) =>
      (
        (await agent.call("orchestration.getThreadProjection", { threadId: id })) as {
          success?: {
            thread: { worktreePath: string | null };
            runs: Array<{ status: string }>;
            turnItems: Array<{ type: string; failure?: { message: string } }>;
          };
        }
      ).success;
    const settled = async (id: string) => {
      for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(200)) {
        const found = await thread(id);
        const status = found?.runs[0]?.status;
        if (status === "completed" || status === "failed") return found!;
      }
      throw new Error(`${kind}: ${id} never settled`);
    };
    const launch = async (id: string) => {
      const reply = await agent.call("orchestration.launchThread", {
        commandId: `launch-${id}`,
        threadId: id,
        projectId: "lay",
        title: id,
        modelSelection,
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "worktree", baseRef: "HEAD", branch: `b/${id}` },
        initialMessage: { messageId: `m-${id}`, text: "hello", attachments: [] },
        creationSource: "web",
      });
      const found = await settled(id).catch((error: unknown) => {
        throw new Error(`${String(error)}: ${JSON.stringify(reply).slice(0, 800)}`);
      });
      return { path: found.thread.worktreePath, status: found.runs[0]!.status };
    };
    const drop = async (id: string) => {
      // The turn's snapshot and status follow the run by a few seconds, and Git
      // running in a checkout keeps Windows from removing it.
      await sleep(8_000);
      await agent.call("orchestration.dispatchCommand", {
        type: "thread.delete",
        commandId: `delete-${id}`,
        threadId: id,
      });
      await sleep(2_000);
    };
    /** What one removal answered, ran and left. */
    const remove = async (
      name: string,
      cwd: string,
      path: string,
      force: boolean,
      socket = agent.socket,
    ) => {
      const reply = outcomeOf(
        await socket.call("vcs.removeWorktree", { cwd, path, force }),
        (value) => value,
      );
      const intact = NodeFS.existsSync(precious);
      if (!intact) unsafe.push(`${name}: the junction's target was deleted`);
      seen[name] = tidy({
        reply,
        ran: lines("remove.log").map((line) => JSON.parse(line) as unknown),
        folder: NodeFS.existsSync(path),
        checkout: NodeFS.existsSync(NodePath.join(path, "api", "a.txt")),
        precious: intact,
        branches: branches(),
      });
    };
    const launched = async (id: string) => {
      const made = await launch(id);
      if (made.path === null) throw new Error(`${kind}: ${id} has no folder`);
      return made.path;
    };

    let path = await launched("unapproved");
    await drop("unapproved");
    await remove("remove command not approved", lay, path, false);

    await approve("remove", removal);
    path = await launched("approved");
    await remove("still used by the chat", lay, path, false);
    await drop("approved");
    await remove("approved", lay, path, false);

    path = await launched("failing");
    await drop("failing");
    flag("remove-fails", true);
    await remove("the command fails", lay, path, false);
    flag("remove-fails", false);

    path = await launched("dirty");
    await drop("dirty");
    write(NodePath.join(path, "api", "mine.txt"), "work\n");
    await remove("uncommitted work, not forced", lay, path, false);
    await remove("uncommitted work, forced", lay, path, true);

    path = await launched("extra");
    await drop("extra");
    write(NodePath.join(path, "note.txt"), "mine\n");
    await remove("a file only the folder holds", lay, path, false);
    await remove("the same, forced", lay, path, true);

    path = await launched("restricted");
    await drop("restricted");
    const limited = await connect(
      agent.server,
      await restrictedCookie(agent.server, ["orchestration:read", "source-control:write"]),
    );
    await remove("by a session that may not run commands", lay, path, false, limited);
    limited.close();

    // A plain worktree with a junction in it.
    const single = NodePath.join(base, "single");
    git(plain, "worktree", "add", "-q", "-b", "single", single, "main");
    NodeFS.symlinkSync(
      NodePath.join(base, "precious"),
      NodePath.join(single, "linked"),
      "junction",
    );
    await remove("a plain worktree with a junction", plain, single, false);

    // The create command fails after making its checkout: the launch is undone.
    lines("create.log");
    flag("create-fails", true);
    const failed = await launch("undone");
    flag("create-fails", false);
    seen["a failed launch undone"] = tidy({
      status: failed.status,
      ran: lines("remove.log").map((line) => JSON.parse(line) as unknown),
      precious: NodeFS.existsSync(precious),
      branches: branches(),
    });
    if (!NodeFS.existsSync(precious)) unsafe.push("rollback: the junction's target was deleted");

    // An agent's launch waits behind another's command; its chat loses Full
    // access meanwhile.
    lines("create.log");
    flag("slow", true);
    const first = launch("first");
    await sleep(3_000);
    const session = await agent.open(agent.tokenOf("full"));
    const asked = (
      await session.tool("ocean_thread_launch", {
        projectId: "lay",
        title: "waits",
        message: "go",
        workspaceStrategy: { type: "worktree", baseRef: "HEAD", branch: "b/waits" },
      })
    ).body as { result?: { structuredContent?: { threadId?: string } } };
    await sleep(1_000);
    await agent.call("orchestration.dispatchCommand", {
      type: "thread.runtime-mode.set",
      commandId: "lower",
      threadId: "full",
      runtimeMode: "approval-required",
    });
    await first;
    const waited = asked.result?.structuredContent?.threadId;
    if (!waited) throw new Error(`${kind}: no launched chat: ${JSON.stringify(asked)}`);
    const after = await settled(waited);
    flag("slow", false);
    seen["access lowered while the command waited"] = tidy({
      status: after.runs[0]!.status,
      // The branch of an agent's launch is named by the server.
      created: lines("create.log").length,
      errors: after.turnItems
        .filter((item) => item.type === "error")
        .map((item) => item.failure?.message.replace(/b\/waits\S*/g, "<branch>")),
    });

    // More output than a pipe holds.
    flag("chatty", true);
    // A command nobody reads never ends, so neither does its launch.
    const loud = await launch("chatty").catch(() => ({ status: "never settled" }));
    flag("chatty", false);
    seen["a chatty create command"] = { status: loud.status };
  } finally {
    if (process.env.DEBUG_REMOVAL) console.log(agent.server.output().slice(-3000));
    agent.socket.close();
    await agent.server.stop();
  }
  return { seen, unsafe };
}

const node = await side("node");
const rust = await side("rust");
NodeFS.writeFileSync(
  NodePath.join(run, "seen.json"),
  JSON.stringify({ node: node.seen, rust: rust.seen }, null, 1),
);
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
console.log(`Task folder removal socket comparison: ${passed} passed, ${failed} failed.`);
process.exit(failed === 0 ? 0 : 1);
