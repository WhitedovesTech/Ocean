#!/usr/bin/env node
// Tells both servers, as the desktop app does, that the computer is locked,
// on battery or too hot, and checks that background rescans pause and resume
// alike. Local server discovery is the work watched.
//
//   node scripts/rust-compare/compare-host-power.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { fakeAgentSettings } from "./decoy.ts";
import { type Kind, startDesktop, testProfile } from "./desktop-server.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";

const { args, connect, run, sleep } = openWorkspace("host-power");
const rustBin = args[args.indexOf("--rust-bin") + 1]!;
const webDir = NodePath.join(run, "web");

const STATES: ReadonlyArray<readonly [name: string, power: object]> = [
  ["locked", { locked: "true" }],
  ["asleep", { suspended: true }],
  ["too hot", { thermalState: "serious" }],
  ["low power", { lowPowerMode: "true" }],
  // A balanced profile keeps working on battery.
  ["on battery", { onBattery: "true" }],
  ["stale and locked", { locked: "true", stale: true }],
];

async function scenario(kind: Kind) {
  const root = NodePath.join(run, kind);
  const { env } = testProfile(root);
  const home = NodePath.join(root, "ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), fakeAgentSettings(root));
  const server = await startDesktop({ kind, rustBin, webDir, home, env });
  const results: Array<[string, unknown]> = [];
  const pages: NodeHttp.Server[] = [];
  try {
    let sequence = 0;
    let clock = Date.now();
    const report = (power: object) => {
      sequence += 1;
      clock += 1_000;
      server.telemetry({
        version: 1,
        type: "desktopTelemetry",
        sequence,
        sampledAtUnixMs: clock,
        electronPid: process.pid,
        power: {
          source: "electron-main",
          idle: "false",
          idleSeconds: 0,
          locked: "false",
          suspended: false,
          onBattery: "false",
          lowPowerMode: "false",
          thermalState: "nominal",
          stale: false,
          updatedAt: new Date(clock).toISOString(),
          ...power,
        },
        speedLimitPercent: null,
        electronProcesses: [],
      });
    };
    server.telemetry({ version: 1, type: "desktopTelemetryHello", electronPid: process.pid });
    report({});
    const socket = await connect(server);
    await socket.call("server.reportClientActivity", {
      clientId: "compare",
      clientKind: "desktop-renderer",
      visible: true,
      focused: true,
      recentlyInteracted: true,
      scopes: [],
      ttlMs: 120_000,
      observedAt: new Date().toISOString(),
    });
    for (const [name, power] of STATES) {
      const page = NodeHttp.createServer((_, response) => {
        response.writeHead(200, { "content-type": "text/html" });
        response.end("<!doctype html>");
      });
      pages.push(page);
      const port = await new Promise<number>((resolve) => {
        const probe = NodeHttp.createServer().listen(0, "127.0.0.1", () => {
          const { port } = probe.address() as { port: number };
          probe.close(() => resolve(port));
        });
      });
      // Asked for before anything listens there, so only a rescan can show it.
      const list = socket.send("subscribeDiscoveredLocalServers", {
        configuredUrls: [`http://localhost:${port}`],
      });
      await socket.until(list, (queue) => queue.length > 0, name);
      report(power);
      await sleep(500);
      await new Promise<void>((resolve) => page.listen(port, "127.0.0.1", resolve));
      const listed = (queue: Json[]) =>
        queue.some((message) =>
          (message.servers as Array<{ port: number }> | undefined)?.some(
            (one) => one.port === port,
          ),
        );
      // Longer than a failed probe is remembered.
      await sleep(18_000);
      const paused = !listed(socket.events(list));
      report({});
      await socket.until(list, listed, `${name}, resumed`);
      results.push([name, { paused }]);
    }
    socket.close();
  } finally {
    for (const page of pages) page.close();
    await server.stop();
  }
  return results;
}

const node = await scenario("node");
const rust = await scenario("rust");
let same = 0;
const different: string[] = [];
for (const [index, [name, value]] of node.entries()) {
  const a = JSON.stringify(value);
  const b = JSON.stringify(rust[index]![1]);
  if (a === b) same++;
  else different.push(`${name}: node ${a} rust ${b}`);
}
console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
console.log(JSON.stringify(Object.fromEntries(node)));
for (const difference of different) console.log(difference);
process.exitCode = different.length === 0 ? 0 : 1;
