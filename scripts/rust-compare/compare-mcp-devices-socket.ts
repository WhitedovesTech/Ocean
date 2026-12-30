#!/usr/bin/env node
// The agent's device tools, asked the same things on the Node server and the
// Rust server by stand-in agents. The device hub and every device program are
// fakes in the run folder; nothing is installed, booted or sent anywhere.
//
//   node scripts/rust-compare/compare-mcp-devices-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { deviceFakes } from "./device-fakes.ts";
import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-devices");
const { run, args, sleep } = workspace;
const { baseOf, fakesOf, install, environment } = deviceFakes(run);

/** Each server has its own folders, written plainly or inside JSON text. */
const settle = (value: unknown): unknown => {
  let text = JSON.stringify(value ?? null);
  for (const kind of ["node", "rust"] as const) {
    // Node keeps its state in a folder below the base one.
    const state = kind === "node" ? NodePath.join(baseOf(kind), "userdata") : baseOf(kind);
    for (const folder of [state, baseOf(kind), fakesOf(kind)]) {
      for (const form of [folder, folder.replaceAll("\\", "/")]) {
        const once = JSON.stringify(form).slice(1, -1);
        text = text.replaceAll(JSON.stringify(once).slice(1, -1), "<folder>");
        text = text.replaceAll(once, "<folder>").replaceAll(form, "<folder>");
      }
    }
  }
  return JSON.parse(text);
};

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

async function scenario(kind: Kind): Promise<Array<[string, unknown]>> {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["plain"],
    held: ["plain", "driver", "second"],
    env: environment(kind),
  });
  const step = (name: string, value: unknown) =>
    void steps.push([name, settle(agent.normalise(value))]);
  try {
    // Looked for at the first device request, so the server can already run.
    install(kind);

    const plain = await agent.open();
    const listed = (await plain.send("tools/list", {})).body as {
      result?: { tools?: Array<{ name: string }> };
    };
    step(
      "the device tools listed",
      (listed.result?.tools ?? []).filter((tool) => tool.name.startsWith("device_")),
    );
    for (const name of ["device_list", "device_open", "device_screenshot", "device_close"]) {
      step(`${name} without device access`, (await plain.tool(name, {})).body);
    }

    const enabled = await agent.call("device.configure", {
      enabled: true,
      agentAccessEnabled: true,
      onboardingCompleted: true,
    });
    step("device access turned on", "success" in enabled);
    await agent.chat("driver", {
      initialMessage: {
        messageId: "m-driver",
        text: "keep this turn open until stopped",
        attachments: [],
      },
    });
    await agent.chat("second");
    const driver = await agent.open(agent.tokenOf("driver"));
    const second = await agent.open(agent.tokenOf("second"));

    const call = async (name: string, tool: string, input: Json, session = driver) => {
      step(name, (await session.tool(tool, input)).body);
      // The device state follows the reply.
      await sleep(300);
    };
    const emulator = { deviceId: "Pixel_Fake", platform: "android" };

    await call("list", "device_list", {});
    await call("list of an unknown host", "device_list", { hostId: "nope" });
    await call("screenshot with nothing open", "device_screenshot", {});
    await call("close with nothing open", "device_close", {});
    await call("open an unknown device", "device_open", { deviceId: "nope" });
    await call("open on a platform without devices", "device_open", { platform: "ios" });
    await call("open on an unknown host", "device_open", { ...emulator, hostId: "nope" });
    await call("open with a wrong type", "device_open", { deviceId: 4 });
    await call("open with an unknown argument", "device_open", { ...emulator, boot: false });
    await call("open with a text null", "device_open", { ...emulator, hostId: "null" });
    await call("open", "device_open", emulator);
    await call("open again", "device_open", { deviceId: "emulator-5554" });
    await call("list with it open", "device_list", {});
    await call("screenshot", "device_screenshot", {});
    await call("screenshot by id", "device_screenshot", { deviceId: "emulator-5554" });
    await call("screenshot of a device not open", "device_screenshot", { deviceId: "PHONE123" });
    await call("open the phone", "device_open", { deviceId: "PHONE123" });
    await call("close the phone", "device_close", { deviceId: "PHONE123" });
    await call("another chat opens the same device", "device_open", emulator, second);
    await call("its screenshot", "device_screenshot", {}, second);

    const interrupted = (await second.tool("ocean_thread_interrupt", { threadId: "driver" }))
      .body as { result?: { isError?: boolean } };
    step("the first chat's turn is stopped", interrupted.result?.isError !== true);
    await agent.settled("driver");
    const stopped = (await agent.call("orchestration.getThreadProjection", {
      threadId: "driver",
    })) as { success?: { runs: Array<{ status: string }> } };
    step(
      "the first chat's runs",
      stopped.success?.runs.map((one) => one.status),
    );
    await call("opens it again once the other is idle", "device_open", emulator, second);
    await call("a stopped chat opens", "device_open", emulator);
    await call("a stopped chat lists", "device_list", {});
    await call("close and shut down", "device_close", { shutdown: true }, second);
    await call("list after closing", "device_list", {}, second);

    await agent.call("device.configure", { enabled: false });
    await call("list with device support off", "device_list", {}, second);
    await call("open with device support off", "device_open", emulator, second);
    step(
      "device commands",
      // How often a booting device is asked about depends on the clock.
      [...new Set(lines(NodePath.join(fakesOf(kind), "commands.log")))].toSorted(),
    );
  } finally {
    await agent.close();
    await sleep(1_000);
    // Fakes started by this run, stopped by the ids they wrote.
    for (const pid of lines(NodePath.join(fakesOf(kind), "hub.pid"))
      .map(Number)
      .filter(alive)) {
      process.kill(pid);
    }
  }
  return steps;
}

const node = await scenario("node");
const rust = await scenario("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("MCP devices", node, rust, args.includes("--show")) ? 1 : 0;
