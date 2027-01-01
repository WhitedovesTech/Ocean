#!/usr/bin/env node
// What the Diagnostics page asks, of both servers: the trace summary of the
// same files, the live processes of a chat held open on the stand-in agent,
// ending one of them and every refusal to, and the resource history. Both run
// the same resource monitor. Nothing but processes this test started is ended.
//
//   node scripts/rust-compare/compare-diagnostics-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
//     --monitor <ocean-resource-monitor.exe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, run, start, connect, outcomeOf, sleep, project } = openWorkspace("diagnostics");
const monitor = args[args.indexOf("--monitor") + 1];
if (!args.includes("--monitor") || monitor === undefined || !NodeFS.existsSync(monitor))
  throw new Error("Pass --monitor <ocean-resource-monitor.exe>");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  enableProviderUpdateChecks: false,
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

// ── Trace files ─────────────────────────────────────────────────────
const nanos = (millis: number) => `${BigInt(millis) * 1_000_000n}`;
const at = 1_790_000_000_000;
const span = (index: number, change: Json = {}): Json => ({
  name: "server.work",
  traceId: `trace-${index}`,
  spanId: `span-${index}`,
  durationMs: index * 10,
  startTimeUnixNano: nanos(at + index),
  endTimeUnixNano: nanos(at + index * 100),
  exit: { _tag: "Success" },
  attributes: {},
  events: [],
  ...change,
});
const failed = (index: number, cause: string, name = "git.run") =>
  span(index, { name, exit: { _tag: "Failure", cause } });
const older = [span(1), failed(2, " boom "), "not json", JSON.stringify([1]), ""];
const newer = [
  span(3, { durationMs: 5_000 }),
  span(4, { durationMs: 1_000, name: "server.slow" }),
  failed(5, "boom"),
  failed(6, "other"),
  failed(7, "other"),
  span(8, {
    name: "ws.watch",
    durationMs: 90_000,
    exit: { _tag: "Interrupted" },
    attributes: { "rpc.method": "subscribeServerConfig" },
  }),
  span(9, {
    name: "ws.call",
    durationMs: 2_000,
    exit: null,
    status: { code: "1", message: "Interrupted" },
    attributes: { "rpc.method": "server.getConfig" },
  }),
  span(10, { exit: null, status: { code: "2", message: " status failure " } }),
  span(11, {
    events: [
      { name: "starting", timeUnixNano: nanos(at), attributes: { "effect.logLevel": "Info" } },
      { name: " careful ", timeUnixNano: nanos(at + 5), attributes: { "effect.logLevel": "WARN" } },
      { timeUnixNano: "soon", attributes: { "effect.logLevel": "Error" } },
      { name: "no level", attributes: {} },
    ],
  }),
  { name: "", traceId: "t", spanId: "s", durationMs: 1, endTimeUnixNano: nanos(at) },
  ...Array.from({ length: 24 }, (_, index) => failed(20 + index, `cause ${index % 12}`, "many")),
];
const lines = (entries: ReadonlyArray<unknown>) =>
  `${entries.map((entry) => (typeof entry === "string" ? entry : JSON.stringify(entry))).join("\n")}\n`;

/** Every value the same in both runs: times, paths and ids are not. */
const normalise = (kind: Kind, value: unknown): unknown =>
  JSON.parse(
    (JSON.stringify(value) ?? "null")
      .split(JSON.stringify(stateOf(kind)).slice(1, -1))
      .join("<state>"),
  );

/** What a value is made of, with numbers and times as their kinds. */
function shape(value: unknown): unknown {
  if (Array.isArray(value)) return value.length === 0 ? [] : [shape(value[0])];
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value as Json)
        .toSorted(([left], [right]) => left.localeCompare(right))
        // A process key is its id and start time.
        .map(([key, part]) => [key, key === "processKey" ? "key" : shape(part)]),
    );
  }
  if (typeof value === "number") return "number";
  if (typeof value === "string" && /^\d{4}-\d\d-\d\dT[\d:.]+Z$/.test(value)) return "time";
  if (typeof value === "string" && /^\d+:\d\d$/.test(value)) return "elapsed";
  return value;
}

const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

interface Entry {
  readonly pid: number;
  readonly startTimeMs: number;
  readonly name: string;
  readonly command: string;
  readonly depth: number;
  readonly status: string;
  readonly elapsed: string;
  readonly childPids: ReadonlyArray<number>;
  readonly ppid: number;
}

async function see(kind: Kind): Promise<Record<string, unknown>> {
  const state = stateOf(kind);
  const env = { OCEAN_RESOURCE_MONITOR_PATH: monitor!, OCEAN_TRACE_MIN_LEVEL: "None" };
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0, [], env)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  const server = await start(kind, 0, [], env);
  const seen: Record<string, unknown> = {};
  // A process of the test's own, which neither server may end.
  const stranger = NodeChildProcess.spawn(process.execPath, ["-e", "setInterval(()=>{},1000)"], {
    stdio: "ignore",
  });
  try {
    const socket = await connect(server);
    const ask = async (method: string, payload: Json) =>
      outcomeOf(await socket.call(method, payload), (value) => value) as { success?: Json };
    const value = async (method: string, payload: Json) => {
      const reply = await ask(method, payload);
      if (reply.success === undefined) throw new Error(`${method}: ${JSON.stringify(reply)}`);
      return reply.success;
    };

    const logs = NodePath.join(state, "logs");
    NodeFS.mkdirSync(logs, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(logs, "server.trace.ndjson.1"), lines(older));
    NodeFS.writeFileSync(NodePath.join(logs, "server.trace.ndjson"), lines(newer));
    seen["trace summary"] = normalise(kind, {
      ...(await value("server.getTraceDiagnostics", {})),
      readAt: undefined,
    });

    await ask("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await ask("orchestration.launchThread", {
      commandId: "l",
      threadId: "t",
      projectId: "p1",
      title: "Chat",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: "m", text: "keep this turn open", attachments: [] },
    });

    const listed = async () =>
      (await value("server.getProcessDiagnostics", {})) as unknown as {
        serverPid: number;
        processCount: number;
        totalRssBytes: number;
        totalCpuPercent: number;
        processes: ReadonlyArray<Entry>;
        error: Json;
      };
    /** The stand-in agent: its shell and the script it runs. */
    const agent = (processes: ReadonlyArray<Entry>) => {
      for (const shell of processes.filter((entry) => entry.name === "cmd.exe")) {
        const script = processes.find(
          (entry) => entry.ppid === shell.pid && entry.name === "codex",
        );
        if (script !== undefined) return { shell, script };
      }
      return undefined;
    };
    let found: Awaited<ReturnType<typeof listed>> | undefined;
    for (let tries = 0; tries < 60; tries += 1) {
      found = await listed();
      if (agent(found.processes)) break;
      await sleep(500);
    }
    const running = agent(found!.processes);
    if (!running)
      throw new Error(`${kind}: the stand-in agent was not listed: ${JSON.stringify(found)}`);
    const describe = (entry: Entry) => ({
      name: entry.name,
      command: entry.command,
      depth: entry.depth,
      status: entry.status,
      elapsed: /^\d+:\d\d$/.test(entry.elapsed),
      children: entry.childPids.filter((pid) => pid === running.script.pid).length,
    });
    seen["the agent's shell"] = describe(running.shell);
    seen["the agent's script"] = describe(running.script);
    seen["process list shape"] = shape({ ...found, processes: [running.shell] });
    seen["process totals"] = {
      count: found!.processCount === found!.processes.length,
      memory:
        found!.totalRssBytes ===
        found!.processes.reduce(
          (sum, entry) => sum + (entry as unknown as Json & { rssBytes: number }).rssBytes,
          0,
        ),
      server: found!.processes.every((entry) => entry.pid !== found!.serverPid),
      stranger: found!.processes.every((entry) => entry.pid !== stranger.pid),
    };

    // ── The live stream and the history ───────────────────────────
    const stream = socket.send("subscribeResourceTelemetry", {});
    await socket.until(stream, (queue) => queue.length > 3, "telemetry samples");
    interface Telemetry {
      readonly processes: ReadonlyArray<{
        readonly identity: { readonly pid: number };
        readonly category: string;
        readonly name: string;
        readonly depth: number;
      }>;
      readonly sampleIntervalMs: number;
      readonly health: Json & { readonly sidecarPid: Json };
    }
    const snapshot = socket.events(stream).at(-1) as unknown as Telemetry;
    const categoryOf = (pid: number) =>
      snapshot.processes.find((entry) => entry.identity.pid === pid)?.category ?? "absent";
    const sidecar = (snapshot.health.sidecarPid as { value?: number }).value!;
    // Node counts the bytes its own services write; this server counts none.
    console.log(`KNOWN DIFFERENCE (1): ${kind} instrumented application I/O entries`);
    seen["telemetry shape"] = shape({
      ...snapshot,
      attribution: { ...(snapshot as unknown as { attribution: Json }).attribution, entries: [] },
      processes: snapshot.processes.filter((entry) => entry.identity.pid === running.shell.pid),
      health: { ...snapshot.health, lastSampleAt: undefined },
    });
    seen["telemetry categories"] = {
      server: categoryOf(found!.serverPid),
      monitor: categoryOf(sidecar),
      shell: categoryOf(running.shell.pid),
      script: categoryOf(running.script.pid),
      stranger: categoryOf(stranger.pid!),
      first: snapshot.processes[0]?.identity.pid === found!.serverPid,
      interval: snapshot.sampleIntervalMs,
    };
    await sleep(3_000);
    interface History {
      readonly windowMs: number;
      readonly bucketMs: number;
      readonly buckets: ReadonlyArray<Json>;
      readonly topProcesses: ReadonlyArray<
        Json & { readonly identity?: { readonly pid: number }; readonly pid?: number }
      >;
      readonly retainedSampleCount: number;
      readonly health?: Json;
    }
    for (const method of [
      "server.getResourceTelemetryHistory",
      "server.getProcessResourceHistory",
    ]) {
      const history = (await value(method, {
        windowMs: 60_000,
        bucketMs: 10_000,
      })) as unknown as History;
      const mine = history.topProcesses.find(
        (entry) => (entry.identity?.pid ?? entry.pid) === running.script.pid,
      );
      seen[`${method}: shape`] = shape({ ...history, topProcesses: mine ? [mine] : [] });
      seen[`${method}: window`] = {
        windowMs: history.windowMs,
        bucketMs: history.bucketMs,
        buckets: history.buckets.length === 6 || history.buckets.length === 7,
        sampled: history.retainedSampleCount > 0,
        monitorListed: history.topProcesses.some(
          (entry) => (entry.identity?.pid ?? entry.pid) === sidecar,
        ),
      };
    }
    const narrow = (await value("server.getResourceTelemetryHistory", {
      windowMs: 1,
      bucketMs: 999_999,
    })) as unknown as History;
    seen["a window out of range"] = { windowMs: narrow.windowMs, bucketMs: narrow.bucketMs };
    seen["restart"] = (await value("server.retryResourceTelemetry", {})).accepted;

    // ── Ending processes ──────────────────────────────────────────
    const signal = async (name: string, payload: Json) => {
      const reply = await ask("server.signalProcess", payload);
      seen[name] =
        reply.success === undefined
          ? "refused payload"
          : JSON.parse(
              JSON.stringify({ ...reply.success, pid: undefined }).replace(
                /Process \d+/,
                "Process <pid>",
              ),
            );
    };
    await signal("the server itself", {
      pid: found!.serverPid,
      startTimeMs: 0,
      signal: "SIGKILL",
    });
    await signal("a process that is not the server's", {
      pid: stranger.pid,
      startTimeMs: Math.floor(Date.now() / 1000) * 1000,
      signal: "SIGKILL",
    });
    await signal("another start time", {
      pid: running.script.pid,
      startTimeMs: running.script.startTimeMs - 1_000,
      signal: "SIGKILL",
    });
    await signal("an unknown signal", {
      pid: running.script.pid,
      startTimeMs: running.script.startTimeMs,
      signal: "SIGHUP",
    });
    seen["alive after refusals"] = {
      script: alive(running.script.pid),
      stranger: alive(stranger.pid!),
    };
    await signal("the agent's script", {
      pid: running.script.pid,
      startTimeMs: running.script.startTimeMs,
      signal: "SIGKILL",
    });
    for (let tries = 0; tries < 40 && alive(running.script.pid); tries += 1) await sleep(250);
    seen["after ending it"] = {
      script: alive(running.script.pid),
      listed: (await listed()).processes.some((entry) => entry.pid === running.script.pid),
      stranger: alive(stranger.pid!),
    };
    await signal("again", {
      pid: running.script.pid,
      startTimeMs: running.script.startTimeMs,
      signal: "SIGINT",
    });
    socket.close();
    return seen;
  } finally {
    stranger.kill();
    await server.stop();
  }
}

const node = await see("node");
const rust = await see("rust");
let passed = 0;
let failures = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failures += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])?.slice(0, 1200)}\n  rust=${JSON.stringify(rust[name])?.slice(0, 1200)}`,
    );
  }
}
NodeFS.writeFileSync(NodePath.join(run, "seen.json"), JSON.stringify({ node, rust }, null, 1));
console.log(`Diagnostics socket comparison: ${passed} passed, ${failures} failed.`);
process.exitCode = failures === 0 ? 0 : 1;
