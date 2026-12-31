#!/usr/bin/env node
// Adds project folders that hold other repositories to the Node server and the
// Rust server, one after the other at the same paths, and compares the folders
// each tracks, the refusals and the changes people make to them.
//
//   node scripts/rust-compare/compare-project-folders-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("project-folders");

const work = NodePath.join(run, "work");
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  '[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[protocol "file"]\n\tallow = always\n',
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";

function git(cwd: string, ...gitArgs: string[]) {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
  };
  const result = NodeChildProcess.spawnSync("git", gitArgs, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
}
const at = (...parts: string[]) => NodePath.join(work, ...parts);
function write(file: string, content: string) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
}
function repository(folder: string) {
  NodeFS.mkdirSync(folder, { recursive: true });
  git(folder, "init");
  write(NodePath.join(folder, "file.txt"), "file\n");
  git(folder, "add", "-A");
  git(folder, "commit", "-m", "one");
}

function seed() {
  repository(at("outside"));
  repository(at("lib-source"));
  // A repository holding repositories in the places Node looks and does not.
  repository(at("mono"));
  repository(at("mono", "direct"));
  repository(at("mono", "src", "wrapped"));
  repository(at("mono", "packages", "deep", "too-deep"));
  repository(at("mono", ".hidden-repo"));
  repository(at("mono", ".cache", "inside-hidden"));
  repository(at("mono", "node_modules", "module"));
  repository(at("mono", "vendor", "skipped"));
  repository(at("mono", "Zeta"));
  git(at("mono"), "submodule", "add", at("lib-source"), "lib");
  git(at("mono"), "worktree", "add", "-b", "linked", at("mono", "linked"));
  NodeFS.symlinkSync(at("mono"), at("mono", "itself"), "junction");
  NodeFS.symlinkSync(at("outside"), at("mono", "elsewhere"), "junction");
  write(at("mono", "ocean.json"), '{ "ignoreRepositories": ["vendor"] }\n');

  // A plain folder of repositories with a workspace file.
  repository(at("plain", "one"));
  repository(at("plain", "two"));
  write(
    at("plain", "all.code-workspace"),
    `// comments are allowed
{ "folders": [{ "path": "two", "name": "Second" }, { "path": "../outside" }, { "path": "gone" }, { "path": "." },], }`,
  );

  // A repository linked to itself only.
  repository(at("looped"));
  NodeFS.symlinkSync(at("looped"), at("looped", "again"), "junction");

  // A folder holding only a repository's metadata and worktrees.
  git(work, "clone", "--bare", at("lib-source"), at("container", ".bare"));
  write(at("container", ".git"), "gitdir: ./.bare\n");
  git(at("container", ".bare"), "worktree", "add", at("container", "main"), "main");

  NodeFS.mkdirSync(at("added", "plain-folder"), { recursive: true });
  write(at("added", "a-file"), "file\n");
}

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(work, { recursive: true });
  seed();
  const steps: Array<[string, unknown]> = [];
  const spellings = [run.replaceAll("\\", "\\\\"), run.replaceAll("\\", "/"), run];
  const normalise = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null, (key, part: unknown) =>
      key === "cause" || key === "traceId" || key === "repositoryIdentity"
        ? undefined
        : part !== null && typeof part === "object" && !Array.isArray(part)
          ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)))
          : part,
    );
    for (const spelling of spellings) text = text.replaceAll(spelling, "<run>");
    return JSON.parse(text.replaceAll(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>"));
  };
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    let count = 0;
    const mutate = async (name: string, mutation: Json) => {
      count++;
      const reply = await socket.call("projects.mutate", {
        commandId: `command-${count}`,
        ...mutation,
      });
      const result = outcomeOf(reply, (value) => value) as {
        failure?: string;
        success?: Json;
        error?: Json;
      };
      steps.push([
        name,
        normalise(
          result.failure === "Die"
            ? { failure: "Die" }
            : result.success !== undefined
              ? {
                  workspaceRoot: result.success.workspaceRoot,
                  trackedFolders: result.success.trackedFolders,
                }
              : result.error,
        ),
      ]);
    };
    const create = (name: string, root: string, more: Json = {}) =>
      mutate(`create ${name}`, {
        type: "project.create",
        projectId: name,
        title: name,
        workspaceRoot: root,
        ...more,
      });
    const update = (name: string, project: string, more: Json) =>
      mutate(name, { type: "project.update", projectId: project, ...more });

    await create("mono", at("mono"));
    await create("plain", at("plain"));
    await create("looped", at("looped"));
    await create("container", at("container"));
    await create("worktree-of-container", at("container", "main"));
    const added = { path: at("added", "plain-folder"), name: "  Plain  " };
    await update("add a folder", "looped", { trackFolders: [added] });
    await update("add it again", "looped", { trackFolders: [added] });
    await update("add the project itself", "looped", {
      trackFolders: [{ path: at("looped"), name: "me" }],
    });
    await update("add through a link to itself", "looped", {
      trackFolders: [{ path: at("looped", "again"), name: "me" }],
    });
    await update("add a parent", "looped", { trackFolders: [{ path: work, name: "up" }] });
    await update("add a relative path", "looped", {
      trackFolders: [{ path: "relative", name: "r" }],
    });
    await update("add a missing folder", "looped", {
      trackFolders: [{ path: at("nowhere"), name: "n" }],
    });
    await update("add a file", "looped", {
      trackFolders: [{ path: at("added", "a-file"), name: "f" }],
    });
    await update("list one twice", "looped", {
      trackedFolders: [added, added],
    });
    await update("a blank name", "looped", { trackedFolders: [{ path: added.path, name: " " }] });
    await update("remove it", "looped", { untrackFolders: [added.path] });
    await update("replace all", "looped", {
      trackedFolders: [{ path: at("outside"), name: "out" }],
    });
    await update("rename only", "mono", { title: "Renamed" });
    await update("move the root", "looped", { workspaceRoot: at("plain", "one") });
    await update("move onto another project", "looped", { workspaceRoot: at("mono") });
    await create("with folders", at("added"), {
      trackedFolders: [
        { path: at("outside"), name: "out", discovered: true },
        { path: at("lib-source"), name: "lib" },
      ],
    });

    // A repository cloned in later shows up once the project is read again.
    repository(at("plain", "three"));
    // Both servers look at most every 30 seconds.
    await sleep(31_000);
    await update("read it again", "plain", { title: "plain" });
    await sleep(4_000);
    const again = await connect(server);
    const snapshot = again.send("orchestration.subscribeShell", {});
    const first = await again.until(snapshot, (queue) => queue.length > 0, "shell again");
    const projects = (first[0] as { snapshot?: { projects?: Json[] } }).snapshot?.projects ?? [];
    steps.push([
      "projects",
      normalise(projects.map((entry) => [entry.title, entry.workspaceRoot, entry.trackedFolders])),
    ]);
    socket.close();
    again.close();
  } finally {
    await server.stop();
  }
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
  return steps;
}

const node = await scenario("node");
const rust = await scenario("rust");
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
console.log(`\nProject folders comparison: ${node.length - failed} passed, ${failed} failed.`);
// The junctions go first, so nothing is followed out of the folder.
for (const kind of ["node", "rust"]) {
  for (const link of ["mono/itself", "mono/elsewhere", "looped/again"]) {
    try {
      NodeFS.unlinkSync(NodePath.join(`${work}-${kind}`, link));
    } catch {
      // Already gone.
    }
  }
}
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
