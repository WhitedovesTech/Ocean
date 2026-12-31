#!/usr/bin/env node
// `delegate_task` with `isolation: "worktree"` and `ocean_worktree_status`,
// asked the same things on the Node server and the Rust server by stand-in
// agents, over repositories made here.
//
//   node scripts/rust-compare/compare-mcp-isolation-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-isolation");
const { run, args, sleep } = workspace;

NodeFS.writeFileSync(
  NodePath.join(run, "home", ".gitconfig"),
  "[user]\n\tname = Probe\n\temail = probe@example.invalid\n[init]\n\tdefaultBranch = main\n",
);
function git(cwd: string, ...parts: Array<string>) {
  return NodeChildProcess.execFileSync("git", parts, {
    cwd,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "ignore"],
    env: {
      ...process.env,
      HOME: NodePath.join(run, "home"),
      USERPROFILE: NodePath.join(run, "home"),
      GIT_CONFIG_NOSYSTEM: "1",
      // The same commits get the same names for both servers.
      GIT_AUTHOR_DATE: "2026-01-01T00:00:00Z",
      GIT_COMMITTER_DATE: "2026-01-01T00:00:00Z",
    },
  }).trim();
}
function commit(path: string, file: string) {
  NodeFS.writeFileSync(NodePath.join(path, file), `${file}\n`);
  git(path, "add", "-A");
  git(path, "commit", "-m", file);
}
function repository(path: string, ...files: Array<string>) {
  NodeFS.mkdirSync(path, { recursive: true });
  git(path, "init", "-b", "main");
  for (const file of files) commit(path, file);
}

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const own = NodePath.join(run, `${kind}-own`);
  const repo = NodePath.join(own, "repo");
  repository(repo, "one");
  const other = NodePath.join(own, "other");
  repository(other, "elsewhere");
  const empty = NodePath.join(own, "empty");
  repository(empty);
  const plain = NodePath.join(own, "plain");
  NodeFS.mkdirSync(plain);

  const agent = await openAgent(workspace, kind, {
    threads: ["main"],
    held: ["main", "stray", "empty", "plain"],
    project: repo,
  });
  const bases = [own, NodePath.join(run, kind === "node" ? "node" : "rust-state")];
  // The Rust server is started on a state folder alone, so its worktrees go beside it.
  const worktrees = [NodePath.join(bases[1]!, "userdata"), ...bases, run];
  /** Each server's folders and the branch names it makes up differ. */
  const settle = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null);
    for (const folder of worktrees) {
      for (const form of [folder, folder.replaceAll("\\", "/")]) {
        const once = JSON.stringify(form).slice(1, -1);
        text = text.replaceAll(JSON.stringify(once).slice(1, -1), "<folder>");
        text = text.replaceAll(once, "<folder>").replaceAll(form, "<folder>");
      }
    }
    return JSON.parse(
      text
        .replace(/ocean([/-])[0-9a-f]{8}\b/g, "ocean$1<name>")
        .replace(/(ocean-<name>)-[0-9a-f]{16}/g, "$1-<hash>")
        .replace(/(\\*"sequence\\*":)\d+/g, "$10")
        .replace(/(ocean-thread:\/\/v2\/)[^/]+\//g, "$1<environment>/")
        .replace(/delegated-task(%3A|:)[^"\\/)]+/g, "delegated-task$1<id>")
        .replace(/(mcp(?::|%3A))[0-9a-f-]{36}/g, "$1<id>"),
    ) as unknown;
  };
  const step = (name: string, value: unknown) =>
    void steps.push([name, settle(agent.normalise(value))]);

  type Task = { taskId?: string; childThreadId?: string };
  const delegate = async (name: string, from: string, input: Json) => {
    const session = await agent.open(agent.tokenOf(from));
    const body = (await session.tool("delegate_task", input)).body as {
      result?: { structuredContent?: Task; content?: unknown; isError?: boolean };
      error?: unknown;
    };
    const result = body.result;
    step(
      name,
      result === undefined
        ? { error: body.error }
        : {
            refused: result.isError,
            value: result.isError
              ? result.content
              : { status: (result.structuredContent as Json).status },
          },
    );
    return result?.structuredContent ?? {};
  };

  /** Where the child works, and what its checkout holds. */
  const child = async (name: string, task: Task) => {
    if (task.childThreadId === undefined) return step(name, "no child");
    await agent.settled(task.childThreadId);
    const projection = (await agent.call("orchestration.getThreadProjection", {
      threadId: task.childThreadId,
    })) as {
      success?: {
        thread: { worktreePath: string | null; branch: string | null };
        runs: Array<{ status: string }>;
        turnItems?: Array<{ type: string; message?: string }>;
      };
    };
    const thread = projection.success?.thread;
    const folder = thread?.worktreePath;
    step(name, {
      worktreePath: folder,
      branch: thread?.branch,
      runs: projection.success?.runs.map((one) => one.status),
      // The rest of a failure's record is ids of its own.
      errors: projection.success?.turnItems
        ?.filter((item) => item.type === "error")
        .map((item) => (item as unknown as { failure: unknown }).failure),
      checkout:
        typeof folder === "string"
          ? {
              head: git(folder, "rev-parse", "HEAD"),
              branch: git(folder, "rev-parse", "--abbrev-ref", "HEAD"),
              files: NodeFS.readdirSync(folder)
                .filter((file) => file !== ".git")
                .toSorted(),
            }
          : null,
    });
  };
  const listed = () =>
    git(repo, "worktree", "list", "--porcelain")
      .split("\n")
      .filter((line) => line.startsWith("worktree ")).length;

  try {
    const isolated = { task: "do it", isolation: "worktree" };
    const first = await delegate("on the parent's branch", "main", {
      ...isolated,
      clientRequestId: "a",
    });
    await child("its checkout", first);
    await delegate("the same key again", "main", { ...isolated, clientRequestId: "a" });
    await sleep(2_000);
    step("worktrees after the repeat", listed());

    const shared = await delegate("in the parent's folder", "main", {
      task: "do it",
      isolation: "shared",
    });
    await child("that checkout", shared);

    // The parent's commit is no longer the tip of its branch.
    git(repo, "checkout", "--detach");
    commit(repo, "two");
    const ahead = await delegate("past the parent's branch", "main", isolated);
    await child("the checkout of that commit", ahead);
    git(repo, "checkout", "main");

    const waited = await delegate("and wait", "main", { ...isolated, mode: "wait" });
    await child("the waited child's checkout", waited);

    // A chat of this project that works in a checkout of another repository.
    await agent.chat("stray", {
      workspaceStrategy: { type: "existing_worktree", worktreePath: other },
    });
    await delegate("from a checkout of another repository", "stray", isolated);

    const status = async (name: string, from: string) => {
      const session = await agent.open(agent.tokenOf(from));
      step(name, (await session.tool("ocean_worktree_status", {})).body);
    };
    await status("worktree status at the project root", "main");
    await status("worktree status in a checkout", "stray");
    // Git is asked, and what it says reaches the thread's record.
    git(other, "checkout", "-b", "side");
    await status("worktree status after a checkout", "stray");
    await sleep(3_000);
    const recorded = (await agent.call("orchestration.getThreadProjection", {
      threadId: "stray",
    })) as { success?: { thread: { branch: string | null } } };
    step("the branch the thread records then", recorded.success?.thread.branch);
    await agent.call("server.updateSettings", { patch: { newWorktreesStartFromOrigin: true } });
    await status("worktree status with new worktrees starting from origin", "main");

    for (const [project, folder] of [
      ["empty", empty],
      ["plain", plain],
    ] as const) {
      await agent.call("projects.mutate", {
        type: "project.create",
        commandId: project,
        projectId: project,
        title: project,
        workspaceRoot: folder,
      });
      // A chat in that project, with its turn held open.
      await agent.chat(project, { projectId: project });
      const task = await delegate(`in the ${project} project`, project, {
        task: "do it",
        isolation: "worktree",
      });
      await child(`the ${project} project's child`, task);
    }
  } finally {
    await agent.close();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("MCP isolation", node, rust, args.includes("--show")) ? 1 : 0;
