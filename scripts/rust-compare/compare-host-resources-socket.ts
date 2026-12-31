#!/usr/bin/env node
// Compare server.getHostResources shape, ranges, and disk entries across Node and Rust.
// Live CPU/memory/disk readings move between reads, so compare structure and bounds.
// oxlint-disable effecttsgo/node-builtin-import -- Standalone comparison harness.
import * as NodeFS from "node:fs";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("host-resources");
const { args, run, start, connect, outcomeOf } = workspace;

type Disk = {
  mount?: unknown;
  label?: unknown;
  freeBytes?: unknown;
  totalBytes?: unknown;
  isOceanStorage?: unknown;
  isWslDrive?: unknown;
};

type Snapshot = {
  sampledAt?: unknown;
  cpuUtilization?: unknown;
  cpuCount?: unknown;
  availableMemoryBytes?: unknown;
  totalMemoryBytes?: unknown;
  diskFreeBytes?: unknown;
  diskTotalBytes?: unknown;
  disks?: unknown;
};

function summarise(raw: Snapshot) {
  const disks = Array.isArray(raw.disks) ? (raw.disks as Disk[]) : [];
  return {
    keys: Object.keys(raw).toSorted(),
    sampledAtOk: typeof raw.sampledAt === "number" && raw.sampledAt > 0,
    cpuUtilizationOk:
      raw.cpuUtilization === null ||
      (typeof raw.cpuUtilization === "number" &&
        raw.cpuUtilization >= 0 &&
        raw.cpuUtilization <= 1),
    cpuCount: raw.cpuCount,
    totalMemoryBytes: raw.totalMemoryBytes,
    availableMemoryOk:
      typeof raw.availableMemoryBytes === "number" &&
      raw.availableMemoryBytes >= 0 &&
      typeof raw.totalMemoryBytes === "number" &&
      raw.availableMemoryBytes <= raw.totalMemoryBytes,
    diskFreeOk:
      raw.diskFreeBytes === null ||
      (typeof raw.diskFreeBytes === "number" && raw.diskFreeBytes >= 0),
    diskTotalOk:
      raw.diskTotalBytes === null ||
      (typeof raw.diskTotalBytes === "number" && raw.diskTotalBytes > 0),
    diskMounts: disks.map((disk) => ({
      mount: disk.mount,
      label: typeof disk.label === "string" ? "string" : undefined,
      isOceanStorage: disk.isOceanStorage === true,
      hasPositiveTotal: typeof disk.totalBytes === "number" && disk.totalBytes > 0,
      freeWithinTotal:
        typeof disk.freeBytes === "number" &&
        typeof disk.totalBytes === "number" &&
        disk.freeBytes >= 0 &&
        disk.freeBytes <= disk.totalBytes,
    })),
  };
}

async function runSide(kind: Kind) {
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const result = outcomeOf(
      await socket.call("server.getHostResources", {}),
      (value) => value,
    ) as {
      success?: Snapshot;
    };
    socket.close();
    if (!result.success) return [["hostResources", result] as [string, unknown]];
    const value = result.success;
    return [
      ["hostResources shape", summarise(value)] as [string, unknown],
      ["hostResources raw valid", value.totalMemoryBytes !== 0 && value.cpuCount !== 0] as [
        string,
        unknown,
      ],
    ];
  } finally {
    await server.stop();
  }
}

const node = await runSide("node");
const rust = await runSide("rust");
const failed = compareSteps("Host resources", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
