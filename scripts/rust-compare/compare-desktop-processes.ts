// Compares desktop process telemetry sent on the inherited desktop pipe.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import { fakeAgentSettings } from "./decoy.ts";
import { type Kind, startDesktop, testProfile } from "./desktop-server.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";

const { args, connect, run } = openWorkspace("desktop-processes");
const argument = (name: string) => args[args.indexOf(name) + 1];
const rustBin = argument("--rust-bin")!;
const monitor = argument("--monitor");
if (!monitor || !NodeFS.existsSync(monitor))
  throw new Error("Pass --monitor <ocean-resource-monitor.exe>");
const now = Date.now();
const types = ["Browser", "Tab", "GPU", "Utility", "Tab", "Utility"];
const processes = types.map((type, index) => ({
  pid: 2_000_000_000 + index,
  creationTimeMs: now - 60_000,
  type,
  name: `fixture-${index}`,
  cpuPercent: 3 + index,
  cumulativeCpuSeconds: 10 + index,
  idleWakeupsPerSecond: 0,
  workingSetBytes: 1024 * (index + 1),
  peakWorkingSetBytes: 2048 * (index + 1),
}));
async function scenario(kind: Kind) {
  const root = NodePath.join(run, kind);
  const { env } = testProfile(root);
  env.OCEAN_DESKTOP_NO_SYSTEM_CHANGES = "1";
  const home = NodePath.join(root, "ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), fakeAgentSettings(root));
  const server = await startDesktop({
    kind,
    rustBin,
    webDir: NodePath.join(run, "web"),
    home,
    env,
    settings: { resourceMonitorPath: monitor },
  });
  try {
    server.telemetry({ version: 1, type: "desktopTelemetryHello", electronPid: processes[0]!.pid });
    server.telemetry({
      version: 1,
      type: "desktopTelemetry",
      sequence: 1,
      sampledAtUnixMs: now,
      electronPid: processes[0]!.pid,
      speedLimitPercent: null,
      electronProcesses: processes,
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
        updatedAt: new Date(now).toISOString(),
      },
    });
    const socket = await connect(server);
    const stream = socket.send("subscribeResourceTelemetry", {});
    const events = await socket.until(stream, (items) => items.length >= 4, "desktop telemetry");
    const snapshot = events.at(-1)!;
    const metrics = ((snapshot.processes ?? []) as Json[]).filter((entry) =>
      processes.some((expected) => expected.pid === (entry.identity as Json)?.pid),
    );
    socket.close();
    return metrics
      .map((entry) => {
        const {
          runTimeMs: _runTimeMs,
          firstSeenAt: _firstSeenAt,
          lastSeenAt: _lastSeenAt,
          ...stable
        } = entry;
        return stable;
      })
      .sort((a, b) => Number((a.identity as Json).pid) - Number((b.identity as Json).pid));
  } finally {
    await server.stop();
  }
}
const node = await scenario("node");
const rust = await scenario("rust");
const sorted = (value: unknown): unknown =>
  Array.isArray(value)
    ? value.map(sorted)
    : value !== null && typeof value === "object"
      ? Object.fromEntries(
          Object.entries(value)
            .sort(([a], [b]) => a.localeCompare(b))
            .map(([key, value]) => [key, sorted(value)]),
        )
      : value;
if (JSON.stringify(sorted(node)) !== JSON.stringify(sorted(rust))) {
  console.error(
    `FAIL desktop processes\nnode=${JSON.stringify(node)}\nrust=${JSON.stringify(rust)}`,
  );
  process.exit(1);
}
console.log(`PASS desktop processes: ${node.length} entries`);
if (node.length !== processes.length)
  throw new Error("the desktop fixture was not observed in full");
