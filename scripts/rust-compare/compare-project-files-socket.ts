#!/usr/bin/env node
// Writes project files, lists folders and lists ignored files on the Node server
// and the Rust server, over their real sockets. Each server works on its own
// copy of the same tree, and the bytes left on disk are compared too.
//
//   node scripts/rust-compare/compare-project-files-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("project-files");

const git = (cwd: string, ...args: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", ...args],
    { cwd, encoding: "utf8" },
  );
  if (done.status) throw new Error(`git ${args.join(" ")}: ${done.stderr}`);
};
const junction = (link: string, target: string) => {
  if (NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", link, target]).status) {
    throw new Error("junction setup failed");
  }
};
const junctions: string[] = [];

/** One server's copy of the folders the requests name. */
function build(kind: Kind) {
  const base = NodePath.join(run, `tree-${kind}`);
  const root = NodePath.join(base, "repo");
  const write = (path: string, contents: string | Buffer) => {
    const target = NodePath.join(base, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
  };
  const link = (from: string, to: string) => {
    junction(NodePath.join(base, from), NodePath.join(base, to));
    junctions.push(NodePath.join(base, from));
  };
  write("repo/.gitignore", "node_modules/\n*.log\nsecret.env\nbuild/\n[[]id]/skip.txt\n");
  write("repo/a.txt", "one\n");
  write("repo/sub/b.txt", "two\n");
  write("repo/sub/c.log", "log\n");
  write("repo/bom.txt", "\ufeffwith bom\n");
  write("repo/bin.dat", Buffer.from([0, 1, 2]));
  write("repo/node_modules/pkg/index.js", "x");
  write("repo/build/out.js", "x");
  write("repo/secret.env", "TOKEN=fake\n");
  write("repo/config/local.log", "log\n");
  write("repo/[id]/page.tsx", "x");
  write("repo/[id]/skip.txt", "x");
  write("repo/i/page.tsx", "x");
  for (let index = 0; index < 120; index++) write(`repo/many/f${index}.txt`, "x");
  write("repo/many/untracked.log", "x");
  write("repo/nested/inner.log", "x");
  write("repo/nested/.gitignore", "*.tmp\n");
  write("repo/nested/a.tmp", "x");
  write("repo/nested/keep.md", "x");
  write("outside/secret.txt", "outside\n");
  write("repo/bare.git/HEAD", "ref: refs/heads/main\n");
  write("repo/bare.git/config", "[core]\n");
  NodeFS.mkdirSync(NodePath.join(root, "bare.git", "objects"), { recursive: true });
  NodeFS.mkdirSync(NodePath.join(root, "bare.git", "refs"), { recursive: true });
  git(root, "init", "-q", "-b", "main");
  git(root, "add", "-f", ".gitignore", "a.txt", "sub/b.txt", "bom.txt", "i/page.tsx");
  git(root, "add", "[id]/page.tsx", "many");
  git(root, "commit", "-q", "-m", "first");
  write("plain/file.txt", "no git\n");
  write("unknown/file.txt", "unregistered\n");
  const links = () => {
    link("repo/out", "outside");
    link("repo/in", "repo/sub");
    link("repo/loop", "repo");
    link("repo/gone", "outside");
  };
  return { base, root, links };
}

const revision = (text: string) =>
  `${text.length}:${NodeCrypto.createHash("sha256").update(text).digest("hex")}`;

async function ask(kind: Kind) {
  const { base, root, links } = build(kind);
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
    for (const [id, path] of [
      ["p1", root],
      ["p2", NodePath.join(base, "plain")],
    ]) {
      await call(`register ${id}`, "projects.mutate", {
        type: "project.create",
        commandId: id,
        projectId: id,
        title: id,
        workspaceRoot: path,
      });
      steps.pop();
    }
    // Made once the project exists, so registering it stays a plain folder.
    git(NodePath.join(root, "nested"), "init", "-q", "-b", "main");
    links();

    const list = (name: string, directoryPath: string, cwd = root) =>
      call(`list ${name}`, "projects.listEntries", { cwd, directoryPath });
    await list("root", "");
    await list("folder", "sub");
    await list("ignored folder", "node_modules");
    await list("many files", "many");
    await list("glob names", "[id]");
    await list("nested repository", "nested");
    await list("link inside", "in");
    await list("link outside", "out");
    await list("link to itself", "loop");
    await list("inside a link to itself", "loop/sub");
    await list("git folder", ".git");
    await list("above", "..");
    await list("absolute", base);
    await list("missing", "nowhere");
    await list("a file", "a.txt");
    await list("plain folder", "", NodePath.join(base, "plain"));
    await list("unregistered folder", "", NodePath.join(base, "unknown"));
    await list("missing project", "", NodePath.join(base, "nope"));
    await list("a file as project", "", NodePath.join(root, "a.txt"));

    const ignored = (name: string, payload: Json) =>
      call(`ignored ${name}`, "projects.listIgnoredFiles", payload);
    await ignored("all", { cwd: root });
    await ignored("query", { cwd: root, query: "LOG" });
    await ignored("no match", { cwd: root, query: "zzz" });
    await ignored("folder without git", { cwd: NodePath.join(base, "plain") });
    await ignored("missing", { cwd: NodePath.join(base, "nope") });
    await ignored("bad query", { cwd: root, query: "q".repeat(257) });

    const bytes = (path: string) => {
      try {
        return NodeFS.readFileSync(path).toString("base64");
      } catch {
        return null;
      }
    };
    const save = async (name: string, payload: Json, disk?: string) => {
      await call(`write ${name}`, "projects.writeFile", payload);
      if (disk !== undefined) steps.push([`disk ${name}`, bytes(NodePath.join(base, disk))]);
    };
    const to = (relativePath: string, contents: string, more: Json = {}, cwd = root) => ({
      cwd,
      relativePath,
      contents,
      ...more,
    });
    await save("new file", to("new.txt", "hello\n"), "repo/new.txt");
    await save("new folders", to("x/y/z.txt", "deep"), "repo/x/y/z.txt");
    await save("over", to("a.txt", "changed\n"), "repo/a.txt");
    await save("backslashes", to("x\\y\\w.txt", "w"), "repo/x/y/w.txt");
    await save("spaced cwd", to("new.txt", "again\n", {}, `  ${root}  `), "repo/new.txt");
    await save("keeps the mark", to("bom.txt", "still\n"), "repo/bom.txt");
    await save("own mark", to("bom.txt", "\ufeffown\n"), "repo/bom.txt");
    await save(
      "expected text",
      to("a.txt", "next\n", { ifRevisions: [revision("changed\n")] }),
      "repo/a.txt",
    );
    await save(
      "stale text",
      to("a.txt", "lost\n", { ifRevisions: [revision("changed\n")] }),
      "repo/a.txt",
    );
    await save("already written", to("a.txt", "next\n", { ifRevisions: [] }), "repo/a.txt");
    await save(
      "marked file compared without the mark",
      to("bom.txt", "after\n", { ifRevisions: [revision("own\n")] }),
      "repo/bom.txt",
    );
    await save("deleted meanwhile", to("gone.txt", "x", { ifRevisions: [revision("y")] }));
    await save("binary on disk", to("bin.dat", "x", { ifRevisions: [revision("y")] }));
    await save("above the root", to("../escape.txt", "x"), "escape.txt");
    await save("above through a folder", to("sub/../../escape.txt", "x"), "escape.txt");
    await save("the root itself", to(".", "x"));
    await save("absolute", to(NodePath.join(base, "abs.txt"), "x"), "abs.txt");
    await save("link outside", to("out/new.txt", "x"), "outside/new.txt");
    await save("link outside over", to("out/secret.txt", "x"), "outside/secret.txt");
    await save("link inside", to("in/via.txt", "v"), "repo/sub/via.txt");
    await save("git folder", to(".git/config", "x"));
    await save("git folder spelled", to(".GIT./hooks", "x"));
    await save("short git name", to("git~1/x", "x"));
    await save("stream of git", to(".git::$INDEX_ALLOCATION/x", "x"));
    await save("renamed bare repository", to("bare.git/config", "x"), "repo/bare.git/config");
    await save("nested repository", to("nested/.git/config", "x"));
    await save("a folder", to("sub", "x"));
    await save("under a file", to("a.txt/x", "x"));
    await save("unknown folder", to("f.txt", "x", {}, NodePath.join(base, "unknown")));
    await save("missing folder", to("f.txt", "x", {}, NodePath.join(base, "nope")));
    await save("inside a project", to("f.txt", "x", {}, NodePath.join(root, "sub")));
    await save(
      "link to a project is that project",
      to("linked.txt", "x", {}, NodePath.join(root, "loop")),
      "repo/linked.txt",
    );
    await save("empty path", to("", "x"));
    await save("no contents", { cwd: root, relativePath: "a.txt" });

    // Folders outside every project: the managed worktrees, a chosen worktrees
    // folder and a thread's own worktree.
    const serverHome = kind === "node" ? NodePath.join(run, "node") : run;
    const managed = NodePath.join(serverHome, "worktrees", "repo", `${kind}-made`);
    NodeFS.mkdirSync(managed, { recursive: true });
    spellings.unshift([managed, "<managed>"], [managed.replaceAll("\\", "/"), "<managed>"]);
    await save("managed worktree", to("m.txt", "m", {}, managed));
    const chosen = NodePath.join(base, "chosen");
    NodeFS.mkdirSync(NodePath.join(chosen, "w"), { recursive: true });
    await save("before the folder is chosen", to("c.txt", "c", {}, NodePath.join(chosen, "w")));
    await call("choose a worktrees folder", "server.updateSettings", {
      patch: { worktreesDirectory: chosen },
    });
    steps.pop();
    await save("chosen worktrees folder", to("c.txt", "c", {}, NodePath.join(chosen, "w")));

    const own = NodePath.join(base, "own-worktree");
    git(root, "worktree", "add", "-q", "-b", "own", own);
    await save("worktree no thread uses", to("o.txt", "o", {}, own), "own-worktree/o.txt");
    await call("thread in the worktree", "orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "t",
      threadId: "t1",
      projectId: "p1",
      title: "t",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: "own",
      worktreePath: own,
      createdBy: "user",
      creationSource: "web",
    });
    steps.pop();
    await save("thread's worktree", to("o.txt", "o", {}, own), "own-worktree/o.txt");

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("write without permission", "projects.writeFile", to("n.txt", "n"), narrow);
    await call("list without permission", "projects.listEntries", { cwd: root }, narrow);
    await call("ignored without permission", "projects.listIgnoredFiles", { cwd: root }, narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Project files", node, rust, args.includes("--show"));
for (const link of junctions) NodeFS.rmdirSync(link);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
