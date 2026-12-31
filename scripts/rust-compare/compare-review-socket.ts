#!/usr/bin/env node
// Reads what the diff and right panels read (`review.getDiffPreview`,
// `getDiffFileContents`, `getBranchCommits`) from the Node server and the Rust
// server over their real sockets. Each server works on its own copy of the same
// repositories, made with fixed dates so object ids match.
//
//   node scripts/rust-compare/compare-review-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args, outcomeOf } = openWorkspace("review");

const config = NodePath.join(run, "gitconfig");
NodeFS.writeFileSync(config, "[core]\n\tautocrlf = false\n[init]\n\tdefaultBranch = main\n");
const gitEnv = { GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: config };
const fixed = "2026-01-02T03:04:05Z";

const git = (cwd: string, ...args: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", ...args],
    {
      cwd,
      encoding: "utf8",
      env: { ...process.env, ...gitEnv, GIT_AUTHOR_DATE: fixed, GIT_COMMITTER_DATE: fixed },
    },
  );
  if (done.status) throw new Error(`git ${args.join(" ")}: ${done.stderr}`);
  return done.stdout.trim();
};

/** One server's copy of the repositories the requests name. */
function build(kind: Kind) {
  const base = NodePath.join(run, `tree-${kind}`);
  const root = NodePath.join(base, "repo");
  const write = (path: string, contents: string | Buffer) => {
    const target = NodePath.join(base, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
  };
  const lines = (from: number, to: number, word = "line") =>
    Array.from({ length: to - from }, (_, at) => `${word} ${from + at}\n`).join("");

  NodeFS.mkdirSync(root, { recursive: true });
  git(root, "init", "-q", "-b", "main");
  write("repo/.gitattributes", "auto.txt text=auto\nident.c ident\nwide.txt eol=crlf\n");
  write("repo/.gitignore", "*.log\n");
  write("repo/keep.txt", lines(0, 20));
  write("repo/gone.txt", "going\n");
  write("repo/old name.txt", lines(0, 30, "moved"));
  write("repo/pure.txt", lines(0, 30, "pure"));
  write("repo/space.txt", "a b c\n  indented\n");
  write("repo/bin.dat", Buffer.from([0, 1, 2, 3]));
  write("repo/picture.png", "not really\na picture\n");
  write("repo/auto.txt", "crlf\r\nkept\r\n");
  write("repo/ident.c", "/* $Id$ */\nint a;\n");
  write("repo/wide.txt", "w1\nw2\n");
  write("repo/sub/caf\u00e9 \u00fc.txt", "caf\u00e9\n");
  write("repo/history.txt", "v1\n");
  git(root, "add", "-A");
  git(root, "commit", "-q", "-m", "first");
  git(root, "checkout", "-q", "-b", "feature");
  write("repo/history.txt", "v1\nv2\n");
  write("repo/added-on-branch.txt", "new on the branch\n");
  git(root, "add", "-A");
  git(root, "commit", "-q", "-m", "second change on the branch");
  git(root, "mv", "pure.txt", "branch-pure.txt");
  write("repo/bin.dat", Buffer.from([0, 9, 9, 9]));
  git(root, "add", "-A");
  git(root, "commit", "-q", "-m", `third ${"\u{1f468}\u200d\u{1f469}\u200d\u{1f467}".repeat(60)}`);

  // The working tree.
  write("repo/keep.txt", lines(0, 8) + "changed\n" + lines(9, 22));
  NodeFS.rmSync(NodePath.join(root, "gone.txt"));
  git(root, "mv", "old name.txt", "new name.txt");
  write("repo/new name.txt", lines(0, 29, "moved") + "edited\n");
  write("repo/space.txt", "a  b   c\nindented\n");
  write("repo/picture.png", "not really\nanother picture\n");
  write("repo/auto.txt", "crlf\r\nkept\r\nmore\r\n");
  write("repo/ident.c", "/* $Id: 0123456789012345678901234567890123456789 $ */\nint b;\n");
  write("repo/wide.txt", "w1\r\nw2\r\nw3\r\n");
  write("repo/sub/caf\u00e9 \u00fc.txt", "caf\u00e9 au lait\n");
  write("repo/staged.txt", "staged\n");
  git(root, "add", "staged.txt");
  write("repo/untracked.txt", "u1\nu2\n");
  write("repo/sub/also untracked.txt", "u3\n");
  write("repo/untracked.png", "text\nin a png\n");
  write("repo/ignored.log", "log\n");
  write("repo/nested/inner.txt", "inner\n");
  git(NodePath.join(root, "nested"), "init", "-q", "-b", "main");
  git(NodePath.join(root, "nested"), "add", "-A");
  git(NodePath.join(root, "nested"), "commit", "-q", "-m", "inner");
  write("repo/empty-nested/file.txt", "x\n");
  git(NodePath.join(root, "empty-nested"), "init", "-q", "-b", "main");

  // Patches past the preview's limit, and one past a file read's.
  const big = NodePath.join(base, "big");
  NodeFS.mkdirSync(big, { recursive: true });
  git(big, "init", "-q", "-b", "main");
  write("big/a.txt", lines(0, 4000));
  write("big/b.txt", lines(0, 4000, "other"));
  write("big/huge.txt", lines(0, 90_000));
  git(big, "add", "-A");
  git(big, "commit", "-q", "-m", "big");
  write("big/a.txt", lines(0, 4000, "after"));
  write("big/b.txt", lines(0, 4000, "later"));
  write("big/huge.txt", lines(0, 90_000, "gigantic"));
  write("big/new.txt", lines(0, 3000, "fresh"));

  const unborn = NodePath.join(base, "unborn");
  NodeFS.mkdirSync(unborn, { recursive: true });
  git(unborn, "init", "-q", "-b", "main");
  write("unborn/staged.txt", "s\n");
  git(unborn, "add", "-A");
  write("unborn/loose.txt", "l\n");

  const detached = NodePath.join(base, "detached");
  git(base, "clone", "-q", "repo", "detached");
  git(detached, "checkout", "-q", "--detach", "HEAD~1");
  write("detached/keep.txt", "detached edit\n");

  write("plain/file.txt", "no git\n");
  write("unknown/file.txt", "unregistered\n");
  return { base, root, big, unborn, detached };
}

interface Source {
  readonly kind: string;
  readonly mergeBase?: string;
  readonly files?: ReadonlyArray<{
    readonly path: string;
    readonly previousPath: string | null;
    readonly changeType?: string;
    readonly fingerprint?: string;
  }>;
}
interface Preview {
  readonly sources: ReadonlyArray<Source>;
  readonly completionToken?: string;
}

async function ask(kind: Kind) {
  const trees = build(kind);
  const { base, root } = trees;
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0, [], gitEnv);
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
          if (key === "generatedAt") return "<time>";
          if (key === "completionToken") return "<token>";
          if (typeof part !== "string") return part;
          return spellings.reduce((text, [from, to]) => text.replaceAll(from!, to!), part);
        }),
      );
    const call = async (name: string, tag: string, payload: Json) => {
      const reply = await socket.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
      return (reply.exit as { value?: unknown } | undefined)?.value;
    };
    const registered = [
      root,
      trees.big,
      trees.unborn,
      trees.detached,
      NodePath.join(base, "plain"),
    ];
    for (const [index, path] of registered.entries()) {
      await call(`register ${index}`, "projects.mutate", {
        type: "project.create",
        commandId: `p${index}`,
        projectId: `p${index}`,
        title: `p${index}`,
        workspaceRoot: path,
      });
      steps.pop();
    }
    const preview = async (name: string, payload: Json) =>
      (await call(`preview ${name}`, "review.getDiffPreview", payload)) as Preview | undefined;

    const all = await preview("all", { cwd: root });
    await preview("fingerprints", { cwd: root, includeFileFingerprints: true });
    const listed = await preview("metadata", {
      cwd: root,
      metadataOnly: true,
      includeFileFingerprints: true,
    });
    await preview("ignoring whitespace", { cwd: root, ignoreWhitespace: true });
    await preview("working tree", { cwd: root, sourceKind: "working-tree" });
    await preview("branch", { cwd: root, sourceKind: "branch-range" });
    await preview("base main", { cwd: root, baseRef: "  main " });
    await preview("base HEAD~1", { cwd: root, baseRef: "HEAD~1" });
    await preview("base missing", { cwd: root, baseRef: "nowhere" });
    await preview("from a folder inside", { cwd: NodePath.join(root, "sub") });
    await preview("big", { cwd: trees.big });
    await preview("big metadata", { cwd: trees.big, metadataOnly: true });
    await preview("unborn", { cwd: trees.unborn });
    await preview("unborn fingerprints", { cwd: trees.unborn, includeFileFingerprints: true });
    await preview("detached", { cwd: trees.detached });
    await preview("no git", { cwd: NodePath.join(base, "plain") });
    await preview("missing folder", { cwd: NodePath.join(base, "plain", "nope") });
    await preview("outside every project", { cwd: NodePath.join(base, "unknown") });

    // The progressive read: tracked files first, then what is untracked.
    for (const [label, more] of [
      ["metadata", { metadataOnly: true, includeFileFingerprints: true }],
      ["patches", {}],
    ] as const) {
      for (const [name, cwd] of [
        ["repo", root],
        ["big", trees.big],
      ] as const) {
        const asked = { cwd, ...more };
        const first = await preview(`${label} tracked ${name}`, { ...asked, trackedOnly: true });
        const complete = {
          ...asked,
          completionToken: first?.completionToken ?? "none",
          completionDelta: true,
        };
        await preview(`${label} completion ${name}`, complete);
        await preview(`${label} completion twice ${name}`, complete);
        const second = await preview(`${label} tracked again ${name}`, {
          ...asked,
          trackedOnly: true,
        });
        await preview(`${label} completion whole ${name}`, {
          ...asked,
          completionToken: second?.completionToken ?? "none",
        });
      }
    }
    // Nothing untracked to add: the tracked read is the whole diff.
    const bare = await preview("tracked detached", { cwd: trees.detached, trackedOnly: true });
    await preview("completion detached", {
      cwd: trees.detached,
      completionToken: bare?.completionToken ?? "none",
      completionDelta: true,
    });

    // One file at a time, then in one group, as the panel reads them.
    for (const [tree, cwd, result] of [
      ["repo", root, listed],
      ["all", root, all],
    ] as const) {
      for (const source of result?.sources ?? []) {
        const wanted = (source.files ?? []).map((file) => ({
          path: file.path,
          previousPath: file.previousPath,
          sourceKind: source.kind,
          ...(file.changeType === undefined ? {} : { changeType: file.changeType }),
        }));
        if (tree === "repo") {
          for (const file of wanted) {
            await preview(`file ${source.kind} ${file.path}`, {
              cwd,
              file,
              includeFileFingerprints: true,
              ...(source.mergeBase === undefined ? {} : { mergeBase: source.mergeBase }),
            });
          }
          if (wanted.length > 0) {
            await preview(`group ${source.kind}`, {
              cwd,
              files: wanted.slice(0, 32),
              includeFileFingerprints: true,
              ...(source.mergeBase === undefined ? {} : { mergeBase: source.mergeBase }),
            });
          }
        } else if (wanted.length > 0) {
          await preview(`group without fingerprints ${source.kind}`, {
            cwd,
            files: wanted.slice(0, 32),
          });
        }
      }
    }
    for (const path of ["a.txt", "huge.txt", "new.txt"]) {
      await preview(`file big ${path}`, {
        cwd: trees.big,
        includeFileFingerprints: true,
        file: {
          path,
          previousPath: null,
          sourceKind: "working-tree",
          changeType: path === "new.txt" ? "new" : "change",
        },
      });
    }
    await preview("group big", {
      cwd: trees.big,
      includeFileFingerprints: true,
      files: ["huge.txt", "a.txt"].map((path) => ({
        path,
        previousPath: null,
        sourceKind: "working-tree",
        changeType: "change",
      })),
    });
    await preview("group of two kinds", {
      cwd: root,
      files: ["working-tree", "branch-range"].map((sourceKind) => ({
        path: "keep.txt",
        previousPath: null,
        sourceKind,
      })),
    });
    await preview("selectors disagree", {
      cwd: root,
      sourceKind: "working-tree",
      file: { path: "keep.txt", previousPath: null, sourceKind: "branch-range" },
    });

    const commits = async (name: string, payload: Json) =>
      (await call(`commits ${name}`, "review.getBranchCommits", payload)) as
        | { commits: Array<{ sha: string }> }
        | undefined;
    const branch = await commits("branch", { cwd: root });
    await commits("base main", { cwd: root, baseRef: "main" });
    await commits("base missing", { cwd: root, baseRef: "nowhere" });
    await commits("unborn", { cwd: trees.unborn });
    await commits("detached", { cwd: trees.detached });
    await commits("no git", { cwd: NodePath.join(base, "plain") });
    await commits("outside", { cwd: NodePath.join(base, "unknown") });

    const first = git(root, "rev-list", "--max-parents=0", "HEAD");
    const shas = [...(branch?.commits.map((commit) => commit.sha) ?? []), first];
    for (const [index, commitSha] of shas.entries()) {
      const shown = await preview(`commit ${index}`, {
        cwd: root,
        commitSha,
        includeFileFingerprints: true,
      });
      await preview(`commit ${index} metadata`, { cwd: root, commitSha, metadataOnly: true });
      const source = shown?.sources[0];
      for (const file of source?.files?.slice(0, 3) ?? []) {
        await preview(`commit ${index} file ${file.path}`, {
          cwd: root,
          commitSha,
          includeFileFingerprints: true,
          file: { path: file.path, previousPath: file.previousPath, sourceKind: "commit" },
        });
      }
    }
    await preview("commit short", { cwd: root, commitSha: "abc123" });
    await preview("commit unknown", { cwd: root, commitSha: "a".repeat(40) });
    await preview("commit file without id", {
      cwd: root,
      file: { path: "keep.txt", previousPath: null, sourceKind: "commit" },
    });

    const contents = (name: string, payload: Json) =>
      call(`contents ${name}`, "review.getDiffFileContents", {
        cwd: root,
        sourceKind: "working-tree",
        changeType: "change",
        baseRef: "HEAD",
        headRef: null,
        oldPath: "keep.txt",
        newPath: "keep.txt",
        ...payload,
      });
    const both = (path: string) => ({ oldPath: path, newPath: path });
    await contents("changed", {});
    await contents("deleted", { changeType: "deleted", ...both("gone.txt") });
    await contents("new", { changeType: "new", ...both("untracked.txt") });
    await contents("renamed", {
      changeType: "rename-changed",
      oldPath: "old name.txt",
      newPath: "new name.txt",
    });
    await contents("ident", both("ident.c"));
    await contents("crlf", both("auto.txt"));
    await contents("unicode", both("sub/caf\u00e9 \u00fc.txt"));
    await contents("binary", both("bin.dat"));
    await contents("missing", both("nowhere.txt"));
    await contents("missing before", { ...both("untracked.txt") });
    await contents("a folder", { changeType: "new", ...both("sub") });
    await contents("outside", { changeType: "new", ...both("../plain/file.txt") });
    await contents("too large", { cwd: trees.big, ...both("huge.txt") });
    await contents("branch", {
      sourceKind: "branch-range",
      baseRef: "main",
      headRef: "feature",
      ...both("history.txt"),
    });
    await contents("commit", {
      sourceKind: "commit",
      baseRef: git(root, "rev-parse", "HEAD~1"),
      headRef: git(root, "rev-parse", "HEAD"),
      ...both("bin.dat"),
    });
    await contents("commit text", {
      sourceKind: "commit",
      baseRef: git(root, "rev-parse", "HEAD~2"),
      headRef: git(root, "rev-parse", "HEAD~1"),
      ...both("history.txt"),
    });
    await contents("commit moved", {
      sourceKind: "commit",
      baseRef: first,
      headRef: git(root, "rev-parse", "HEAD"),
      ...both("history.txt"),
    });
    await contents("commit without head", { sourceKind: "commit" });
    await contents("no git", { cwd: NodePath.join(base, "plain") });
    await contents("outside every project", { cwd: NodePath.join(base, "unknown") });

    for (const [name, tag, payload] of [
      ["empty cwd", "review.getDiffPreview", { cwd: "  " }],
      ["bad merge base", "review.getDiffPreview", { cwd: root, mergeBase: "--all" }],
      ["empty group", "review.getDiffPreview", { cwd: root, files: [] }],
      ["commit group source", "review.getDiffPreview", { cwd: root, sourceKind: "commit" }],
      ["blank base", "review.getBranchCommits", { cwd: root, baseRef: "  " }],
      ["no paths", "review.getDiffFileContents", { cwd: root }],
    ] as const) {
      await call(`invalid ${name}`, tag, payload);
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Review", node, rust, args.includes("--show"));
if (failed === 0)
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
