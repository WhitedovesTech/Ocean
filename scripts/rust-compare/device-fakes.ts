// The device hub, agent-device, adb, the emulator, ffmpeg, ssh and npm as fakes
// in a run folder, for the device comparisons. Nothing is installed or booted.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import type { Kind } from "./socket-servers.ts";

const here = import.meta.dirname;

export function deviceFakes(run: string) {
  const programs = NodePath.join(run, "programs");
  const sdk = NodePath.join(run, "sdk");
  for (const dir of [
    programs,
    NodePath.join(sdk, "platform-tools"),
    NodePath.join(sdk, "emulator"),
  ])
    NodeFS.mkdirSync(dir, { recursive: true });
  const shim = NodePath.join(programs, "shim.exe");
  NodeChildProcess.execFileSync("rustc", [
    "--edition=2024",
    NodePath.join(here, "device-shim.rs"),
    "-o",
    shim,
  ]);
  for (const target of [
    NodePath.join(sdk, "platform-tools", "adb.exe"),
    NodePath.join(sdk, "emulator", "emulator.exe"),
    NodePath.join(programs, "ffmpeg.exe"),
    NodePath.join(programs, "ssh.exe"),
  ])
    NodeFS.copyFileSync(shim, target);
  NodeFS.writeFileSync(NodePath.join(programs, "npm.cmd"), "@exit /b 1\r\n");

  const baseOf = (kind: Kind) => NodePath.join(run, kind === "node" ? "node" : "rust-state");
  const fakesOf = (kind: Kind) => NodePath.join(run, `fakes-${kind}`);

  /** The two device tools, installed the way the server installs the real ones. */
  const install = (kind: Kind) => {
    for (const [name, version, entry, fake] of [
      ["expo-device-hub", "0.26.1", ["dist", "server", "cli.mjs"], "fake-device-hub.mjs"],
      ["agent-device", "0.22.0", ["bin", "agent-device.mjs"], "fake-agent-device.mjs"],
    ] as const) {
      const folder = NodePath.join(baseOf(kind), "tools", name, version);
      const target = NodePath.join(folder, "node_modules", name, ...entry);
      NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
      NodeFS.copyFileSync(NodePath.join(here, fake), target);
      NodeFS.writeFileSync(NodePath.join(folder, ".install-complete"), `${version}\n`);
    }
    NodeFS.mkdirSync(fakesOf(kind), { recursive: true });
  };

  const pathKey = Object.keys(process.env).find((key) => key.toUpperCase() === "PATH") ?? "PATH";
  const environment = (kind: Kind): Record<string, string> => ({
    FAKE_DEVICES_DIR: fakesOf(kind),
    FAKE_DEVICES_NODE: process.execPath,
    FAKE_DEVICES_TOOLS: NodePath.join(here, "fake-device-tools.mjs"),
    [pathKey]: `${programs}${NodePath.delimiter}${process.env[pathKey]}`,
    ANDROID_HOME: sdk,
    ANDROID_SDK_ROOT: "",
    SERVE_EMU_FFMPEG: NodePath.join(programs, "ffmpeg.exe"),
    EXPO_TOKEN: "",
    AGENT_DEVICE_DAEMON_BASE_URL: "",
    AGENT_DEVICE_DAEMON_AUTH_TOKEN: "",
    npm_config_offline: "true",
    OCEAN_SPEECH_WORKER: NodePath.resolve("apps", "server", "dist", "bin.mjs"),
    OCEAN_SPEECH_NODE: process.execPath,
  });

  return { baseOf, fakesOf, install, environment };
}
