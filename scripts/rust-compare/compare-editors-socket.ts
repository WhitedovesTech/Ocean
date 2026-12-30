#!/usr/bin/env node
// Lists and opens editors on the Node server and the Rust server over their real
// sockets. Every "editor" is a script that records its arguments; PATH and the
// install folders hold nothing else, so no real editor or window can open.
//
//   node scripts/rust-compare/compare-editors-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf, sleep } = openWorkspace("editors");

const stub = (folder: string, name: string) => {
  NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(folder, name),
    [
      "@echo off",
      '>>"%STUB_LOG%" echo program:%~n0',
      ":next",
      'if "%~1"=="" goto done',
      '>>"%STUB_LOG%" echo "argument:%~1"',
      "shift",
      "goto next",
      ":done",
      '>>"%STUB_LOG%" echo end',
      "",
    ].join("\r\n"),
  );
};

function build(kind: Kind) {
  const base = NodePath.join(run, `editors-${kind}`);
  const bin = NodePath.join(base, "bin");
  const programs = NodePath.join(base, "Program Files");
  const local = NodePath.join(base, "local");
  for (const name of ["code.cmd", "cursor.cmd", "kiro.cmd", "zed.cmd", "webstorm.cmd"]) {
    stub(bin, name);
  }
  // Found only in their usual install folders.
  stub(NodePath.join(programs, "Microsoft VS Code Insiders", "bin"), "code-insiders.cmd");
  stub(NodePath.join(local, "JetBrains", "Toolbox", "scripts"), "goland1.cmd");
  const project = NodePath.join(base, "project");
  NodeFS.mkdirSync(NodePath.join(project, "a folder"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(project, "file.ts"), "x\n");
  NodeFS.writeFileSync(NodePath.join(project, "a folder", "in side.ts"), "x\n");
  return { base, bin, programs, local, project, log: NodePath.join(base, "stubs.log") };
}

async function ask(kind: Kind) {
  const { base, bin, programs, local, project, log } = build(kind);
  const steps: Array<[string, unknown]> = [];
  const windows = process.env.SystemRoot ?? "C:\\Windows";
  const server = await start(kind, 0, [], {
    PATH: [bin, `${windows}\\System32`, windows].join(";"),
    ProgramFiles: programs,
    "ProgramFiles(x86)": programs,
    ProgramW6432: programs,
    LOCALAPPDATA: local,
    STUB_LOG: log,
  });
  try {
    const socket = await connect(server);
    const spellings = [
      [base, "<tree>"],
      [base.replaceAll("\\", "/"), "<tree>"],
    ];
    const clean = (text: string) =>
      spellings.reduce((value, [from, to]) => value.replaceAll(from!, to!), text);
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => {
          if (key === "cause") return undefined;
          return typeof part === "string" ? clean(part) : part;
        }),
      );
    const config = outcomeOf(await socket.call("server.getConfig", {}), normalise) as {
      success?: Record<string, unknown>;
    };
    steps.push([
      "offered",
      {
        editors: config.success?.availableEditors,
        reveal: config.success?.shellRevealInFileManager,
        kind: config.success?.shellRevealInFileManagerKind,
      },
    ]);

    const read = () => (NodeFS.existsSync(log) ? NodeFS.readFileSync(log, "utf8") : "");
    const open = async (name: string, payload: Json, on = socket) => {
      NodeFS.rmSync(log, { force: true });
      const result = outcomeOf(await on.call("shell.openInEditor", payload), normalise) as {
        success?: unknown;
        failure?: string;
      };
      let started = "";
      if ("success" in result) {
        const until = Date.now() + 20_000;
        while (!(started = read()).includes("end\r\n") && Date.now() < until) await sleep(50);
      }
      steps.push([
        name,
        {
          result: result.failure === "Die" ? { failure: "Die" } : result,
          started: clean(started),
        },
      ]);
    };
    const file = NodePath.join(project, "file.ts");
    const spaced = NodePath.join(project, "a folder", "in side.ts");
    for (const editor of ["vscode", "vscode-insiders", "cursor", "kiro", "zed", "webstorm"]) {
      await open(`${editor} file`, { cwd: file, editor });
      await open(`${editor} line and column`, { cwd: `${file}:12:4`, editor });
    }
    await open("toolbox script", { cwd: `${file}:3`, editor: "goland" });
    await open("folder", { cwd: project, editor: "vscode" });
    await open("folder with a space", {
      cwd: NodePath.join(project, "a folder"),
      editor: "cursor",
    });
    await open("file with a space", { cwd: spaced, editor: "vscode" });
    await open("position", { cwd: file, editor: "vscode", position: { line: 7, column: 2 } });
    await open("position line only", { cwd: file, editor: "vscode", position: { line: 7 } });
    await open("empty position keeps suffix", {
      cwd: `${file}:9`,
      editor: "vscode",
      position: {},
    });
    await open("position on a numbered name", {
      cwd: `${file}:9`,
      editor: "vscode",
      position: { line: 2 },
    });
    await open("zed position", { cwd: file, editor: "zed", position: { line: 7, column: 2 } });
    await open("zed numbered name", {
      cwd: `${file}:5`,
      editor: "zed",
      position: { line: 2 },
    });
    await open("jetbrains project", {
      cwd: `${file}:8:1`,
      editor: "webstorm",
      projectRoot: project,
    });
    await open("jetbrains project without a line", {
      cwd: file,
      editor: "webstorm",
      projectRoot: project,
    });
    await open("home path", { cwd: "~/note.txt", editor: "vscode" });
    await open("quote in a path", { cwd: `${file}"x`, editor: "vscode" });
    await open("not installed", { cwd: file, editor: "trae" });
    await open("not installed jetbrains", { cwd: file, editor: "clion" });
    await open("reveal missing", {
      cwd: NodePath.join(project, "none.ts"),
      editor: "file-manager",
      reveal: true,
    });
    await open("unknown editor", { cwd: file, editor: "notepad" });
    await open("no folder", { cwd: "", editor: "vscode" });
    await open("bad position", { cwd: file, editor: "vscode", position: { line: 0 } });
    const narrow = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    await open("without permission", { cwd: file, editor: "vscode" }, narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Editors", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
