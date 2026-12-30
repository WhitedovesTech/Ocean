#!/usr/bin/env node
// Starts both servers with a bare PATH and compares the PATH a terminal then
// sees: each server rebuilds it from the Windows registry and the usual CLI
// folders at start. Nothing in the registry is changed.
//
//   node scripts/rust-compare/compare-path-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, project } = openWorkspace("path");
const bare = [
  NodePath.join(process.env.SystemRoot ?? "C:\\Windows", "System32"),
  NodePath.dirname(process.execPath),
].join(";");

/** The entries a terminal of this server has on PATH, with run folders named. */
async function terminalPath(kind: Kind) {
  const written = NodePath.join(run, `${kind}-path.txt`);
  const server = await start(kind, 0, [], { PATH: bare, Path: bare });
  try {
    const socket = await connect(server);
    const target = { threadId: "thread-path", terminalId: "term-1" };
    const env = { OCEAN_TERMINAL_SHELL: "cmd.exe" };
    const opened = await socket.call("terminal.open", {
      ...target,
      cwd: project,
      cols: 200,
      rows: 30,
      env,
    });
    if ((opened.exit as Json)._tag !== "Success") throw new Error(JSON.stringify(opened));
    // Let the shell print its banner before typing.
    await sleep(1_500);
    await socket.call("terminal.write", { ...target, data: `echo %PATH%> "${written}"\r` });
    const deadline = Date.now() + 30_000;
    while (!NodeFS.existsSync(written) || !NodeFS.readFileSync(written, "utf8").endsWith("\n")) {
      if (Date.now() > deadline) throw new Error(`${kind} wrote no PATH`);
      await sleep(50);
    }
    await socket.call("terminal.close", target);
    socket.close();
  } finally {
    await server.stop();
  }
  return NodeFS.readFileSync(written, "utf8").trim().replaceAll(run, "<run>").split(";");
}

const node = await terminalPath("node");
const rust = await terminalPath("rust");

const length = Math.max(node.length, rust.length);
const different = [...Array(length).keys()].filter((index) => node[index] !== rust[index]);
console.log(
  `\n${length - different.length} identical, ${different.length} different ` +
    `(node ${node.length} entries, rust ${rust.length}; details in ${run})`,
);
for (const index of different.slice(0, 20))
  console.log(`\n${index}: node ${node[index]}\n${index}: rust ${rust[index]}`);
process.exitCode = different.length === 0 ? 0 : 1;
