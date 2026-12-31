#!/usr/bin/env node
// Lets the Node server and the Rust server clean up the same worktrees, one per
// reason to keep a folder and a few that must go, all in temporary folders, and
// compares their reports and what is left. Then deleted chats' snapshots, and
// a turn on a chat whose worktree was removed. A step fails when the two
// differ, and also when either removed something it had to keep. The agent is
// the scripted stand-in.
//
//   node scripts/rust-compare/compare-worktree-cleanup-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, outcomeOf } = openWorkspace("worktree-cleanup");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const providers = { codex: { binaryPath: fake }, claudeAgent: { enabled: false } };
const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };

/** `<run>/<kind>` holds each server's own base folder. */
const baseOf = (kind: Kind) => NodePath.join(run, kind);
const stateOf = (kind: Kind) => NodePath.join(baseOf(kind), "userdata");
const flags = (kind: Kind) => (kind === "rust" ? ["--state-dir", stateOf(kind)] : []);
const workOf = (kind: Kind) => NodePath.join(run, "work", kind);

const git = (cwd: string, ...args: string[]) =>
  NodeChildProcess.execFileSync(
    "git",
    [
      "-c",
      "user.name=Compare",
      "-c",
      "user.email=compare@example.invalid",
      "-c",
      "protocol.file.allow=always",
      "-c",
      "core.autocrlf=false",
      ...args,
    ],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  ).trim();
const write = (file: string, content = "x\n") => {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
};
const daysAgo = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString();

/** A repository with `main` pushed to a bare `origin` beside it. */
function repository(kind: Kind, name: string) {
  const folder = NodePath.join(workOf(kind), name);
  const origin = `${folder}.git`;
  write(NodePath.join(folder, "a.txt"), "one\n");
  write(NodePath.join(folder, ".gitignore"), "*.ign\nignored/\n");
  git(folder, "init", "-q", "-b", "main");
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "one");
  git(run, "init", "-q", "--bare", "-b", "main", origin);
  git(folder, "remote", "add", "origin", origin);
  git(folder, "push", "-q", "-u", "origin", "main");
  git(folder, "remote", "set-head", "origin", "main");
  return folder;
}

/** The project of each rule set. */
const RULES = {
  repo: null,
  strict: { mode: "custom", rules: rules({ worktreeKeepWhen: "any-local-files" }) },
  settled: {
    mode: "custom",
    rules: rules({ worktreeAfterDays: null, worktreeSettledAfterDays: 0 }),
  },
  off: { mode: "off" },
  nodelete: { mode: "custom", rules: rules({ worktreeOnDelete: false }) },
  unchanged: { mode: "custom", rules: rules({ worktreeAfterDays: null, worktreeUnchanged: true }) },
} as const;
function rules(change: Json): Json {
  return {
    worktreeKeepWhen: "uncommitted-changes",
    worktreeAfterDays: 1,
    worktreeSettledAfterDays: null,
    worktreeOnMerge: false,
    worktreeOnDelete: true,
    worktreeUnchanged: false,
    ...change,
  };
}
type Project = keyof typeof RULES;

/** A turn, to its end. */
type Turn = (thread: string, id: string) => Promise<unknown[]>;

/** A chat and the folder made for it. */
interface Chat {
  readonly name: string;
  readonly project?: Project;
  /** Made a few days ago, so the age rule is due. */
  readonly fresh?: boolean;
  readonly settled?: "now" | "before";
  readonly archived?: boolean;
  readonly deleted?: boolean;
  readonly branch?: string | null;
  /** Makes the folder; `null` for none. */
  readonly folder?: (at: Place) => string | null;
  /** What happens in it afterwards. */
  readonly after?: (path: string, at: Place) => void;
}
interface Place {
  readonly kind: Kind;
  readonly repo: string;
  readonly managed: string;
  readonly name: string;
  readonly branch: string;
}

const worktree = (at: Place, path = NodePath.join(at.managed, at.name)) => {
  git(at.repo, "worktree", "add", "-q", "-b", at.branch, path, "main");
  return path;
};
const gitDir = (path: string) => git(path, "rev-parse", "--absolute-git-dir");

const CHATS: ReadonlyArray<Chat> = [
  { name: "clean" },
  { name: "dirty", after: (path) => write(NodePath.join(path, "a.txt"), "changed\n") },
  { name: "untracked", after: (path) => write(NodePath.join(path, "new.txt")) },
  { name: "ignored", after: (path) => write(NodePath.join(path, "note.ign")) },
  { name: "strict-ignored", project: "strict", after: (p) => write(NodePath.join(p, "note.ign")) },
  { name: "strict-clean", project: "strict" },
  {
    name: "hidden",
    after: (path) => {
      git(path, "update-index", "--assume-unchanged", "a.txt");
      write(NodePath.join(path, "a.txt"), "secret\n");
    },
  },
  {
    name: "nested",
    after: (path) => {
      const inner = NodePath.join(path, "ignored", "inner");
      write(NodePath.join(inner, "work.txt"));
      git(inner, "init", "-q");
    },
  },
  { name: "locked", after: (path, at) => git(at.repo, "worktree", "lock", path) },
  {
    name: "detached",
    after: (path) => {
      git(path, "checkout", "-q", "--detach");
      git(path, "commit", "-q", "--allow-empty", "-m", "only here");
    },
  },
  { name: "switched", after: (path) => git(path, "checkout", "-q", "-b", "elsewhere") },
  { name: "rebasing", after: (p) => NodeFS.mkdirSync(NodePath.join(gitDir(p), "rebase-merge")) },
  { name: "index-lock", after: (path) => write(NodePath.join(gitDir(path), "index.lock"), "") },
  { name: "unborn", after: (p, at) => git(at.repo, "update-ref", "-d", `refs/heads/${at.branch}`) },
  {
    name: "clone",
    folder: (at) => {
      const path = NodePath.join(at.managed, at.name);
      git(at.managed, "clone", "-q", at.repo, path);
      git(path, "checkout", "-q", "-b", at.branch);
      return path;
    },
  },
  { name: "outside", folder: (at) => worktree(at, NodePath.join(workOf(at.kind), "outside-wt")) },
  {
    name: "link",
    folder: (at) => {
      const real = worktree(at, NodePath.join(at.managed, "link-target"));
      const path = NodePath.join(at.managed, at.name);
      NodeFS.symlinkSync(real, path, "junction");
      return path;
    },
  },
  { name: "outer" },
  { name: "inner", folder: (at) => worktree(at, NodePath.join(at.managed, "outer", "inner")) },
  { name: "shared" },
  {
    name: "shared-second",
    branch: "wt/shared",
    folder: (at) => NodePath.join(at.managed, "shared"),
  },
  { name: "parent" },
  {
    name: "child",
    branch: "wt/other-branch",
    folder: (at) => NodePath.join(at.managed, "parent"),
  },
  { name: "no-branch", branch: null },
  { name: "not-due", fresh: true },
  {
    name: "holds-project",
    after: (path) => write(NodePath.join(path, "ignored", "app", "package.json"), "{}\n"),
  },
  { name: "terminal" },
  { name: "running" },
  { name: "settled-now", project: "settled", settled: "now" },
  { name: "settled-before", project: "settled", settled: "before" },
  { name: "rules-off", project: "off" },
  { name: "deleted", deleted: true },
  { name: "deleted-kept", project: "nodelete", deleted: true },
  { name: "deleted-dirty", deleted: true, after: (p) => write(NodePath.join(p, "new.txt")) },
  { name: "unchanged", project: "unchanged", archived: true },
  {
    name: "ahead",
    project: "unchanged",
    archived: true,
    after: (path) => git(path, "commit", "-q", "--allow-empty", "-m", "mine"),
  },
  {
    name: "submodule",
    after: (path, at) => {
      git(path, "submodule", "add", "-q", `${at.repo}.git`, "dependency");
      git(path, "commit", "-q", "-m", "dependency");
      git(NodePath.join(path, "dependency"), "commit", "-q", "--allow-empty", "-m", "unpushed");
      git(path, "add", "-A");
      git(path, "commit", "-q", "-m", "dependency moved");
    },
  },
  {
    name: "scratch-files",
    branch: null,
    folder: (at) => {
      const path = NodePath.join(baseOf(at.kind), "scratch", at.name);
      write(NodePath.join(path, "notes.md"));
      return path;
    },
  },
  {
    name: "scratch-empty",
    branch: null,
    folder: (at) => {
      const path = NodePath.join(baseOf(at.kind), "scratch", at.name);
      NodeFS.mkdirSync(path, { recursive: true });
      return path;
    },
  },
  { name: "gone", folder: (at) => NodePath.join(at.managed, "never-made") },
  // Git answers part of the questions and then fails.
  { name: "bad-index", after: (p) => write(NodePath.join(gitDir(p), "index"), "not an index") },
];
/** The folders that have to go; every other one has to stay. */
const REMOVED = new Set([
  "clean",
  "ignored",
  "strict-clean",
  "settled-before",
  // The worktree around it stays; this one holds nothing of anyone's.
  "inner",
  "deleted",
  "unchanged",
  "scratch-empty",
]);

interface Entry {
  readonly outcome: string;
  readonly reason: string;
  readonly path: string | null;
  readonly threadTitle: string | null;
  readonly kind: string;
}

async function side(kind: Kind) {
  const state = stateOf(kind);
  NodeFS.mkdirSync(NodePath.dirname(state), { recursive: true });
  const settingsFile = NodePath.join(state, "settings.json");
  // The Rust server makes its state folder itself and refuses one in use.
  if (kind === "rust") await (await start(kind, 0, flags(kind))).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(settingsFile, JSON.stringify({ providers }));

  const projects = Object.fromEntries(
    Object.keys(RULES).map((name) => [name, repository(kind, name)]),
  ) as Record<Project, string>;
  const paths = new Map<string, string | null>();
  for (const chat of CHATS) {
    const project = chat.project ?? "repo";
    const managed = NodePath.join(baseOf(kind), "worktrees", project);
    NodeFS.mkdirSync(managed, { recursive: true });
    const at: Place = {
      kind,
      repo: projects[project],
      managed,
      name: chat.name,
      branch: chat.branch ?? `wt/${chat.name}`,
    };
    const path = chat.folder ? chat.folder(at) : worktree(at);
    paths.set(chat.name, path);
    if (path !== null && chat.after) chat.after(path, at);
  }
  // A worktree no chat owns, old enough to be reported.
  const orphan = NodePath.join(baseOf(kind), "worktrees", "repo", "orphan");
  git(projects.repo, "worktree", "add", "-q", "-b", "wt/orphan", orphan, "main");
  NodeFS.utimesSync(orphan, new Date(daysAgo(2)), new Date(daysAgo(2)));

  const seen: Record<string, unknown> = {};
  const unsafe: string[] = [];
  const withServer = async <T>(
    work: (socket: Awaited<ReturnType<typeof connect>>) => Promise<T>,
  ) => {
    const server = await start(kind, 0, flags(kind));
    try {
      const socket = await connect(server);
      const found = await work(socket);
      socket.close();
      return found;
    } finally {
      if (process.env.DEBUG_CLEANUP) console.log(server.output().slice(-3000));
      await server.stop();
    }
  };
  type Socket = Awaited<ReturnType<typeof connect>>;
  const dispatch = async (socket: Socket, command: Json) => {
    const reply = outcomeOf(
      await socket.call("orchestration.dispatchCommand", command),
      (value) => value,
    ) as { failure?: unknown };
    if (reply.failure !== undefined) {
      throw new Error(`${kind} ${JSON.stringify(command)}: ${JSON.stringify(reply.failure)}`);
    }
  };

  const turnOn =
    (socket: Socket): Turn =>
    async (thread, id) => {
      await dispatch(socket, {
        type: "message.dispatch",
        commandId: id,
        threadId: thread,
        messageId: `m-${id}`,
        text: "Go.",
        attachments: [],
        modelSelection,
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
      });
      let runs: Json[] = [];
      for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(200)) {
        const found = await socket.call("orchestration.getThreadProjection", { threadId: thread });
        runs = (found.exit as { value?: { runs: Json[] } }).value?.runs ?? [];
        if (runs.some((entry) => entry.status === "completed" || entry.status === "failed")) break;
      }
      return runs.map((entry) => entry.status);
    };

  /**
   * Deleted chats' snapshots: in a repository other chats use, under a fork
   * that still shows them, in a repository that cannot be read, after the
   * database knows the chat again, and refs of a chat it never knew.
   */
  async function snapshots() {
    const roots = {
      shared: repository(kind, "snap-shared"),
      forked: repository(kind, "snap-forked"),
      broken: repository(kind, "snap-broken"),
    };
    const chats = {
      "snap-gone": "shared",
      "snap-stays": "shared",
      "snap-source": "forked",
      "snap-unread": "broken",
      "snap-restored": "broken",
    } as const;
    const handMade = (root: string, thread: string) =>
      git(
        root,
        "update-ref",
        `refs/ocean/checkpoints/${Buffer.from(thread).toString("base64url")}/turn/0`,
        "HEAD",
      );
    const named = (ref: string) =>
      ref
        .split("/")
        .map((part) => {
          const decoded = Buffer.from(part, "base64url").toString("utf8");
          return /snap-|never-known/.test(decoded) ? decoded : part;
        })
        .join("/")
        .replaceAll(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "<id>");
    const refs = () =>
      Object.fromEntries(
        Object.entries(roots).map(([name, root]) => [
          name,
          git(root, "for-each-ref", "--format=%(refname)", "refs/ocean/")
            .split("\n")
            .filter(Boolean)
            .map(named)
            .toSorted(),
        ]),
      );
    const scopes = () => {
      const database = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"), {
        readOnly: true,
      });
      const rows = database
        .prepare(
          `SELECT thread_id, count(*) AS count
           FROM orchestration_v2_projection_checkpoint_scopes
           WHERE thread_id LIKE 'snap-%' GROUP BY thread_id ORDER BY thread_id`,
        )
        .all();
      database.close();
      return rows.map((row) => `${String(row["thread_id"])}=${String(row["count"])}`);
    };
    const sweep = async (socket: Socket) => {
      await sleep(5_000);
      // A pass measures every folder first, which takes a slow machine a while.
      const pass = socket.send("server.runStorageCleanup", {});
      await socket.until(pass, (queue) => queue.length > 0, "a cleanup pass", 240_000);
      await sleep(2_000);
    };

    await withServer(async (socket) => {
      for (const [id, root] of Object.entries(roots)) {
        await socket.call("projects.mutate", {
          type: "project.create",
          commandId: `project-snap-${id}`,
          projectId: `snap-${id}`,
          title: id,
          workspaceRoot: root,
        });
      }
      for (const [chat, root] of Object.entries(chats)) {
        await dispatch(socket, {
          type: "thread.create",
          createdBy: "user",
          creationSource: "web",
          commandId: `create-${chat}`,
          threadId: chat,
          projectId: `snap-${root}`,
          title: chat,
          modelSelection,
          runtimeMode: "full-access",
          interactionMode: "default",
          branch: null,
          worktreePath: null,
        });
        seen[`snapshots: turn of ${chat}`] = await turnOn(socket)(chat, `turn-${chat}`);
        handMade(roots[root], chat);
      }
      handMade(roots.shared, "never-known");
      await dispatch(socket, {
        type: "thread.fork",
        commandId: "fork-source",
        sourceThreadId: "snap-source",
        targetThreadId: "snap-fork",
        sourcePoint: { type: "latest_stable" },
        createdBy: "user",
        creationSource: "web",
      });
      await sleep(3_000);
    });
    seen["snapshots: at first"] = refs();

    const database = NodePath.join(state, "statev2.sqlite");
    const backup = NodePath.join(baseOf(kind), "backup.sqlite");
    const copyInto = (from: string, to: string) => {
      for (const suffix of ["-wal", "-shm"]) NodeFS.rmSync(to + suffix, { force: true });
      NodeFS.copyFileSync(from, to);
      if (NodeFS.existsSync(`${from}-wal`)) NodeFS.copyFileSync(`${from}-wal`, `${to}-wal`);
    };
    copyInto(database, backup);
    const head = NodePath.join(roots.broken, ".git", "HEAD");
    NodeFS.renameSync(head, `${head}.off`);
    await withServer(async (socket) => {
      for (const chat of ["snap-gone", "snap-source", "snap-unread", "snap-restored"]) {
        await dispatch(socket, {
          type: "thread.delete",
          commandId: `delete-${chat}`,
          threadId: chat,
        });
      }
      await sweep(socket);
    });
    NodeFS.renameSync(`${head}.off`, head);
    seen["snapshots: after deleting"] = refs();
    seen["snapshots: scopes after deleting"] = scopes();

    // The database from before, where `snap-restored` exists; the others are
    // deleted again.
    copyInto(backup, database);
    await withServer(async (socket) => {
      for (const chat of ["snap-gone", "snap-source", "snap-unread"]) {
        await dispatch(socket, {
          type: "thread.delete",
          commandId: `delete-again-${chat}`,
          threadId: chat,
        });
      }
      await sweep(socket);
    });
    seen["snapshots: after the database was restored"] = refs();
    seen["snapshots: scopes at the end"] = scopes();
    const kept = JSON.stringify(refs());
    for (const chat of ["snap-stays", "snap-source", "snap-restored", "never-known"]) {
      if (!kept.includes(chat)) unsafe.push(`snapshots of ${chat} were removed`);
    }
  }

  await withServer(async (socket) => {
    for (const [id, root] of Object.entries(projects)) {
      await socket.call("projects.mutate", {
        type: "project.create",
        commandId: `project-${id}`,
        projectId: id,
        title: id,
        workspaceRoot: root,
      });
    }
    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "project-inside",
      projectId: "inside",
      title: "inside",
      workspaceRoot: NodePath.join(paths.get("holds-project")!, "ignored", "app"),
    });
    for (const chat of CHATS) {
      await dispatch(socket, {
        type: "thread.create",
        createdBy: "user",
        creationSource: "web",
        commandId: `create-${chat.name}`,
        threadId: chat.name,
        projectId: chat.project ?? "repo",
        title: chat.name,
        modelSelection,
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: chat.branch === undefined ? `wt/${chat.name}` : chat.branch,
        worktreePath: paths.get(chat.name),
      });
      if (chat.settled) {
        await dispatch(socket, {
          type: "thread.settle",
          commandId: `settle-${chat.name}`,
          threadId: chat.name,
        });
      }
      if (chat.archived) {
        await dispatch(socket, {
          type: "thread.archive",
          commandId: `archive-${chat.name}`,
          threadId: chat.name,
        });
      }
      if (chat.deleted) {
        await dispatch(socket, {
          type: "thread.delete",
          commandId: `delete-${chat.name}`,
          threadId: chat.name,
        });
      }
    }
    await sleep(3_000);
  });

  /** Changes a chat's stored record while no server runs. */
  const edit = (chat: string, changes: Record<string, unknown>) => {
    const database = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    const set = Object.keys(changes)
      .map((path) => `'$.${path}', json(?)`)
      .join(", ");
    database
      .prepare(
        `UPDATE orchestration_v2_projection_threads
         SET payload_json = json_set(payload_json, ${set}) WHERE thread_id = ?`,
      )
      .run(...Object.values(changes).map((value) => JSON.stringify(value)), chat);
    database.close();
  };
  for (const chat of CHATS) {
    if (!chat.fresh) edit(chat.name, { createdAt: daysAgo(3), updatedAt: daysAgo(3) });
    if (chat.settled === "before") edit(chat.name, { settledAt: daysAgo(2) });
  }
  edit("child", {
    "lineage.parentThreadId": "parent",
    "lineage.relationshipToParent": "subagent",
    "lineage.rootThreadId": "parent",
  });

  const left = () =>
    Object.fromEntries(
      [...paths].map(([name, path]) => [name, path !== null && NodeFS.existsSync(path)]),
    );
  const before = left();
  const tidy = (text: string) =>
    text
      .replaceAll(baseOf(kind), "<base>")
      .replaceAll(baseOf(kind).replaceAll("\\", "/"), "<base>")
      .replaceAll(workOf(kind), "<work>")
      .replaceAll(workOf(kind).replaceAll("\\", "/"), "<work>");

  await withServer(async (socket) => {
    const terminal = paths.get("terminal")!;
    await socket.call("terminal.open", {
      threadId: "terminal",
      terminalId: "default",
      cwd: terminal,
      worktreePath: terminal,
      cols: 80,
      rows: 24,
    });
    await dispatch(socket, {
      type: "message.dispatch",
      commandId: "run",
      threadId: "running",
      messageId: "m-run",
      text: "keep this turn open",
      attachments: [],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    await sleep(5_000);
    // Settled again now: under a minute ago keeps the folder.
    await dispatch(socket, {
      type: "thread.unsettle",
      commandId: "unsettle",
      threadId: "settled-now",
      reason: "user",
    });
    await dispatch(socket, {
      type: "thread.settle",
      commandId: "settle-again",
      threadId: "settled-now",
    });

    const stream = socket.send("server.getStorageCleanupReport", {});
    const passes = () =>
      socket.events(stream).filter((event) => event !== null && "trigger" in event);
    // The stream starts with whichever pass ran last: only one begun after the
    // rules are saved has applied them.
    const savedAt = Date.now();
    const applied = () =>
      passes().find((pass) => Date.parse((pass as { startedAt: string }).startedAt) >= savedAt);
    const changed = outcomeOf(
      await socket.call("server.updateSettings", {
        patch: {
          storageCleanup: rules({}),
          projectSettingsOverrides: Object.fromEntries(
            Object.entries(RULES).flatMap(([id, own]) =>
              own === null ? [] : [[id, { worktreeCleanup: own }]],
            ),
          ),
        },
      }),
      () => "saved",
    );
    seen["rules saved"] = changed;
    const deadline = Date.now() + 240_000;
    while (applied() === undefined && Date.now() < deadline) await sleep(200);
    await sleep(3_000);
    const report = applied() as { entries: Entry[]; counts: Json } | undefined;
    if (report === undefined) throw new Error(`${kind}: no report`);
    for (const entry of report.entries) {
      // Deleted chats share one title, so the folder names the entry.
      seen[`report: ${tidy(entry.path ?? "")} (${entry.threadTitle ?? "no chat"})`] = {
        kind: entry.kind,
        outcome: entry.outcome,
        reason: tidy(entry.reason),
      };
    }
    seen["counts"] = report.counts;
  });

  const after = left();
  for (const [name, stayed] of Object.entries(after)) {
    if (!before[name]) continue;
    seen[`left: ${name}`] = stayed;
    if (stayed === REMOVED.has(name)) unsafe.push(`${name} ${stayed ? "stayed" : "was removed"}`);
  }
  seen["left: orphan"] = NodeFS.existsSync(orphan);

  // A turn on a removed worktree checks its branch out again.
  await withServer(async (socket) => {
    const path = paths.get("clean")!;
    seen["restored: run"] = await turnOn(socket)("clean", "again");
    seen["restored: file"] = NodeFS.existsSync(NodePath.join(path, "a.txt"));
    seen["restored: branch"] = NodeFS.existsSync(path)
      ? git(path, "rev-parse", "--abbrev-ref", "HEAD")
      : null;
  });

  await snapshots();
  return { seen, unsafe };
}

const node = await side("node");
const rust = await side("rust");
NodeFS.writeFileSync(
  NodePath.join(run, "seen.json"),
  JSON.stringify({ node: node.seen, rust: rust.seen }, null, 1),
);
/** Rust keeps what Node's extra code would handle; each is named. */
const KNOWN: ReadonlyMap<string, string> = new Map();
let passed = 0;
let failed = 0;
let known = 0;
for (const name of new Set([...Object.keys(node.seen), ...Object.keys(rust.seen)])) {
  const [left, right] = [JSON.stringify(node.seen[name]), JSON.stringify(rust.seen[name])];
  if (left === right) passed += 1;
  else if (KNOWN.has(name)) {
    known += 1;
    console.log(`known  ${name}: ${KNOWN.get(name)}`);
  } else {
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
console.log(
  `Worktree cleanup socket comparison: ${passed} passed, ${failed} failed, ${known} known differences.`,
);
process.exitCode = failed === 0 ? 0 : 1;
