#!/usr/bin/env node
// Kills a Rust server the moment it has started a provider program, and checks
// that nothing it started is left, suspended or running. The programs are
// stand-ins that would sleep for minutes.
//
//   node scripts/rust-compare/kill-during-start.ts --rust-bin <ocean-server.exe>
//     --work-dir <folder> [--rounds 3]
//
// Only the server this script started, and children of that exact process, are
// ever ended.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-timers, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

import { runInTestHome } from "./fake-agents.ts";

const args = process.argv.slice(2);
const flag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const rustBin = flag("--rust-bin");
const workDir = flag("--work-dir");
if (rustBin === undefined || workDir === undefined) {
  throw new Error("Usage: kill-during-start.ts --rust-bin <ocean-server.exe> --work-dir <folder>");
}
const rounds = Number(flag("--rounds") ?? 3);
runInTestHome();

const root = process.env.OCEAN_TEST_ROOT!;
const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const sleeper = NodePath.join(root, "sleeper.exe");
NodeChildProcess.execFileSync("rustc", [
  NodePath.join(import.meta.dirname, "sleep-shim.rs"),
  "-o",
  sleeper,
]);

const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

/** Living processes whose parent is `parent`, started at or after `since`. */
function childrenOf(parent: number, since: number): number[] {
  const query = `Get-CimInstance Win32_Process -Filter 'ParentProcessId=${parent}' | ForEach-Object { '{0} {1}' -f $_.ProcessId, ([DateTimeOffset]$_.CreationDate).ToUnixTimeMilliseconds() }`;
  return NodeChildProcess.execFileSync("powershell.exe", ["-NoProfile", "-Command", query], {
    encoding: "utf8",
  })
    .split("\n")
    .map((line) => line.trim().split(" ").map(Number))
    .filter(([pid, created]) => pid! > 0 && created! >= since - 1000)
    .map(([pid]) => pid!);
}

async function startServer(state: string) {
  const web = NodePath.join(root, "web");
  NodeFS.mkdirSync(web, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(web, "index.html"), "<!doctype html>");
  const port = await freePort();
  const child = NodeChildProcess.spawn(
    rustBin!,
    ["--web-dir", web, "--state-dir", state, "--host", "127.0.0.1", "--port", String(port)],
    { cwd: web, env: process.env, stdio: ["ignore", "pipe", "pipe"] },
  );
  let output = "";
  child.stdout.on("data", (chunk) => (output += String(chunk)));
  child.stderr.on("data", (chunk) => (output += String(chunk)));
  const ended = new Promise<void>((resolve) => child.once("exit", () => resolve()));
  return {
    pid: child.pid!,
    output: () => output,
    exited: () => child.exitCode !== null || child.signalCode !== null,
    kill: async () => {
      child.kill();
      await ended;
    },
  };
}

const state = NodePath.join(root, "state");
// The server makes its state folder itself and refuses one it did not.
{
  const first = await startServer(state);
  const deadline = Date.now() + 120_000;
  while (!first.output().includes("pair#token=")) {
    if (first.exited() || Date.now() > deadline) {
      throw new Error(`the server did not start:\n${first.output().slice(-2000)}`);
    }
    await sleep(50);
  }
  await first.kill();
}
NodeFS.writeFileSync(
  NodePath.join(state, "settings.json"),
  JSON.stringify({
    providers: {
      codex: { binaryPath: sleeper },
      claudeAgent: { binaryPath: sleeper },
    },
    enableProviderUpdateChecks: false,
  }),
);

let failed = 0;
for (let round = 1; round <= rounds; round += 1) {
  // The disk cache would answer for a provider without starting it.
  NodeFS.rmSync(NodePath.join(state, "caches"), { recursive: true, force: true });
  const since = Date.now();
  const server = await startServer(state);
  let seen: number[] = [];
  while (seen.length === 0) {
    if (server.exited() || Date.now() - since > 60_000) {
      await server.kill();
      throw new Error(`the server started no program:\n${server.output().slice(-2000)}`);
    }
    seen = childrenOf(server.pid, since);
  }
  await server.kill();
  await sleep(1500);
  const left = childrenOf(server.pid, since);
  for (const pid of left) process.kill(pid);
  console.log(
    `round ${round}: killed the server with ${seen.length} program(s) started; ${left.length} left behind`,
  );
  if (left.length > 0) failed += 1;
}
console.log(failed === 0 ? `PASS ${rounds} rounds` : `FAIL ${failed} of ${rounds} rounds`);
process.exitCode = failed === 0 ? 0 : 1;
