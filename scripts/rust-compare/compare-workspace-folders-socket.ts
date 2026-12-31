#!/usr/bin/env node
// Lists a project's folders and scans a folder on the Node server and the Rust
// server over their real sockets, each on its own copy of the same tree.
//
//   node scripts/rust-compare/compare-workspace-folders-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } =
  openWorkspace("workspace-folders");

const git = (cwd: string, ...args: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", ...args],
    { cwd, encoding: "utf8" },
  );
  if (done.status) throw new Error(`git ${args.join(" ")}: ${done.stderr}`);
};

const write = (path: string, contents: string) => {
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, contents);
};

function repository(folder: string, commit = true) {
  NodeFS.mkdirSync(folder, { recursive: true });
  git(folder, "init", "-q", "-b", "main");
  if (!commit) return;
  write(NodePath.join(folder, "file.txt"), "x\n");
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "first");
}

function build(kind: Kind) {
  const base = NodePath.join(run, `folders-${kind}`);
  const root = NodePath.join(base, "project");
  repository(NodePath.join(root, "api"));
  repository(NodePath.join(root, "Web"));
  repository(NodePath.join(root, "unborn"), false);
  repository(NodePath.join(root, "packages", "one"));
  repository(NodePath.join(root, ".github"));
  repository(NodePath.join(root, "node_modules", "dep"));
  repository(NodePath.join(root, "vendored"));
  repository(NodePath.join(root, "too", "deep", "repo"));
  write(NodePath.join(root, "plain", "note.txt"), "x\n");
  write(NodePath.join(root, "broken", ".git"), "gitdir: nowhere\n");
  write(
    NodePath.join(root, ".gitmodules"),
    '[submodule "vendored"]\n\tpath = vendored\n\turl = ../vendored\n',
  );
  const outside = NodePath.join(base, "outside");
  repository(NodePath.join(outside, "shared"));
  write(NodePath.join(outside, "docs", "a.md"), "x\n");
  write(NodePath.join(root, "a-broken.code-workspace"), "{ not json");
  write(
    NodePath.join(root, "b.code-workspace"),
    `{
  // Comments and trailing commas are allowed.
  "folders": [
    { "path": "../outside/shared", "name": " Shared " },
    { "path": "../outside/docs" },
    { "path": "../outside/gone" },
    { "path": "." },
    { "path": ".." },
    { "path": "api", "name": "API again" },
    { "name": "no path" },
  ],
}
`,
  );
  const second = NodePath.join(base, "second");
  write(NodePath.join(second, "mix.exs"), "x\n");
  repository(NodePath.join(second, "deps", "one"));
  repository(NodePath.join(second, "apps", "two"));
  write(NodePath.join(second, "ocean.json"), '{"ignoreRepositories":["apps/two"]}\n');
  write(NodePath.join(base, "a-file"), "x\n");
  return { base, root, outside, second };
}

async function ask(kind: Kind) {
  const { base, root, outside, second } = build(kind);
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const spellings = [
      [base, "<tree>"],
      [base.replaceAll("\\", "/"), "<tree>"],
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
      const result = outcomeOf(await on.call(tag, payload), normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };
    const register = async (id: string, workspaceRoot: string, more: Json = {}) => {
      await call("register", "projects.mutate", {
        type: "project.create",
        commandId: `c-${id}`,
        projectId: id,
        title: id,
        workspaceRoot,
        ...more,
      });
      steps.pop();
    };
    const tracked = [
      { path: NodePath.join(outside, "shared"), name: "shared" },
      { path: NodePath.join(outside, "docs"), name: "docs" },
    ];
    await register("p1", root, { trackedFolders: tracked });
    await register("p2", second);
    await call("list", "workspace.listFolders", { projectId: "p1" });
    NodeFS.rmSync(NodePath.join(outside, "docs"), { recursive: true });
    await call("list with a folder gone", "workspace.listFolders", { projectId: "p1" });
    await call("list ignoring one", "workspace.listFolders", { projectId: "p2" });
    await call("list unknown project", "workspace.listFolders", { projectId: "nope" });
    await call("list without a project", "workspace.listFolders", { projectId: " " });

    const scan = (name: string, workspaceRoot: string) =>
      call(`scan ${name}`, "workspace.scanFolders", { workspaceRoot });
    await scan("project", root);
    await scan("with forward slashes and spaces", `  ${root.replaceAll("\\", "/")}/  `);
    await scan("elixir project", second);
    await scan("outside", outside);
    await scan("a repository", NodePath.join(root, "api"));
    await scan("missing", NodePath.join(base, "nope"));
    await scan("a file", NodePath.join(base, "a-file"));
    await scan("blank", "   ");

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("list without permission", "workspace.listFolders", { projectId: "p1" }, narrow);
    await call("scan without permission", "workspace.scanFolders", { workspaceRoot: root }, narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Workspace folders", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
