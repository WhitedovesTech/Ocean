#!/usr/bin/env node
// Compares workspace.taskFolder and workspace.addTaskFolderRepository between
// the Node and Rust servers over their real sockets, each on its own copy of
// the same multi-repository workspace and task folder database.
//
//   node scripts/rust-compare/compare-task-folders-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, ocean/no-global-process-runtime, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { canonical, compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("task-folders");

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

const currentBranchOrNull = (cwd: string) =>
  NodeFS.existsSync(NodePath.join(cwd, ".git")) ? git(cwd, "branch", "--show-current") : null;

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

const isLink = (path: string) => NodeFS.existsSync(path) && NodeFS.lstatSync(path).isSymbolicLink();

function linkDir(source: string, target: string) {
  NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
  NodeFS.symlinkSync(source, target, process.platform === "win32" ? "junction" : "dir");
}

function linkFile(source: string, target: string) {
  NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
  try {
    NodeFS.symlinkSync(source, target, "file");
  } catch {
    NodeFS.copyFileSync(source, target);
  }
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

function build(kind: Kind) {
  const base = NodePath.join(run, `tf-${kind}`);
  const projectRoot = NodePath.join(base, "project");
  const api = NodePath.join(projectRoot, "api");
  const web = NodePath.join(projectRoot, "web");
  const hookFail = NodePath.join(projectRoot, "hook-fail");
  const hookFailExisting = NodePath.join(projectRoot, "hook-fail-existing");
  const existingBranchRepo = NodePath.join(projectRoot, "existing-branch");
  const dbFailRepo = NodePath.join(projectRoot, "db-fail");
  const plainDir = NodePath.join(projectRoot, "plain");
  const outsideRepo = NodePath.join(base, "outside-repo");
  const subRepo = NodePath.join(api, "sub");
  const occupiedRepo = NodePath.join(projectRoot, "occupied");
  const untrackedRepo = NodePath.join(base, "untracked");

  NodeFS.mkdirSync(plainDir, { recursive: true });
  write(NodePath.join(projectRoot, "README.md"), "plain root\n");
  write(NodePath.join(plainDir, "note.txt"), "note\n");
  repository(api);
  repository(web);
  repository(hookFail);
  repository(hookFailExisting);
  repository(existingBranchRepo);
  repository(dbFailRepo);
  repository(outsideRepo);
  repository(occupiedRepo);
  repository(untrackedRepo);

  // Create an existing thread branch in existingBranchRepo and hookFailExisting.
  git(existingBranchRepo, "branch", "task-branch");
  git(hookFailExisting, "branch", "task-branch");

  // Add a failing post-checkout hook to hookFail and hookFailExisting.
  for (const repo of [hookFail, hookFailExisting]) {
    const hookFile = NodePath.join(repo, ".git", "hooks", "post-checkout");
    write(hookFile, "#!/bin/sh\necho hook boom >&2\nexit 1\n");
    if (process.platform !== "win32") NodeFS.chmodSync(hookFile, 0o755);
  }

  // Declare a submodule inside api.
  repository(subRepo);
  write(NodePath.join(api, ".gitmodules"), '[submodule "sub"]\n\tpath = sub\n\turl = ../sub\n');
  git(api, "add", ".gitmodules");
  git(api, "commit", "-q", "-m", "gitmodules");

  // Build task folder on disk for a plain project root (anchor === projectRoot => projectPath === root).
  const taskRoot = NodePath.join(base, "task-folder");
  const taskRootAlias = NodePath.join(base, "task-folder-link");
  const taskProject = taskRoot;
  const apiWorktree = NodePath.join(taskProject, "api");
  const occupiedWorktree = NodePath.join(taskProject, "occupied");
  NodeFS.mkdirSync(taskProject, { recursive: true });
  linkDir(taskRoot, taskRootAlias);
  linkFile(NodePath.join(projectRoot, "README.md"), NodePath.join(taskProject, "README.md"));
  linkDir(plainDir, NodePath.join(taskProject, "plain"));
  linkDir(web, NodePath.join(taskProject, "web"));
  linkDir(hookFail, NodePath.join(taskProject, "hook-fail"));
  linkDir(hookFailExisting, NodePath.join(taskProject, "hook-fail-existing"));
  git(api, "worktree", "add", "-b", "task-branch", apiWorktree, "main");
  write(NodePath.join(occupiedWorktree, "keep.txt"), "stay\n");

  return {
    base,
    projectRoot,
    api,
    web,
    hookFail,
    hookFailExisting,
    existingBranchRepo,
    dbFailRepo,
    plainDir,
    outsideRepo,
    subRepo,
    occupiedRepo,
    untrackedRepo,
    taskRoot,
    taskRootAlias,
    taskProject,
    apiWorktree,
    occupiedWorktree,
  };
}

function seedTaskFolder(
  dbPath: string,
  input: {
    taskRoot: string;
    projectId: string;
    projectRoot: string;
    taskProject: string;
    api: string;
    apiWorktree: string;
  },
) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  const now = "2026-12-30T00:00:00.000Z";
  const repos = JSON.stringify([
    { repositoryPath: input.api, worktreePath: input.apiWorktree, name: "api" },
  ]);
  db.prepare(
    `INSERT OR REPLACE INTO task_folders (
      root, real_root, project_id, project_root, anchor, project_path,
      project_is_worktree, repositories_json, base_branch, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, 0, ?, 'main', ?)`,
  ).run(
    input.taskRoot,
    NodeFS.realpathSync(input.taskRoot),
    input.projectId,
    input.projectRoot,
    input.projectRoot,
    input.taskProject,
    repos,
    now,
  );
  db.close();
}

function setStaleThreadBranch(dbPath: string, threadId: string, branch: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  db.prepare(
    `UPDATE orchestration_v2_projection_threads
     SET payload_json = json_set(payload_json, '$.branch', ?)
     WHERE thread_id = ?`,
  ).run(branch, threadId);
  db.close();
}

function dbPathOf(kind: Kind) {
  return kind === "rust"
    ? NodePath.join(run, "rust-state", "statev2.sqlite")
    : NodePath.join(run, "node", "userdata", "statev2.sqlite");
}

function installUpdateFailureTrigger(dbPath: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  db.exec(
    `CREATE TRIGGER fail_task_folder_update
     BEFORE UPDATE ON task_folders
     BEGIN SELECT RAISE(ABORT, 'forced db failure'); END;`,
  );
  db.close();
}

function dropUpdateFailureTrigger(dbPath: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  db.exec(`DROP TRIGGER IF EXISTS fail_task_folder_update;`);
  db.close();
}

async function ask(kind: Kind) {
  const fixture = build(kind);
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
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
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const result = outcomeOf(await on.call(tag, payload), normalise) as {
        failure?: string;
        error?: { _tag?: string; operation?: string; detail?: string };
      };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };

    await call("register", "projects.mutate", {
      type: "project.create",
      commandId: "c-p1",
      projectId: "p1",
      title: "p1",
      workspaceRoot: fixture.projectRoot,
      trackedFolders: [
        { path: fixture.outsideRepo, name: "outside-repo" },
        { path: fixture.plainDir, name: "plain" },
        { path: fixture.subRepo, name: "sub" },
      ],
    });
    steps.pop();

    const dbFile = dbPathOf(kind);
    seedTaskFolder(dbFile, {
      taskRoot: fixture.taskRoot,
      projectId: "p1",
      projectRoot: fixture.projectRoot,
      taskProject: fixture.taskProject,
      api: fixture.api,
      apiWorktree: fixture.apiWorktree,
    });
    const launched = outcomeOf(
      await socket.call("orchestration.launchThread", {
        commandId: "c-launch-t1",
        threadId: "t1",
        projectId: "p1",
        title: "Task thread",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "existing_worktree", worktreePath: fixture.taskProject },
        creationSource: "web",
      }),
      normalise,
    ) as { failure?: string };
    if (launched.failure)
      throw new Error(`launchThread failed (${kind}): ${JSON.stringify(launched)}`);
    // Wait until the projection records t1's worktree before rewriting its branch.
    for (let attempt = 0; attempt < 100; attempt += 1) {
      const projection = outcomeOf(
        await socket.call("orchestration.getThreadProjection", { threadId: "t1" }),
        normalise,
      ) as { success?: { thread?: { worktreePath?: string | null } } };
      if (projection.success?.thread?.worktreePath) break;
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    setStaleThreadBranch(dbFile, "t1", "stale-thread-branch");

    await call("taskFolder at root", "workspace.taskFolder", { worktreePath: fixture.taskRoot });
    await call("taskFolder via junction", "workspace.taskFolder", {
      worktreePath: fixture.taskRootAlias,
    });
    await call("taskFolder at nested path", "workspace.taskFolder", {
      worktreePath: NodePath.join(fixture.apiWorktree, "nested", "file.txt"),
    });
    await call("taskFolder outside", "workspace.taskFolder", { worktreePath: fixture.projectRoot });
    await call("taskFolder blank", "workspace.taskFolder", { worktreePath: "   " });

    // Refusals
    await call("add unknown thread", "workspace.addTaskFolderRepository", {
      threadId: "missing",
      repositoryPath: fixture.web,
    });
    await call("add untracked repo", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.untrackedRepo,
    });
    await call("add non-git folder", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.plainDir,
    });
    await call("add submodule", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.subRepo,
    });
    await call("add duplicate", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.api,
    });
    await call("add outside anchor", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.outsideRepo,
    });
    await call("add occupied path", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.occupiedRepo,
    });
    steps.push([
      "occupied file preserved",
      NodeFS.readFileSync(NodePath.join(fixture.occupiedWorktree, "keep.txt"), "utf8"),
    ]);

    // Success on new branch (uses live checkout branch `task-branch`, not stale DB branch)
    // and replaces the junction/symlink at taskProject/web.
    await call("add web", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.web,
    });
    const webWt = NodePath.join(fixture.taskProject, "web");
    steps.push([
      "web state",
      {
        branches: listBranches(fixture.web),
        headBranch: currentBranchOrNull(webWt),
        isLink: NodeFS.existsSync(webWt) && NodeFS.lstatSync(webWt).isSymbolicLink(),
        worktrees: normalise(listWorktrees(fixture.web)),
      },
    ]);

    // Success on existing branch (`task-branch` already existed in existingBranchRepo).
    await call("add existing branch repo", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.existingBranchRepo,
    });
    steps.push([
      "existing-branch state",
      {
        branches: listBranches(fixture.existingBranchRepo),
        headBranch: currentBranchOrNull(NodePath.join(fixture.taskProject, "existing-branch")),
      },
    ]);

    // Rollback on post-checkout hook failure (must remove worktree, delete new branch, restore link).
    await call("add hook-fail", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.hookFail,
    });
    steps.push([
      "hook-fail rollback state",
      {
        branches: listBranches(fixture.hookFail),
        worktrees: normalise(listWorktrees(fixture.hookFail)),
        linkRestored: isLink(NodePath.join(fixture.taskProject, "hook-fail")),
      },
    ]);

    // Rollback on post-checkout hook failure with an existing branch (must keep existing branch).
    await call("add hook-fail-existing", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.hookFailExisting,
    });
    steps.push([
      "hook-fail-existing rollback state",
      {
        branches: listBranches(fixture.hookFailExisting),
        worktrees: normalise(listWorktrees(fixture.hookFailExisting)),
        linkRestored: isLink(NodePath.join(fixture.taskProject, "hook-fail-existing")),
      },
    ]);

    // Rollback on DB failure halfway (after git worktree add succeeded).
    installUpdateFailureTrigger(dbFile);
    await call("add db-fail", "workspace.addTaskFolderRepository", {
      threadId: "t1",
      repositoryPath: fixture.dbFailRepo,
    });
    dropUpdateFailureTrigger(dbFile);
    steps.push([
      "db-fail rollback state",
      {
        branches: listBranches(fixture.dbFailRepo),
        worktrees: normalise(listWorktrees(fixture.dbFailRepo)),
        exists: NodeFS.existsSync(NodePath.join(fixture.taskProject, "db-fail")),
      },
    ]);

    // Verify taskFolder still reflects only api, web, existing-branch.
    await call("taskFolder final", "workspace.taskFolder", { worktreePath: fixture.taskProject });

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call(
      "taskFolder without permission",
      "workspace.taskFolder",
      {
        worktreePath: fixture.taskRoot,
      },
      narrow,
    );
    await call(
      "add without permission",
      "workspace.addTaskFolderRepository",
      { threadId: "t1", repositoryPath: fixture.dbFailRepo },
      narrow,
    );
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Task folders", node, rust, args.includes("--show"));
if (failed > 0) {
  for (let i = 0; i < Math.max(node.length, rust.length); i++) {
    const [n, e] = node[i] ?? ["?", null];
    const a = rust[i]?.[1] ?? null;
    if (canonical(e) !== canonical(a)) {
      console.log(
        `DIFFER ${n}\n  node=${canonical(e).slice(0, 240)} rust=${canonical(a).slice(0, 240)}`,
      );
    }
  }
}
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
