#!/usr/bin/env node
// Compares multi-repository task-folder launch between the Node and Rust
// servers over their real sockets and MCP tools: all-or-nothing creation,
// rollback after a mid-way failure, exact-text layout command approval gate,
// setup scripts, and MCP thread launch / delegation.
//
//   node scripts/rust-compare/compare-task-folder-launch-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, ocean/no-global-process-runtime, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("task-folder-launch");
const { run, args, sleep } = workspace;

const git = (cwd: string, ...gitArgs: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", ...gitArgs],
    { cwd, encoding: "utf8" },
  );
  if (done.error || done.status !== 0) {
    throw new Error(`git ${gitArgs.join(" ")}: ${done.error?.message ?? done.stderr}`);
  }
  return done.stdout.trim();
};

const write = (path: string, contents: string) => {
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, contents);
};

function repository(folder: string, branch = "main") {
  NodeFS.mkdirSync(folder, { recursive: true });
  git(folder, "init", "-q", "-b", branch);
  write(NodePath.join(folder, "file.txt"), `init-${NodePath.basename(folder)}\n`);
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "first");
}

function listBranches(cwd: string) {
  return git(cwd, "branch", "--list", "--format=%(refname:short)")
    .split(/\r?\n/)
    .filter(Boolean)
    .sort();
}

function listWorktrees(cwd: string) {
  return git(cwd, "worktree", "list", "--porcelain")
    .split(/\r?\n/)
    .filter((line) => line.startsWith("worktree "))
    .map((line) => line.slice("worktree ".length))
    .sort();
}

function nodeScript(path: string, code: string) {
  write(path, code);
  const escaped = path.replaceAll("\\", "/");
  return `node "${escaped}"`;
}

function build(kind: Kind) {
  const base = NodePath.join(run, `tfl-${kind}`);
  const plainProject = NodePath.join(base, "plain-project");
  const api = NodePath.join(plainProject, "api");
  const web = NodePath.join(plainProject, "web");
  const untracked = NodePath.join(base, "untracked");
  const setupMarker = NodePath.join(base, "setup-ran.json");

  write(NodePath.join(plainProject, "README.md"), "plain root\n");
  repository(api);
  repository(web);
  repository(untracked);

  const setupScript = nodeScript(
    NodePath.join(base, "setup.cjs"),
    `const fs = require("node:fs");
fs.writeFileSync(${JSON.stringify(setupMarker)}, JSON.stringify({ cwd: process.cwd() }));
`,
  );

  // Mid-way rollback project: api succeeds, hook-fail fails its post-checkout hook.
  const failProject = NodePath.join(base, "fail-project");
  const failApi = NodePath.join(failProject, "api");
  const hookFail = NodePath.join(failProject, "hook-fail");
  repository(failApi);
  repository(hookFail);
  const hookFile = NodePath.join(hookFail, ".git", "hooks", "post-checkout");
  write(hookFile, "#!/bin/sh\necho hook boom >&2\nexit 1\n");
  if (process.platform !== "win32") NodeFS.chmodSync(hookFile, 0o755);

  // Git-root project containing a tracked sub-repository.
  const gitProject = NodePath.join(base, "git-project");
  const gitChild = NodePath.join(gitProject, "child");
  repository(gitProject);
  repository(gitChild);
  write(NodePath.join(gitProject, ".gitignore"), "child/\n");
  git(gitProject, "add", ".gitignore");
  git(gitProject, "commit", "-q", "-m", "ignore child");

  // Layout command project.
  const layoutProject = NodePath.join(base, "layout-project");
  const layoutApi = NodePath.join(layoutProject, "api");
  const layoutMarker = NodePath.join(base, "layout-ran.json");
  repository(layoutApi);
  const layoutCreate = nodeScript(
    NodePath.join(base, "layout-create.cjs"),
    `const fs = require("node:fs");
const cp = require("node:child_process");
const path = require("node:path");
const root = process.env.OCEAN_WORKTREE_ROOT;
const proj = process.env.OCEAN_WORKTREE_PROJECT_PATH;
const branch = process.env.OCEAN_WORKTREE_BRANCH;
const repos = (process.env.OCEAN_WORKTREE_REPOSITORIES || "").split(/\\r?\\n/).filter(Boolean);
fs.writeFileSync(${JSON.stringify(layoutMarker)}, JSON.stringify({
  hasRoot: Boolean(root),
  hasBranch: Boolean(branch),
  repoCount: repos.length,
}));
fs.mkdirSync(proj, { recursive: true });
for (const repo of repos) {
  const dest = path.join(proj, path.basename(repo));
  cp.execFileSync("git", ["worktree", "add", "-b", branch, dest, "HEAD"], { cwd: repo, stdio: "inherit" });
}
`,
  );
  const layoutCreateModified = `${layoutCreate} `;
  const layoutNoop = nodeScript(
    NodePath.join(base, "layout-noop.cjs"),
    `// intentionally leaves no projectPath\n`,
  );
  write(
    NodePath.join(layoutProject, "ocean.json"),
    JSON.stringify({ worktreeLayout: { create: layoutCreate } }),
  );

  // MCP multi-repo project.
  const mcpProject = NodePath.join(base, "mcp-project");
  const mcpApi = NodePath.join(mcpProject, "api");
  const mcpWeb = NodePath.join(mcpProject, "web");
  repository(mcpApi);
  repository(mcpWeb);

  return {
    base,
    plainProject,
    api,
    web,
    untracked,
    setupMarker,
    setupScript,
    failProject,
    failApi,
    hookFail,
    gitProject,
    gitChild,
    layoutProject,
    layoutApi,
    layoutMarker,
    layoutCreate,
    layoutCreateModified,
    layoutNoop,
    mcpProject,
    mcpApi,
    mcpWeb,
  };
}

function dbPathOf(kind: Kind) {
  return kind === "rust"
    ? NodePath.join(run, "rust-state", "statev2.sqlite")
    : NodePath.join(run, "node", "userdata", "statev2.sqlite");
}

function countTaskFolders(dbPath: string, projectId: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  const row = db
    .prepare("SELECT COUNT(*) AS count FROM task_folders WHERE project_id = ?")
    .get(projectId) as { count: number };
  db.close();
  return row.count;
}

async function ask(kind: Kind) {
  const fixture = build(kind);
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["mcp-main"],
    held: ["mcp-main", "mcp-restricted"],
    project: fixture.mcpProject,
  });
  try {
    await agent.chat("mcp-restricted", {
      projectId: "p1",
      runtimeMode: "approval-required",
      interactionMode: "default",
    });
    const spellings = [
      [fixture.base, "<tree>"],
      [fixture.base.replaceAll("\\", "/"), "<tree>"],
    ];
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => {
          if (key === "cause") return undefined;
          if (typeof part !== "string") return part;
          return spellings.reduce((text, [from, to]) => text.replaceAll(from!, to!), part);
        }),
      );
    const call = async (tag: string, payload: Json) =>
      normalise(await agent.call(tag, payload)) as {
        success?: Record<string, unknown>;
        error?: { _tag?: string; message?: string; detail?: string };
        failure?: string;
      };

    const waitSettled = async (threadId: string) => {
      for (let i = 0; i < 100; i += 1) {
        const res = await call("orchestration.getThreadProjection", { threadId });
        const snap = res.success as
          | {
              thread?: { worktreePath?: string | null; branch?: string | null };
              runs?: Array<{ status?: string; failure?: { message?: string } | null }>;
            }
          | undefined;
        const run0 = snap?.runs?.[0];
        if (run0 && run0.status !== "preparing") {
          return { thread: snap?.thread, run: run0 };
        }
        await sleep(100);
      }
      throw new Error(`timed out waiting for ${threadId} (${kind})`);
    };

    const waitFile = async (file: string, timeoutMs = 5_000) => {
      const deadline = Date.now() + timeoutMs;
      while (Date.now() < deadline) {
        if (NodeFS.existsSync(file)) return true;
        await sleep(50);
      }
      return NodeFS.existsSync(file);
    };

    const register = async (id: string, workspaceRoot: string, scripts: Array<Json> = []) => {
      const res = await call("projects.mutate", {
        type: "project.create",
        commandId: `c-${id}`,
        projectId: id,
        title: id,
        workspaceRoot,
        ...(scripts.length > 0 ? { scripts } : {}),
      });
      if (res.failure || res.error) {
        throw new Error(`project.create ${id} failed (${kind}): ${JSON.stringify(res)}`);
      }
    };

    await register("plain", fixture.plainProject, [
      {
        id: "setup",
        name: "Setup",
        command: fixture.setupScript,
        icon: "configure",
        runOnWorktreeCreate: true,
        async: false,
      },
    ]);
    await register("fail", fixture.failProject);
    await register("git", fixture.gitProject);
    await register("layout", fixture.layoutProject);

    const launch = (id: string, projectId: string, strategy: Json, extra: Json = {}) =>
      call("orchestration.launchThread", {
        commandId: `c-${id}`,
        threadId: id,
        projectId,
        title: id,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: strategy,
        initialMessage: { messageId: `m-${id}`, text: "hello" },
        creationSource: "web",
        ...extra,
      });

    // 1. Refuse untracked repository before creating thread or folder.
    const badRes = await launch("t-bad", "plain", {
      type: "worktree",
      baseRef: "HEAD",
      repositories: [{ path: fixture.untracked }],
    });
    steps.push([
      "refuse untracked repository",
      {
        failed: Boolean(badRes.failure || badRes.error),
        tag: badRes.error?._tag ?? null,
        folderCount: countTaskFolders(dbPathOf(kind), "plain"),
      },
    ]);

    // 2. Plain multi-repo launch + setup script.
    const plainLaunch = await launch("t-plain", "plain", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/plain-both",
    });
    if (plainLaunch.failure || plainLaunch.error) {
      steps.push(["plain launch accepted", { ok: false, error: plainLaunch }]);
    } else {
      const done = await waitSettled("t-plain");
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      const repos = (
        (
          tf?.success?.taskFolder as {
            repositories?: Array<{ name: string; worktreePath: string }>;
          } | null
        )?.repositories ?? []
      )
        .map((r) => r.name)
        .sort();
      const setupRan = await waitFile(fixture.setupMarker, 3_000);
      const setupCwd = setupRan
        ? (JSON.parse(NodeFS.readFileSync(fixture.setupMarker, "utf8")) as { cwd: string }).cwd
        : null;
      steps.push([
        "plain multi-repo launch",
        {
          accepted: true,
          status: done.run?.status === "preparing" ? "preparing" : "settled",
          branch: done.thread?.branch,
          repos,
          hasReadmeLink: wt ? NodeFS.existsSync(NodePath.join(wt, "README.md")) : false,
          apiBranch: listBranches(fixture.api).includes("feat/plain-both"),
          webBranch: listBranches(fixture.web).includes("feat/plain-both"),
          setupRan,
          setupInWorktree: setupCwd !== null && NodePath.resolve(setupCwd) === NodePath.resolve(wt),
        },
      ]);
    }

    // 3. Explicit single repository selection.
    const singleLaunch = await launch("t-single", "plain", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/plain-api-only",
      repositories: [{ path: fixture.api }],
    });
    if (singleLaunch.failure || singleLaunch.error) {
      steps.push(["explicit single repo launch", { ok: false, error: singleLaunch }]);
    } else {
      const done = await waitSettled("t-single");
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      const repos = (
        (tf?.success?.taskFolder as { repositories?: Array<{ name: string }> } | null)
          ?.repositories ?? []
      )
        .map((r) => r.name)
        .sort();
      steps.push([
        "explicit single repo launch",
        {
          accepted: true,
          repos,
          apiBranch: listBranches(fixture.api).includes("feat/plain-api-only"),
          webBranch: listBranches(fixture.web).includes("feat/plain-api-only"),
        },
      ]);
    }

    // 4. Rollback after mid-way post-checkout hook failure.
    const failLaunch = await launch("t-fail", "fail", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/rollback",
    });
    if (failLaunch.failure || failLaunch.error) {
      steps.push(["mid-way failure rollback", { ok: false, error: failLaunch }]);
    } else {
      const done = await waitSettled("t-fail");
      steps.push([
        "mid-way failure rollback",
        {
          runStatus: done.run?.status,
          apiBranches: listBranches(fixture.failApi),
          apiWorktrees: listWorktrees(fixture.failApi).length,
          hookFailBranches: listBranches(fixture.hookFail),
          hookFailWorktrees: listWorktrees(fixture.hookFail).length,
          folderCount: countTaskFolders(dbPathOf(kind), "fail"),
        },
      ]);
    }

    // 5. Git-root project with tracked sub-repo.
    const gitLaunch = await launch("t-git", "git", {
      type: "worktree",
      baseRef: "main",
      branch: "feat/git-both",
    });
    if (gitLaunch.failure || gitLaunch.error) {
      steps.push(["git-root multi-repo launch", { ok: false, error: gitLaunch }]);
    } else {
      const done = await waitSettled("t-git");
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      const folder = tf?.success?.taskFolder as {
        projectIsWorktree?: boolean;
        repositories?: Array<{ name: string }>;
      } | null;
      steps.push([
        "git-root multi-repo launch",
        {
          accepted: true,
          branch: done.thread?.branch,
          projectIsWorktree: folder?.projectIsWorktree ?? false,
          repos: (folder?.repositories ?? []).map((r) => r.name).sort(),
          rootBranch: listBranches(fixture.gitProject).includes("feat/git-both"),
          childBranch: listBranches(fixture.gitChild).includes("feat/git-both"),
        },
      ]);
    }

    // 6a. Unapproved layout command MUST NEVER RUN.
    const unapproved = await launch("t-layout-unapproved", "layout", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/layout-unapproved",
    });
    if (unapproved.failure || unapproved.error) {
      steps.push(["unapproved layout command refused", { ok: false, error: unapproved }]);
    } else {
      const done = await waitSettled("t-layout-unapproved");
      steps.push([
        "unapproved layout command refused",
        {
          runStatus: done.run?.status,
          markerExists: NodeFS.existsSync(fixture.layoutMarker),
          mentionsApproval: String(done.run?.failure?.message ?? "").includes("approved"),
          apiBranches: listBranches(fixture.layoutApi),
          apiWorktrees: listWorktrees(fixture.layoutApi).length,
          folderCount: countTaskFolders(dbPathOf(kind), "layout"),
        },
      ]);
    }

    // 6b. Approved exact layout command runs and adopts worktree.
    await call("workspace.approveLayoutCommands", {
      projectId: "layout",
      approvals: [{ kind: "create", command: fixture.layoutCreate }],
    });
    const approved = await launch("t-layout-approved", "layout", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/layout-approved",
    });
    if (approved.failure || approved.error) {
      steps.push(["approved layout command runs", { ok: false, error: approved }]);
    } else {
      const done = await waitSettled("t-layout-approved");
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      const folder = tf?.success?.taskFolder as { repositories?: Array<{ name: string }> } | null;
      const marker = NodeFS.existsSync(fixture.layoutMarker)
        ? (JSON.parse(NodeFS.readFileSync(fixture.layoutMarker, "utf8")) as Json)
        : null;
      steps.push([
        "approved layout command runs",
        {
          accepted: true,
          marker,
          repos: (folder?.repositories ?? []).map((r) => r.name).sort(),
          apiBranch: listBranches(fixture.layoutApi).includes("feat/layout-approved"),
        },
      ]);
    }

    // 6c. One changed character invalidates approval -> MUST NOT RUN.
    NodeFS.rmSync(fixture.layoutMarker, { force: true });
    write(
      NodePath.join(fixture.layoutProject, "ocean.json"),
      JSON.stringify({ worktreeLayout: { create: `${fixture.layoutCreate} ` } }),
    );
    const modified = await launch("t-layout-modified", "layout", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/layout-modified",
    });
    if (modified.failure || modified.error) {
      steps.push(["modified layout command refused", { ok: false, error: modified }]);
    } else {
      const done = await waitSettled("t-layout-modified");
      steps.push([
        "modified layout command refused",
        {
          runStatus: done.run?.status,
          markerExists: NodeFS.existsSync(fixture.layoutMarker),
          apiBranches: listBranches(fixture.layoutApi),
          apiWorktrees: listWorktrees(fixture.layoutApi).length,
        },
      ]);
    }

    // 6d. Approved layout command that leaves no projectPath rolls back cleanly.
    write(
      NodePath.join(fixture.layoutProject, "ocean.json"),
      JSON.stringify({ worktreeLayout: { create: fixture.layoutNoop } }),
    );
    await call("workspace.approveLayoutCommands", {
      projectId: "layout",
      approvals: [{ kind: "create", command: fixture.layoutNoop }],
    });
    const noop = await launch("t-layout-noop", "layout", {
      type: "worktree",
      baseRef: "HEAD",
      branch: "feat/layout-noop",
    });
    if (noop.failure || noop.error) {
      steps.push(["invalid layout command rolls back", { ok: false, error: noop }]);
    } else {
      const done = await waitSettled("t-layout-noop");
      steps.push([
        "invalid layout command rolls back",
        {
          runStatus: done.run?.status,
          mentionsNoFolder: String(done.run?.failure?.message ?? "").includes("left no folder"),
          apiBranches: listBranches(fixture.layoutApi),
          apiWorktrees: listWorktrees(fixture.layoutApi).length,
        },
      ]);
    }

    // Restore approved valid layout command for MCP below-full-access check.
    NodeFS.rmSync(fixture.layoutMarker, { force: true });
    write(
      NodePath.join(fixture.layoutProject, "ocean.json"),
      JSON.stringify({ worktreeLayout: { create: fixture.layoutCreate } }),
    );
    await call("workspace.approveLayoutCommands", {
      projectId: "layout",
      approvals: [{ kind: "create", command: fixture.layoutCreate }],
    });

    // 7. MCP tools: ocean_thread_launch and delegate_task on multi-repo plain project,
    //    plus below-full-access agent calling ocean_thread_launch on approved layout project.
    const fullSession = await agent.open(agent.tokenOf("mcp-main"));
    const launched = (
      await fullSession.tool("ocean_thread_launch", {
        title: "MCP multi-repo",
        message: "hello from mcp launch",
        workspaceStrategy: { type: "worktree", baseRef: "HEAD" },
      })
    ).body as {
      result?: { isError?: boolean; structuredContent?: { threadId?: string } };
      error?: unknown;
    };
    const launchedThreadId = launched.result?.structuredContent?.threadId;
    let launchedRepos: Array<string> = [];
    if (launchedThreadId) {
      const done = await waitSettled(launchedThreadId);
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      launchedRepos = (
        (tf?.success?.taskFolder as { repositories?: Array<{ name: string }> } | null)
          ?.repositories ?? []
      )
        .map((r) => r.name)
        .sort();
    }
    const delegated = (
      await fullSession.tool("delegate_task", {
        task: "work in own task folder",
        isolation: "worktree",
        mode: "async",
      })
    ).body as {
      result?: {
        isError?: boolean;
        structuredContent?: { childThreadId?: string; status?: string };
      };
      error?: unknown;
    };
    const delegatedChildId = delegated.result?.structuredContent?.childThreadId;
    let delegatedRepos: Array<string> = [];
    if (delegatedChildId) {
      const done = await waitSettled(delegatedChildId);
      const wt = done.thread?.worktreePath ?? "";
      const tf = wt ? await call("workspace.taskFolder", { worktreePath: wt }) : null;
      delegatedRepos = (
        (tf?.success?.taskFolder as { repositories?: Array<{ name: string }> } | null)
          ?.repositories ?? []
      )
        .map((r) => r.name)
        .sort();
    }
    steps.push([
      "mcp launch and delegate on multi-repo",
      {
        launchError: Boolean(launched.error || launched.result?.isError),
        launchHasThread: Boolean(launchedThreadId),
        launchedRepos,
        delegateError: Boolean(delegated.error || delegated.result?.isError),
        delegateHasChild: Boolean(delegatedChildId),
        delegatedRepos,
      },
    ]);

    // Below-Full-access agent MUST NOT execute even an approved layout command.
    const restrictedSession = await agent.open(agent.tokenOf("mcp-restricted"));
    const restrictedLaunch = (
      await restrictedSession.tool("ocean_thread_launch", {
        projectId: "layout",
        title: "Restricted layout launch",
        message: "try running approved layout command",
        workspaceStrategy: { type: "worktree", baseRef: "HEAD" },
      })
    ).body as {
      result?: { isError?: boolean; structuredContent?: { threadId?: string } };
      error?: unknown;
    };
    const restrictedThreadId = restrictedLaunch.result?.structuredContent?.threadId;
    let restrictedStatus: string | null = null;
    if (restrictedThreadId) {
      const done = await waitSettled(restrictedThreadId);
      restrictedStatus = done.run?.status ?? null;
    }
    steps.push([
      "below-full-access agent cannot run approved layout command",
      {
        refusedOrFailed:
          Boolean(restrictedLaunch.error || restrictedLaunch.result?.isError) ||
          restrictedStatus === "failed",
        markerExists: NodeFS.existsSync(fixture.layoutMarker),
      },
    ]);
  } finally {
    await agent.close();
  }

  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Task folder launch", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
