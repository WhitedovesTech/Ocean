#!/usr/bin/env node
// Searches project files and their contents on the Node server and the Rust
// server, over their real sockets. Each server indexes its own copy of the same
// tree, with the same file times.
//
//   node scripts/rust-compare/compare-project-search-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf, sleep } =
  openWorkspace("project-search");

const git = (cwd: string, ...args: string[]) => {
  const done = NodeChildProcess.spawnSync(
    "git",
    ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", ...args],
    { cwd, encoding: "utf8" },
  );
  if (done.status) throw new Error(`git ${args.join(" ")}: ${done.stderr}`);
};
const junctions: string[] = [];
const stamp = new Date("2026-01-02T03:04:05Z");

const files: Record<string, string> = {
  ".gitignore": "node_modules/\n*.log\nbuild/\n",
  "README.md": "# Demo\n\nThe Widget maker.\nwidgets everywhere\n",
  "src/index.ts": "import { widget } from './widget';\nexport const main = () => widget();\n",
  "src/widget.ts": "export function widget() {\n  return 'Widget';\n}\n",
  "src/widgetFactory.ts": "// WIDGET factory\nconst a_widget = 1;\n",
  "src/components/Button.tsx": "export const Button = () => null; // click here\n",
  "src/components/ButtonGroup.tsx": "import { Button } from './Button';\n",
  "src/utils/strings.ts": "export const café = 'CAFÉ au lait';\nconst id = user.id;\n",
  "src/utils/greek.txt": "ΣΟΦΙΑ σοφια Σοφία\nStraße STRASSE\n",
  "docs/guide.md": "Guide to the widget.\r\nSecond line ends here\r\n",
  "docs/notes/todo.md": "- [ ] widget\n- [x] done\n",
  "docs/notes/a b.md": "spaced  name\n",
  "assets/logo.png": "png",
  "assets/icon.svg": "<svg/>",
  "assets/photo.jpg": "jpg",
  "app/[id]/page.tsx": "page\n",
  "app/(group)/layout.tsx": "layout\n",
  "node_modules/pkg/index.js": "widget\n",
  "build/out.js": "widget\n",
  "debug.log": "widget\n",
  Makefile: "all:\n\techo widget\n",
  "long.txt": `${"x".repeat(600)} widget tail\nshort widget\n`,
};
for (let index = 0; index < 130; index++) files[`many/item${index}.txt`] = `item ${index}\n`;
files["many/repeat.txt"] = "needle\n".repeat(130);

/** A repository whose `.ignore` files include again what git ignores, and hide more. */
const reincluding: Record<string, string> = {
  ".gitignore": "generated/\nsecret.txt\nlocal.env\n",
  ".ignore": "!generated/\n!secret.txt\nnoise/\n*.tmp\n!keep.tmp\nsrc/**/draft?.md\n",
  "src/.ignore": "[ab]-hidden.ts\n!noise/\n",
  "generated/api.ts": "export const marker = 'generated';\n",
  "generated/deep/more.ts": "// marker deep\n",
  "secret.txt": "marker secret\n",
  "local.env": "marker env\n",
  "noise/a.txt": "marker noise\n",
  "src/noise/b.txt": "marker src noise\n",
  "src/a-hidden.ts": "marker hidden\n",
  "src/c-shown.ts": "marker shown\n",
  "src/notes/draft1.md": "marker draft\n",
  "src/notes/final.md": "marker final\n",
  "one.tmp": "marker tmp\n",
  "keep.tmp": "marker kept tmp\n",
};

/**
 * Files for a content search that nothing has read yet. Git lists paths by their
 * bytes, which tells its answer from the index's, and the many files keep the
 * index reading for longer than a search takes to start.
 */
const cold: Record<string, string> = {
  "Zed.ts": "export const widget = 'Zed';\n",
  "_under.ts": "const Widget = 'under';\n",
  "a-first.ts": "export function widget() {\n  return 'Widget';\n}\n",
  "b-second.ts": "const a_widget = widget(); // widgets\n",
  "docs/crlf.md": "Guide to the widget.\r\nSecond line ends here\r\nhere it is\r\n",
  "docs/accents.txt": "CAFÉ au lait\ncafé noir\ncafés\nStraße STRASSE\n",
  "long.txt": `${"x".repeat(600)} widget tail\n${"é".repeat(520)}widget\nshort widget\n`,
  "many/repeat.txt": "needle\n".repeat(130),
  "z-last.txt": "😀 widget 😀widget😀\n",
  ...reincluding,
};
for (let index = 0; index < 20_000; index++) {
  cold[`filler/${index % 100}/f${index}.txt`] = `filler ${index}\n`;
}

function writeTree(root: string, tree: Record<string, string>) {
  for (const [path, contents] of Object.entries(tree)) {
    const target = NodePath.join(root, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
    NodeFS.utimesSync(target, stamp, stamp);
  }
  git(root, "init", "-q", "-b", "main");
}

function build(kind: Kind) {
  const base = NodePath.join(run, `tree-${kind}`);
  const root = NodePath.join(base, "repo");
  for (const [path, contents] of Object.entries(files)) {
    const target = NodePath.join(root, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
    NodeFS.utimesSync(target, stamp, stamp);
  }
  NodeFS.mkdirSync(NodePath.join(base, "plain", "dir"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(base, "plain", "dir", "one.txt"), "one widget\n");
  NodeFS.utimesSync(NodePath.join(base, "plain", "dir", "one.txt"), stamp, stamp);
  git(root, "init", "-q", "-b", "main");
  git(root, "add", "-A");
  git(root, "commit", "-q", "-m", "first");
  const write = (folder: string, path: string, contents: string) => {
    const target = NodePath.join(folder, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
    NodeFS.utimesSync(target, stamp, stamp);
  };
  // Tracked files that are also named by the repository's or the person's excludes.
  const kept = NodePath.join(base, "kept");
  write(kept, "kept.txt", "widget\n");
  write(kept, "global.txt", "widget\n");
  write(kept, "plain.txt", "widget\n");
  git(kept, "init", "-q", "-b", "main");
  git(kept, "add", "-A");
  git(kept, "commit", "-q", "-m", "first");
  write(base, "excludes", "global.txt\nglobal-only.txt\n");
  NodeFS.appendFileSync(NodePath.join(kept, ".git", "info", "exclude"), "kept.txt\n");
  git(kept, "config", "core.excludesFile", NodePath.join(base, "excludes"));
  // Untracked files hidden by each kind of rule.
  const local = NodePath.join(base, "local");
  write(local, "private/secret.txt", "widget\n");
  write(local, "global-only.txt", "widget\n");
  write(local, ".ignore", "hidden.txt\n");
  write(local, "hidden.txt", "widget\n");
  write(local, "shown.txt", "widget\n");
  git(local, "init", "-q", "-b", "main");
  NodeFS.appendFileSync(NodePath.join(local, ".git", "info", "exclude"), "private/\n");
  git(local, "config", "core.excludesFile", NodePath.join(base, "excludes"));
  const link = (from: string, to: string) => {
    const at = NodePath.join(root, from);
    if (NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", at, to]).status) {
      throw new Error("junction setup failed");
    }
    junctions.push(at);
  };
  return {
    base,
    root,
    links: () => {
      link("linked-docs", NodePath.join(root, "docs"));
      link("src/back", root);
      link("outside", NodePath.join(base, "plain"));
    },
  };
}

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
    await call("register", "projects.mutate", {
      type: "project.create",
      commandId: "p1",
      projectId: "p1",
      title: "p1",
      workspaceRoot: root,
    });
    steps.pop();
    links();

    const list = (name: string, cwd = root) =>
      call(`list ${name}`, "projects.listEntries", { cwd });
    await list("all");
    await list("plain folder", NodePath.join(base, "plain"));
    await list("missing", NodePath.join(base, "nope"));
    await list("a file", NodePath.join(root, "README.md"));

    const search = (name: string, query: string, more: Json = {}, limit = 40) =>
      call(`search ${name}`, "projects.searchEntries", { cwd: root, query, limit, ...more });
    for (const query of [
      "",
      "widget",
      "Widget",
      "wdgt",
      "button",
      "src/",
      "src/comp",
      "@src/widget",
      "./docs",
      "docs guide",
      "*.md",
      "*.{ts,tsx}",
      "!many item",
      "a b",
      "[id]",
      "(group)",
      "{id",
      "many/item1",
      "guide",
      "linked",
      "nothinghere",
    ]) {
      await search(`"${query}"`, query);
    }
    await search("files only", "widget", { kind: "file" });
    await search("folders only", "", { kind: "directory" });
    await search("folders named", "no", { kind: "directory" });
    await search("images", "", { imageOnly: true });
    await search("images named", "logo", { imageOnly: true });
    await search("images by folder", "assets/", { imageOnly: true });
    await search("small limit", "item", {}, 3);
    await search("limit of one", "widget", {}, 1);
    await search("path that exists only in a link", "linked-docs/guide.md");
    await search("bad limit", "x", {}, 201);
    await search("bad kind", "x", { kind: "other" });
    await call("search without a folder", "projects.searchEntries", {
      cwd: NodePath.join(base, "nope"),
      query: "x",
      limit: 5,
    });

    const contents = (name: string, query: string, more: Json = {}, limit = 100) =>
      call(`contents ${name}`, "projects.searchContents", {
        cwd: root,
        query,
        limit,
        caseSensitive: false,
        wholeWord: false,
        useRegex: false,
        ...more,
      });
    // The first content search builds the index; Node answers with git grep until it is ready.
    await contents("warm up", "widget");
    steps.pop();
    await sleep(4_000);
    await contents("plain", "widget");
    await contents("case", "Widget", { caseSensitive: true });
    await contents("upper query", "WIDGET");
    await contents("whole word", "widget", { wholeWord: true });
    await contents("whole word with case", "Widget", { wholeWord: true, caseSensitive: true });
    await contents("whole word dotted", "user.id", { wholeWord: true });
    await contents("whole word accented", "café", { wholeWord: true });
    await contents("accented", "CAFÉ");
    await contents("greek", "σοφια");
    await contents("sharp s", "straße");
    await contents("two words", "Widget maker");
    await contents("spaces kept", "spaced  name");
    await contents("regex", "widg.t\\(", { useRegex: true });
    await contents("regex anchored", "here$", { useRegex: true });
    await contents("regex case", "Widget", { useRegex: true, caseSensitive: true });
    await contents("regex whole word", "widget|wid", { useRegex: true, wholeWord: true });
    await contents("regex whole word pattern", "wid[a-z]+", { useRegex: true, wholeWord: true });
    await contents("broken regex", "widget(", { useRegex: true });
    await contents("file filter", "*.md widget");
    await contents("folder filter", "docs/ widget");
    await contents("excluded folder", "!src/ widget");
    await contents("one per file", "needle");
    await contents("limit", "item", {}, 5);
    await contents("long line", "tail");
    await contents("long line whole word", "tail", { wholeWord: true });
    await contents("nothing", "zzzzqqq");
    await contents("leading space", " widget");
    await contents("empty query", "");
    await contents("too many", "x", {}, 501);
    await call("contents without a folder", "projects.searchContents", {
      cwd: NodePath.join(base, "nope"),
      query: "x",
      limit: 5,
      caseSensitive: false,
      wholeWord: false,
      useRegex: false,
    });

    for (const folder of ["kept", "local"]) {
      const cwd = NodePath.join(base, folder);
      await call(`excludes list ${folder}`, "projects.listEntries", { cwd });
      for (const query of ["", "txt", "kept", "global", "secret", "hidden"]) {
        await call(`excludes search ${folder} "${query}"`, "projects.searchEntries", {
          cwd,
          query,
          limit: 10,
        });
      }
      const widgets = {
        cwd,
        query: "widget",
        limit: 20,
        caseSensitive: false,
        wholeWord: false,
        useRegex: false,
      };
      // Node answers from git until its content index is ready.
      await call("warm up", "projects.searchContents", widgets);
      steps.pop();
      await sleep(4_000);
      await call(`excludes contents ${folder}`, "projects.searchContents", widgets);
    }

    const reinclude = NodePath.join(base, "reinclude");
    writeTree(reinclude, reincluding);
    const link = NodePath.join(reinclude, "noise-link");
    if (
      NodeChildProcess.spawnSync("cmd", [
        "/C",
        "mklink",
        "/J",
        link,
        NodePath.join(reinclude, "src"),
      ]).status
    ) {
      throw new Error("junction setup failed");
    }
    junctions.push(link);
    const marker = {
      cwd: reinclude,
      query: "marker",
      limit: 50,
      caseSensitive: false,
      wholeWord: false,
      useRegex: false,
    };
    // The first one builds the index, so git answers it.
    await call("reinclude contents cold", "projects.searchContents", marker);
    await call("reinclude list", "projects.listEntries", { cwd: reinclude });
    for (const query of ["", "api", "secret", "noise", "hidden", "draft", "tmp", "env"]) {
      await call(`reinclude search "${query}"`, "projects.searchEntries", {
        cwd: reinclude,
        query,
        limit: 30,
      });
    }
    await sleep(4_000);
    await call("reinclude contents warm", "projects.searchContents", marker);

    // Each is the first search of its own folder, while nothing has read it.
    const coldCases: Array<[string, string, Json]> = [
      ["plain", "widget", {}],
      ["reincluded", "marker", {}],
      ["limit", "widget", { limit: 3 }],
      ["case", "Widget", { caseSensitive: true }],
      ["whole word", "widget", { wholeWord: true }],
      ["accented", "CAFÉ", {}],
      ["accented whole word", "café", { wholeWord: true }],
      ["regex", "widg.t\\(", { useRegex: true }],
      ["regex anchored", "here$", { useRegex: true }],
      ["regex whole word", "widget|wid", { useRegex: true, wholeWord: true }],
      ["broken regex", "widget(", { useRegex: true }],
      ["capped file", "needle", {}],
      ["long line", "widget", { wholeWord: true, caseSensitive: true }],
      ["nothing", "zzzzqqq", {}],
      ["filter words", "docs/ widget", {}],
    ];
    const coldTree = NodePath.join(base, "coldcontentsearchtree");
    writeTree(coldTree, cold);
    for (const [index, [name, query, more]] of coldCases.entries()) {
      // Another letter case is another index over the same files.
      const spelled = [..."coldcontentsearchtree"]
        .map((letter, at) => ((index + 1) & (1 << at) ? letter.toUpperCase() : letter))
        .join("");
      const cwd = NodePath.join(base, spelled);
      await call(`cold contents ${name}`, "projects.searchContents", {
        cwd,
        query,
        limit: 200,
        caseSensitive: false,
        wholeWord: false,
        useRegex: false,
        ...more,
      });
    }
    // Git lists docs/ before z-last.txt, and the index lists it after.
    if (kind === "node") {
      for (const [name, result] of steps) {
        if (!name.startsWith("cold contents")) continue;
        const paths = JSON.stringify(result);
        const [docs, last] = [paths.indexOf("docs/crlf.md"), paths.indexOf("z-last.txt")];
        if (docs > last && last >= 0) console.log(`NOT PROVEN git answered "${name}"`);
      }
    }

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call(
      "search without permission",
      "projects.searchEntries",
      {
        cwd: root,
        query: "x",
        limit: 5,
      },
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
const failed = compareSteps("Project search", node, rust, args.includes("--show"));
for (const link of junctions) NodeFS.rmdirSync(link);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
