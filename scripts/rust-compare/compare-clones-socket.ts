#!/usr/bin/env node
// Clones repositories for new projects through the Node server and the Rust
// server, one after the other at the same paths, from a local bare remote, and
// compares replies, the clone list, what is on disk and the projects.
//
//   node scripts/rust-compare/compare-clones-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("clones");

const work = NodePath.join(run, "work");
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  "[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n",
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

function git(cwd: string, ...gitArgs: string[]): string {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
  };
  const result = NodeChildProcess.spawnSync("git", gitArgs, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}

const at = (...parts: string[]) => NodePath.join(work, ...parts);

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(at("source", "pkg"), { recursive: true });
  git(at("source"), "init");
  NodeFS.writeFileSync(at("source", "pkg", "app.txt"), "app\n");
  git(at("source"), "add", "-A");
  git(at("source"), "commit", "-m", "one");
  git(work, "clone", "--bare", at("source"), at("origin.git"));
  NodeFS.mkdirSync(at("busy"));
  NodeFS.writeFileSync(at("busy", "file.txt"), "kept\n");
  NodeFS.writeFileSync(at("a-file"), "file\n");

  const steps: Array<[string, unknown]> = [];
  const spellings = (folder: string) => [
    folder.replaceAll("\\", "\\\\"),
    folder.replaceAll("\\", "/"),
    folder,
  ];
  const normalise = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null, (key, part: unknown) =>
      key === "cause" || key === "traceId" || key === "sequence" || key === "detail"
        ? undefined
        : part !== null && typeof part === "object" && !Array.isArray(part)
          ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)))
          : part,
    );
    for (const spelling of spellings(run)) text = text.replaceAll(spelling, "<run>");
    return JSON.parse(text.replaceAll(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>"));
  };
  const record = (name: string, value: unknown) => steps.push([name, normalise(value)]);
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const result = outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
      // The error's words are compared apart from Git's own, which vary.
      record(name, result.failure === "Die" ? { failure: "Die" } : result);
      return result;
    };
    const watching = socket.send("subscribeProjectClones", {});
    const listed = () => (socket.events(watching).at(-1) ?? []) as unknown as Json[];
    const settled = async (project: string) => {
      await socket.until(
        watching,
        () =>
          (listed() as Json[]).some(
            (clone) => clone.projectId === project && clone.phase !== "running",
          ),
        `${kind} ${project} to settle`,
      );
      return listed();
    };
    const clone = (name: string, project: string, more: Json) =>
      call(name, "projectClone.start", {
        projectId: project,
        title: project,
        createdAt: "2026-01-01T00:00:00.000Z",
        remoteUrl: at("origin.git"),
        ...more,
      });
    const tree = (folder: string) =>
      NodeFS.existsSync(folder) ? NodeFS.readdirSync(folder).toSorted() : "missing";
    const launch = (name: string, project: string) =>
      call(name, "orchestration.launchThread", {
        commandId: `launch-${name}`,
        projectId: project,
        title: "t",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "approval-required",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
      }).then(() => undefined);

    await clone("start", "plain", { destinationPath: at("plain") });
    record("start: done", await settled("plain"));
    record("start: on disk", [tree(at("plain")), tree(at("plain", "pkg"))]);
    await clone("same destination again", "again", { destinationPath: at("plain") });
    await clone("subdirectory", "sub", { destinationPath: at("sub"), subdirectory: "pkg" });
    record(
      "subdirectory: done",
      (await settled("sub")).map((entry) => entry.phase),
    );
    await clone("missing subdirectory", "nosub", {
      destinationPath: at("nosub"),
      subdirectory: "nothing",
    });
    await settled("nosub");
    await clone("folder with files", "busy", { destinationPath: at("busy") });
    await clone("a file", "file", { destinationPath: at("a-file") });
    await clone("no address", "none", { destinationPath: at("none"), remoteUrl: undefined });
    record("refused: on disk", [tree(at("busy")), tree(at("none"))]);

    await clone("bad remote", "bad", { destinationPath: at("bad"), remoteUrl: at("nowhere.git") });
    record(
      "bad remote: failed",
      (await settled("bad")).map((entry) => [entry.projectId, entry.phase]),
    );
    await launch("launch in a failed clone", "bad");
    await call("thread in a failed clone", "orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "c-thread",
      threadId: "thread:x",
      projectId: "bad",
      title: "t",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    await call("cancel a failed clone", "projectClone.cancel", { projectId: "bad" });
    await call("cancel nothing", "projectClone.cancel", { projectId: "nobody" });
    await call("retry a done clone", "projectClone.retry", { projectId: "plain" });
    git(work, "clone", "--bare", at("source"), at("nowhere.git"));
    await call("retry", "projectClone.retry", { projectId: "bad" });
    await sleep(100);
    record(
      "retry: done",
      (await settled("bad")).map((entry) => [entry.projectId, entry.phase]),
    );
    record("retry: on disk", tree(at("bad")));

    NodeFS.rmSync(at("nowhere.git"), { recursive: true, force: true });
    await clone("doomed", "doomed", {
      destinationPath: at("doomed"),
      remoteUrl: at("nowhere.git"),
    });
    await settled("doomed");
    NodeFS.writeFileSync(at("doomed", "mine.txt"), "mine\n");
    await call("retry over files", "projectClone.retry", { projectId: "doomed" });
    await call("delete the project", "projects.mutate", {
      type: "project.delete",
      commandId: "c-delete",
      projectId: "doomed",
    });
    await sleep(200);
    record(
      "delete: list",
      listed().map((entry) => entry.projectId),
    );
    record("delete: files kept", tree(at("doomed")));

    const snapshot = socket.send("orchestration.subscribeShell", {});
    const first = await socket.until(snapshot, (queue) => queue.length > 0, "shell");
    const projects = (first[0] as { snapshot?: { projects?: Json[] } }).snapshot?.projects ?? [];
    record(
      "projects",
      projects.map((entry) => [entry.id, entry.title, entry.workspaceRoot]),
    );
    socket.close();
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
console.log(`\nProject clone comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
