#!/usr/bin/env node
// Compares per-repository checkpoints in a multi-repository task folder between
// the Node and Rust servers: capture, getTurnDiff, getFullThreadDiff, atomic
// restore with per-repository safety snapshots, uncommitted/untracked/ignored/
// nested file preservation, stale ref preservation, and shared-workspace refusal.
//
//   node scripts/rust-compare/compare-task-folder-checkpoints-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, ocean/no-global-process-runtime -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { canonical, compareSteps } from "./steps.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("task-folder-checkpoints");

NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  "[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n",
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

const edits = NodePath.join(run, "edits.mjs");
NodeFS.writeFileSync(
  NodePath.join(run, "codex.mjs"),
  `import * as fs from "node:fs";
if (!process.argv.includes("exec") && !process.argv.includes("mcp")) {
  process.stdin.on("data", (chunk) => {
    if (!String(chunk).includes('"turn/start"') || !fs.existsSync(${JSON.stringify(edits)})) return;
    const source = fs.readFileSync(${JSON.stringify(edits)}, "utf8");
    fs.rmSync(${JSON.stringify(edits)});
    new Function("fs", "require", source)(fs, process.getBuiltinModule);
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

const git = (cwd: string, ...gitArgs: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Compare", "-c", "user.email=compare@example.invalid", ...gitArgs],
    { cwd, encoding: "utf8" },
  );
  if (done.status !== 0) throw new Error(`git ${gitArgs.join(" ")}: ${done.stderr}`);
  return done.stdout.trim();
};

const write = (path: string, contents: string) => {
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, contents);
};

function repository(folder: string, initialFile: string, content: string) {
  NodeFS.mkdirSync(folder, { recursive: true });
  git(folder, "init", "-q", "-b", "main");
  write(NodePath.join(folder, ".gitignore"), ".env.local\n");
  write(NodePath.join(folder, initialFile), content);
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "initial");
}

function linkDir(source: string, target: string) {
  NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
  NodeFS.symlinkSync(source, target, process.platform === "win32" ? "junction" : "dir");
}

function dbPathOf(kind: Kind) {
  return kind === "rust"
    ? NodePath.join(run, "rust-state", "statev2.sqlite")
    : NodePath.join(run, "node", "userdata", "statev2.sqlite");
}

function build(kind: Kind) {
  const base = NodePath.join(run, `tfcp-${kind}`);
  const projectRoot = NodePath.join(base, "project");
  const api = NodePath.join(projectRoot, "api");
  const web = NodePath.join(projectRoot, "web");
  const nested = NodePath.join(api, "nested");
  NodeFS.mkdirSync(projectRoot, { recursive: true });
  write(NodePath.join(projectRoot, "README.md"), "plain root\n");
  repository(api, "api.txt", "api-v0\n");
  repository(web, "web.txt", "web-v0\n");
  repository(nested, "nested.txt", "nested-v0\n");

  const taskRoot = NodePath.join(base, "task-folder");
  const taskProject = taskRoot;
  const apiWt = NodePath.join(taskProject, "api");
  const webWt = NodePath.join(taskProject, "web");
  const nestedWt = NodePath.join(apiWt, "nested");
  NodeFS.mkdirSync(taskProject, { recursive: true });
  git(api, "worktree", "add", "-b", "task-branch", apiWt, "main");
  git(web, "worktree", "add", "-b", "task-branch", webWt, "main");
  git(nested, "worktree", "add", "-b", "task-branch", nestedWt, "main");
  write(NodePath.join(apiWt, ".env.local"), "API_SECRET=keep\n");
  write(NodePath.join(webWt, ".env.local"), "WEB_SECRET=keep\n");
  write(NodePath.join(nestedWt, "nested-untracked.txt"), "nested-keep\n");
  write(NodePath.join(nestedWt, "nested.txt"), "nested-dirty\n");
  linkDir(projectRoot, NodePath.join(base, "project-unused"));

  return { base, projectRoot, api, web, nested, taskRoot, taskProject, apiWt, webWt, nestedWt };
}

function writeSettings(kind: Kind) {
  const dir =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  NodeFS.mkdirSync(dir, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(dir, "settings.json"), settings);
}

function checkpointRefs(cwd: string) {
  const out = git(
    cwd,
    "for-each-ref",
    "--format=%(refname)",
    "refs/ocean/orchestration-v2/checkpoints",
  );
  return out ? out.split(/\r?\n/).filter(Boolean).sort() : [];
}

function hasFileInRef(cwd: string, ref: string, relPath: string) {
  const done = NodeChildProcess.spawnSync("git", ["show", `${ref}:${relPath}`], {
    cwd,
    encoding: "utf8",
  });
  return done.status === 0 ? done.stdout : null;
}

function readProjection(dbPath: string, threadId: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true, timeout: 5_000 });
  const scopes = db
    .prepare(
      "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes WHERE thread_id = ?",
    )
    .all(threadId) as Array<{ payload_json: string }>;
  const checkpoints = db
    .prepare("SELECT payload_json FROM orchestration_v2_projection_checkpoints WHERE thread_id = ?")
    .all(threadId) as Array<{ payload_json: string }>;
  const runs = db
    .prepare(
      "SELECT status, ordinal FROM orchestration_v2_projection_runs WHERE thread_id = ? ORDER BY ordinal",
    )
    .all(threadId) as Array<{ status: string; ordinal: number }>;
  db.close();
  return {
    scopes: scopes.map((r) => JSON.parse(r.payload_json) as Record<string, unknown>),
    checkpoints: checkpoints.map((r) => JSON.parse(r.payload_json) as Record<string, unknown>),
    runs,
  };
}

function seedTaskFolder(dbPath: string, fixture: ReturnType<typeof build>, projectId: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
  const now = "2026-12-30T00:00:00.000Z";
  const repos = JSON.stringify([
    { repositoryPath: fixture.api, worktreePath: fixture.apiWt, name: "api" },
    { repositoryPath: fixture.web, worktreePath: fixture.webWt, name: "web" },
    { repositoryPath: fixture.nested, worktreePath: fixture.nestedWt, name: "nested" },
  ]);
  db.prepare(
    `INSERT OR REPLACE INTO task_folders (
      root, real_root, project_id, project_root, anchor, project_path,
      project_is_worktree, repositories_json, base_branch, created_at
    ) VALUES (?, ?, ?, ?, ?, ?, 0, ?, 'main', ?)`,
  ).run(
    fixture.taskRoot,
    NodeFS.realpathSync(fixture.taskRoot),
    projectId,
    fixture.projectRoot,
    fixture.projectRoot,
    fixture.taskProject,
    repos,
    now,
  );
  db.close();
}

async function ask(kind: Kind) {
  const fixture = build(kind);
  const steps: Array<[string, unknown]> = [];
  if (kind === "node") {
    writeSettings(kind);
  } else {
    await (await start(kind, 0)).stop();
    writeSettings(kind);
  }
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
    const call = async (name: string, tag: string, payload: Json) => {
      const result = outcomeOf(await socket.call(tag, payload), normalise);
      steps.push([name, result]);
      return result;
    };

    const projectId = "p-tfcp";
    const threadId = "t-tfcp";
    await call("project", "projects.mutate", {
      type: "project.create",
      commandId: "c-proj",
      projectId,
      title: "tfcp",
      workspaceRoot: fixture.projectRoot,
    });
    steps.pop();

    const dbPath = dbPathOf(kind);
    seedTaskFolder(dbPath, fixture, projectId);

    const waitForTurns = async (expectedCount: number) => {
      const deadline = Date.now() + 90_000;
      while (Date.now() < deadline) {
        const proj = readProjection(dbPath, threadId);
        const completed = proj.runs.filter((r) => r.status === "completed").length;
        const rootCps = proj.checkpoints.filter(
          (cp) => cp.runId !== null && cp.appRunOrdinal !== null,
        );
        if (completed >= expectedCount && rootCps.length >= expectedCount) return proj;
        await sleep(200);
      }
      const proj = readProjection(dbPath, threadId);
      throw new Error(`turn ${expectedCount} timed out: ${JSON.stringify(proj.runs)}`);
    };

    const runTurn = async (number: number, editScript: string) => {
      NodeFS.writeFileSync(edits, editScript);
      if (number === 1) {
        const res = outcomeOf(
          await socket.call("orchestration.launchThread", {
            commandId: "c-launch",
            threadId,
            projectId,
            title: "Task checkpoints",
            modelSelection: { instanceId: "codex", model: "gpt-5.4" },
            runtimeMode: "full-access",
            interactionMode: "default",
            workspaceStrategy: { type: "existing_worktree", worktreePath: fixture.taskProject },
            creationSource: "web",
            initialMessage: { messageId: "m-1", text: "Go.", attachments: [] },
          }),
          normalise,
        ) as { failure?: string };
        if (res.failure) throw new Error(`launchThread failed (${kind}): ${JSON.stringify(res)}`);
      } else {
        const res = outcomeOf(
          await socket.call("orchestration.dispatchCommand", {
            type: "message.dispatch",
            commandId: `c-turn-${number}`,
            threadId,
            messageId: `m-${number}`,
            text: "Go.",
            attachments: [],
            modelSelection: { instanceId: "codex", model: "gpt-5.4" },
            dispatchMode: { type: "start_immediately" },
            createdBy: "user",
            creationSource: "web",
          }),
          normalise,
        ) as { failure?: string };
        if (res.failure)
          throw new Error(`message.dispatch failed (${kind}): ${JSON.stringify(res)}`);
      }
      return waitForTurns(number);
    };

    // Turn 1: modify api and web, add untracked files in both.
    const afterT1 = await runTurn(
      1,
      `
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.apiWt, "api.txt"))}, "api-v1\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.apiWt, "api-u1.txt"))}, "u1\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.webWt, "web.txt"))}, "web-v1\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.webWt, "web-u1.txt"))}, "wu1\\n");
      `,
    );
    const repoScopeNames1 = afterT1.scopes
      .filter((s) => typeof s.repositoryPath === "string")
      .map((s) => s.label)
      .sort();
    steps.push(["scopes after turn 1", repoScopeNames1]);
    await call("turn 1 diff", "orchestration.getTurnDiff", {
      threadId,
      fromTurnCount: 0,
      toTurnCount: 1,
    });

    // Turn 2: modify api and web again, add more untracked files.
    const afterT2 = await runTurn(
      2,
      `
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.apiWt, "api.txt"))}, "api-v2\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.apiWt, "api-u2.txt"))}, "u2\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.webWt, "web.txt"))}, "web-v2\\n");
      fs.writeFileSync(${JSON.stringify(NodePath.join(fixture.webWt, "web-u2.txt"))}, "wu2\\n");
      `,
    );
    await call("turn 2 diff", "orchestration.getTurnDiff", {
      threadId,
      fromTurnCount: 1,
      toTurnCount: 2,
    });
    await call("full thread diff", "orchestration.getFullThreadDiff", {
      threadId,
      toTurnCount: 2,
    });

    // Write user WIP uncommitted/untracked files before rewind!
    write(NodePath.join(fixture.apiWt, "api-wip.txt"), "keep-api-wip\n");
    write(NodePath.join(fixture.webWt, "web-wip.txt"), "keep-web-wip\n");

    const rootScope = afterT2.scopes.find((s) => typeof s.repositoryPath !== "string");
    const cp1 = afterT2.checkpoints.find(
      (cp) => cp.scopeId === rootScope?.id && cp.appRunOrdinal === 1,
    );
    if (!rootScope || !cp1) throw new Error("missing root checkpoint for turn 1");

    // Roll back to turn 1 with restoreFiles: true. (Ignore internal monotonic event sequence.)
    const rbResult = outcomeOf(
      await socket.call("orchestration.dispatchCommand", {
        type: "checkpoint.rollback",
        commandId: "rb-1",
        threadId,
        scopeId: rootScope.id,
        checkpointId: cp1.id,
        restoreFiles: true,
      }),
      (value) =>
        value !== null && typeof value === "object" && "sequence" in value
          ? { ...(value as Record<string, unknown>), sequence: "<seq>" }
          : normalise(value),
    );
    steps.push(["rollback to turn 1", rbResult]);
    // Wait for rollback to commit.
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      const proj = readProjection(dbPath, threadId);
      if (proj.runs.some((r) => r.ordinal === 2 && r.status === "rolled_back")) break;
      await sleep(200);
    }

    const apiRefs = checkpointRefs(fixture.apiWt);
    const webRefs = checkpointRefs(fixture.webWt);
    const apiWipSaved = apiRefs.some(
      (ref) => hasFileInRef(fixture.apiWt, ref, "api-wip.txt") === "keep-api-wip\n",
    );
    const webWipSaved = webRefs.some(
      (ref) => hasFileInRef(fixture.webWt, ref, "web-wip.txt") === "keep-web-wip\n",
    );
    // Node deletes pre-rewind refs after a successful restore; Rust keeps them as owner data.
    if (kind === "rust" && (!apiWipSaved || !webWipSaved)) {
      throw new Error(
        `Rust safety snapshots did not preserve WIP files (api=${apiWipSaved}, web=${webWipSaved})`,
      );
    }
    steps.push([
      "files after rollback",
      {
        apiText: NodeFS.readFileSync(NodePath.join(fixture.apiWt, "api.txt"), "utf8"),
        apiU1: NodeFS.existsSync(NodePath.join(fixture.apiWt, "api-u1.txt")),
        apiU2: NodeFS.existsSync(NodePath.join(fixture.apiWt, "api-u2.txt")),
        apiEnv: NodeFS.readFileSync(NodePath.join(fixture.apiWt, ".env.local"), "utf8"),
        webText: NodeFS.readFileSync(NodePath.join(fixture.webWt, "web.txt"), "utf8"),
        webU1: NodeFS.existsSync(NodePath.join(fixture.webWt, "web-u1.txt")),
        webU2: NodeFS.existsSync(NodePath.join(fixture.webWt, "web-u2.txt")),
        webEnv: NodeFS.readFileSync(NodePath.join(fixture.webWt, ".env.local"), "utf8"),
        nestedText: NodeFS.readFileSync(NodePath.join(fixture.nestedWt, "nested.txt"), "utf8"),
        nestedUntracked: NodeFS.readFileSync(
          NodePath.join(fixture.nestedWt, "nested-untracked.txt"),
          "utf8",
        ),
      },
    ]);

    // Check shared-workspace isolation refuses restoring when another live thread overlaps a repo worktree.
    const db = new NodeSqlite.DatabaseSync(dbPath, { timeout: 5_000 });
    const now = "2026-12-30T00:00:00.000Z";
    const otherPayload = JSON.stringify({
      id: "t-overlap",
      projectId,
      title: "Overlapping thread",
      defaultProvider: "codex",
      providerInstanceId: "codex",
      runtimeMode: "full-access",
      interactionMode: "default",
      activeProviderThreadId: null,
      worktreePath: fixture.webWt,
      status: "idle",
      deletedAt: null,
      archivedAt: null,
      updatedAt: now,
      createdAt: now,
      lineage: { parentThreadId: null, relationshipToParent: null, sideChat: false },
    });
    db.prepare(
      `INSERT OR REPLACE INTO orchestration_v2_projection_threads (
        thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
        active_provider_thread_id, created_at, updated_at, archived_at, deleted_at,
        payload_json, provider_instance_id
      ) VALUES ('t-overlap', ?, 'Overlapping thread', 'codex', 'full-access', 'default', NULL, ?, ?, NULL, NULL, ?, 'codex')`,
    ).run(projectId, now, now, otherPayload);
    db.close();

    write(NodePath.join(fixture.apiWt, "api-shared-guard.txt"), "must-stay\n");
    await call("rollback refused when repo worktree is shared", "orchestration.dispatchCommand", {
      type: "checkpoint.rollback",
      commandId: "rb-shared",
      threadId,
      scopeId: rootScope.id,
      checkpointId: cp1.id,
      restoreFiles: true,
    });
    steps.push([
      "shared guard kept file",
      NodeFS.readFileSync(NodePath.join(fixture.apiWt, "api-shared-guard.txt"), "utf8"),
    ]);

    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Task folder checkpoints", node, rust, args.includes("--show"));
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
