#!/usr/bin/env node
// Sends the same device requests to the Node server and the Rust server and
// compares each reply, each state event, each hub request and each tool command.
// The device hub, agent-device, adb, the emulator, ffmpeg, ssh and npm are all
// fakes in the run folder; nothing is installed, booted or sent anywhere.
//
//   node scripts/rust-compare/compare-devices-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, project, restrictedCookie, outcomeOf, sleep } =
  openWorkspace("devices");
const here = import.meta.dirname;

const programs = NodePath.join(run, "programs");
const sdk = NodePath.join(run, "sdk");
for (const dir of [programs, NodePath.join(sdk, "platform-tools"), NodePath.join(sdk, "emulator")])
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
function install(kind: Kind) {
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
}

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

/** Times and run folders differ between any two runs. */
const normalise = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(normalise);
  if (typeof value === "string") {
    if (/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(value)) return "<time>";
    let text = value;
    for (const kind of ["node", "rust"] as const) {
      for (const folder of [baseOf(kind), fakesOf(kind)]) {
        text = text.split(folder).join("<folder>");
      }
    }
    return text;
  }
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => [key, normalise(entry)]),
  );
};

type Results = Array<readonly [name: string, value: unknown]>;
/** The process ids of the hubs each server started, checked after it stops. */
const hubs: Partial<Record<Kind, number[]>> = {};

const lines = (file: string) =>
  NodeFS.existsSync(file) ? NodeFS.readFileSync(file, "utf8").split("\n").filter(Boolean) : [];
const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

const socketExchange = (url: string, cookie: string) =>
  new Promise<unknown>((resolve) => {
    const socket = new WebSocket(url, { headers: { Cookie: cookie } } as never);
    const seen: string[] = [];
    const finish = (how: string) => resolve({ how, seen });
    socket.addEventListener("message", (event) => {
      seen.push(String(event.data));
      if (seen.length === 1) socket.send("ping");
      else {
        socket.close();
        finish("answered");
      }
    });
    socket.addEventListener("error", () => finish("refused"));
    socket.addEventListener("close", () => finish("closed"));
  });

async function scenario(kind: Kind, port: number): Promise<Results> {
  const results: Results = [];
  // The server makes its own data folder (the Rust server refuses one with
  // inherited permissions), then the tools go in and it starts again.
  await (await start(kind, port, [], environment(kind))).stop();
  install(kind);
  const server = await start(kind, port, [], environment(kind));
  try {
    const owner = await connect(server);
    const readerCookie = await restrictedCookie(server, ["orchestration:read"]);
    const nobodyCookie = await restrictedCookie(server, ["access:read"]);
    const reader = await connect(server, readerCookie);
    const nobody = await connect(server, nobodyCookie);

    const states = owner.send("subscribeDeviceState", {});
    await owner.until(states, (queue) => queue.length > 0, "first device state");
    const readerStates = reader.send("subscribeDeviceState", {});
    await reader.until(readerStates, (queue) => queue.length > 0, "reader device state");
    results.push(["reader first state", normalise(reader.events(readerStates)[0])]);
    const refused = nobody.send("subscribeDeviceState", {});
    await nobody.until(refused, (queue) => queue.length > 0, "refused device state");
    results.push(["nobody state", normalise(nobody.events(refused))]);

    const call = async (name: string, tag: string, payload: unknown, socket = owner) => {
      results.push([name, outcomeOf(await socket.call(tag, payload as Json), normalise)]);
      // State events follow their reply; let them arrive before the next request.
      await sleep(150);
    };
    const http = async (name: string, path: string, init: RequestInit = {}, cookie?: string) => {
      const response = await fetch(`http://127.0.0.1:${server.port}/api/device-hub${path}`, {
        ...init,
        headers: { cookie: cookie ?? server.cookie, ...init.headers },
      });
      const type = response.headers.get("content-type")?.split(";")[0] ?? null;
      const bytes = Buffer.from(await response.arrayBuffer());
      const text = bytes.toString("utf8");
      results.push([
        name,
        {
          status: response.status,
          type,
          cache: response.headers.get("cache-control"),
          sniff: response.headers.get("x-content-type-options"),
          policy: response.headers.get("content-security-policy"),
          cookie: response.headers.get("set-cookie"),
          hub: response.headers.get("x-hub"),
          body:
            type === "image/png"
              ? bytes.toString("base64")
              : type === "multipart/x-mixed-replace"
                ? // How often the last frame is repeated depends on the clock.
                  { frames: Math.min(2, text.split("--frame").length - 1) }
                : type === "application/json"
                  ? // Field by field; an error's trace id differs on every request.
                    normalise({ ...JSON.parse(text), traceId: undefined })
                  : normalise(text),
        },
      ]);
    };

    // Before anything has started the device tools.
    await http("hub before start", "/api/devices");
    await http("hub unlisted before start", "/api/nope");
    await call("list disabled", "device.list", {});
    await call("inspect disabled", "device.list", { inspectOnly: true });
    await call("open disabled", "device.open", {
      threadId: "t1",
      deviceId: "Pixel_Fake",
      platform: "android",
    });
    await call("shutdown disabled", "device.shutdown", {
      deviceId: "Pixel_Fake",
      platform: "android",
    });
    await call("detail disabled", "device.detail", { deviceId: "PHONE123" });

    const target = { deviceId: "emulator-5554" };
    const samples: Array<[string, Json]> = [
      ["device.configure", { enabled: true }],
      ["device.list", { retryHostId: "local" }],
      ["device.testHost", { id: "box", label: "Box", target: "fake-host.invalid" }],
      ["device.easAccount", {}],
      ["device.simlockIdentity", {}],
      ["device.open", { threadId: "t1", deviceId: "PHONE123", platform: "android" }],
      ["device.close", { threadId: "t1" }],
      ["device.shutdown", { deviceId: "PHONE123", platform: "android" }],
      ["device.detail", target],
      ["device.action", { ...target, type: "clearLocation" }],
    ];
    for (const [tag, payload] of samples) {
      await call(`${tag} reader`, tag, tag === "device.configure" ? {} : payload, reader);
      await call(`${tag} nobody`, tag, payload, nobody);
      await call(`${tag} null`, tag, null);
      await call(`${tag} wrong types`, tag, {
        enabled: "yes",
        retryHostId: 4,
        id: 4,
        hostId: 4,
        threadId: 4,
        deviceId: 4,
        gatewayUrl: 4,
      });
    }
    await call("reader plain list", "device.list", {}, reader);
    await call("reader update tool", "device.list", { updateTool: "hub" }, reader);
    await call(
      "reader inspect with retry",
      "device.list",
      { inspectOnly: true, retryHostId: "local" },
      reader,
    );

    await call("enable", "device.configure", { enabled: true, onboardingCompleted: true });
    await call("list", "device.list", {});
    await call("inspect", "device.list", { inspectOnly: true });
    await call("retry local", "device.list", { retryHostId: "local" });
    await call("retry unknown", "device.list", { retryHostId: "nope" });
    await call("update hub", "device.list", { updateTool: "hub" });
    await call("update agent", "device.list", { updateTool: "agent" });
    await call("update unknown", "device.list", { updateTool: "x" });

    await call("test host", "device.testHost", samples[2]![1]);
    await call("test host reserved id", "device.testHost", {
      id: "local",
      label: "Box",
      target: "fake-host.invalid",
    });
    await call("test host dash target", "device.testHost", {
      id: "box",
      label: "Box",
      target: "-o",
    });
    await call("eas missing host", "device.easAccount", { hostId: "missing" });
    await call("simlock dead gateway", "device.simlockIdentity", {
      gatewayUrl: "http://127.0.0.1:1",
    });
    await call("simlock dead gateway token", "device.simlockIdentity", {
      gatewayUrl: "http://127.0.0.1:1",
      agentToken: "made-up",
    });

    const open = (deviceId: string, extra: Json = {}) => ({
      threadId: "t1",
      deviceId,
      platform: "android",
      ...extra,
    });
    await call("open not booted", "device.open", open("Pixel_Fake", { boot: false }));
    await call("open boots", "device.open", open("Pixel_Fake"));
    await call("open again", "device.open", open("emulator-5554"));
    await call("open by avd name", "device.open", open("Pixel_Fake", { threadId: "t2" }));
    await call("open phone", "device.open", open("PHONE123"));
    await call("open disk full", "device.open", open("Broken_Fake"));
    await call("open unknown", "device.open", open("nope"));
    await call("open ios", "device.open", open("Pixel_Fake", { platform: "ios" }));
    await call("open unknown host", "device.open", open("PHONE123", { hostId: "nope" }));

    await call("detail emulator", "device.detail", target);
    await call("detail phone", "device.detail", { deviceId: "PHONE123", hostId: "local" });
    await call("detail unknown", "device.detail", { deviceId: "nope" });
    await call("detail unknown host", "device.detail", { ...target, hostId: "nope" });
    const actions: Array<[string, Json]> = [
      ["appearance", { type: "setAppearance", value: "light" }],
      ["text size", { type: "setTextSize", value: "large" }],
      ["network", { type: "setToggle", setting: "networkEnabled", value: false }],
      ["reduce motion", { type: "setToggle", setting: "reduceMotion", value: true }],
      ["voice over", { type: "setToggle", setting: "voiceOver", value: true }],
      ["glass", { type: "setLiquidGlass", value: "clear" }],
      ["color", { type: "setColorFilter", value: "grayscale" }],
      ["orientation", { type: "setOrientation", value: "landscape_left" }],
      ["location", { type: "setLocation", latitude: 12.5, longitude: -3.25 }],
      ["far location", { type: "setLocation", latitude: 100, longitude: 0 }],
      ["clear location", { type: "clearLocation" }],
      [
        "permission",
        {
          type: "setPermission",
          appId: "com.example.sample",
          permission: "camera",
          decision: "grant",
        },
      ],
      ["open url", { type: "openUrl", url: "https://example.com/a b" }],
      ["open url fails", { type: "openUrl", url: "https://fail.example/" }],
      ["press home", { type: "pressHome" }],
      ["unknown action", { type: "fly" }],
    ];
    for (const [name, action] of actions) {
      await call(`action ${name}`, "device.action", { ...target, ...action });
    }

    // The hub behind the proxy.
    await http("hub devices", "/api/devices");
    await http("hub devices reader", "/api/devices", {}, readerCookie);
    await http("hub devices nobody", "/api/devices", {}, nobodyCookie);
    await http("hub devices signed out", "/api/devices", {}, "none=1");
    await http("hub unlisted", "/api/nope");
    await http("hub shell path", "/vendor/serve-sim/exec");
    await http("hub root", "");
    await http("hub post to read path", "/api/devices", { method: "POST" });
    await http("hub query", "/vendor/serve-emu/api/devices?device=a%20b&x=1&x=2", {
      headers: { "x-forwarded-proto": "https" },
    });
    await http("hub screenshot", "/vendor/serve-emu/api/screenshot?device=emulator-5554", {
      method: "POST",
    });
    await http("hub proxied screenshot", "/vendor/serve-emu/api/screenshot?device=PHONE123", {
      method: "POST",
    });
    await http(
      "hub fold reader",
      "/vendor/serve-emu/api/fold",
      { method: "POST", body: "{}" },
      readerCookie,
    );
    await http("hub fold", "/vendor/serve-emu/api/fold", { method: "POST", body: '{"a":1}' });
    await http("hub mjpeg", "/vendor/serve-sim/helper/x/stream.mjpeg");
    const hubSocket = (path: string) => `ws://127.0.0.1:${server.port}/api/device-hub${path}`;
    for (const [name, path, cookie] of [
      ["devices", "/api/devices/ws", server.cookie],
      ["devices reader", "/api/devices/ws", readerCookie],
      ["stream", "/vendor/serve-emu/ws?device=emulator-5554", server.cookie],
      ["stream reader", "/vendor/serve-emu/ws", readerCookie],
      ["unlisted", "/api/nope/ws", server.cookie],
    ] as const) {
      results.push([`hub socket ${name}`, await socketExchange(hubSocket(path), cookie)]);
    }

    await call("close one", "device.close", { threadId: "t1", deviceId: "PHONE123" });
    await call("close nothing", "device.close", { threadId: "nobody" });
    await call("close and shut down", "device.close", { threadId: "t1", shutdown: true });
    await call("open after close", "device.open", open("Pixel_Fake"));
    await call("shutdown", "device.shutdown", { deviceId: "emulator-5554", platform: "android" });
    await call("shutdown unknown", "device.shutdown", { deviceId: "nope", platform: "android" });
    await call("close all", "device.close", { threadId: "t1" });

    // Archiving a thread releases the devices it holds.
    await owner.call("projects.mutate", {
      type: "project.create",
      commandId: "cleanup-project",
      projectId: "cleanup",
      title: "cleanup",
      workspaceRoot: project,
    });
    await owner.call("orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "cleanup-thread",
      threadId: "cleanup",
      projectId: "cleanup",
      title: "cleanup",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    await call("open for a thread", "device.open", open("PHONE123", { threadId: "cleanup" }));
    await owner.call("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "cleanup-archive",
      threadId: "cleanup",
    });
    await sleep(2_000);
    const latest = owner.events(states).at(-1) as { sessions?: Json[] } | undefined;
    results.push([
      "held after the archive",
      (latest?.sessions ?? []).filter((session) => session.threadId === "cleanup").length,
    ]);

    await call("agent access on", "device.configure", { agentAccessEnabled: true });
    await call("agent access off", "device.configure", { agentAccessEnabled: false });
    await call("disable", "device.configure", { enabled: false });
    await call("list after disable", "device.list", {});
    await http("hub after disable", "/api/devices");

    await sleep(1_000);
    results.push(["states", normalise(owner.events(states))]);
    results.push([
      "hub requests",
      normalise(lines(NodePath.join(fakesOf(kind), "requests.log")).toSorted()),
    ]);
    results.push([
      "tool commands",
      normalise(lines(NodePath.join(fakesOf(kind), "commands.log")).toSorted()),
    ]);
    owner.close();
    reader.close();
    nobody.close();
  } finally {
    await server.stop();
    await sleep(1_000);
    hubs[kind] = lines(NodePath.join(fakesOf(kind), "hub.pid")).map(Number);
    console.log(
      `${kind}: ${hubs[kind]!.length} hub(s) started, ${hubs[kind]!.filter(alive).length} left running after the server was stopped`,
    );
    // Fakes started by this run, stopped by the ids they wrote.
    for (const pid of hubs[kind]!.filter(alive)) process.kill(pid);
  }
  return results;
}

const base = 46_500 + (process.pid % 200) * 2;
const node = await scenario("node", base);
const rust = await scenario("rust", base + 1);

let same = 0;
const different: string[] = [];
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const a = JSON.stringify(node[index]);
  const b = JSON.stringify(rust[index]);
  if (a === b) same++;
  else different.push(`node ${a?.slice(0, 1500)}\nrust ${b?.slice(0, 1500)}`);
}
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
