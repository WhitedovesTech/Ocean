#!/usr/bin/env node
// Sends the same terminal requests to the Node server and to the Rust server
// over their real sockets and compares replies and events in order.
//
//   node scripts/rust-compare/compare-terminal-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// Needs apps/server/dist/bin.mjs (`pnpm --filter @ocean/server build:bundle`).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openWorkspace } from "./socket-servers.ts";

const { connect, restrictedCookie, start, sleep, project, run, args, outcomeOf } =
  openWorkspace("terminal");
type Kind = "node" | "rust";
type Json = Record<string, unknown>;

// Escape sequences and the screen repaints ConPTY chooses differ with timing.
const plain = (text: string) =>
  text
    .replace(/\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)/g, "")
    .replace(/\u001b\[[0-9;?<>=]*[ -/]*[@-~]/g, "")
    .replace(/\u001b./g, "");

const markers = [
  "OCEAN_ONE",
  "OCEAN_TWO",
  "OCEAN_AFTER_CLEAR",
  "OCEAN_THREE",
  "OCEAN_FOUR",
  "OCEAN_DONE",
];
const found = (text: string) => markers.filter((marker) => plain(text).includes(marker));

/** Removes what differs between two processes by nature. */
function normalise(value: unknown, key = ""): unknown {
  if (Array.isArray(value)) return value.map((item) => normalise(item));
  if (value === null || typeof value !== "object") {
    if (typeof value === "string") {
      if (key === "history") return found(value);
      if (key === "updatedAt") return "<time>";
      if (key === "sessionGeneration") return "<generation>";
      if (key === "managerId") return "<manager>";
      return value.replaceAll(project, "<project>").replaceAll(run, "<run>");
    }
    if (typeof value === "number") {
      if (key === "pid" || key === "terminalPid") return "<pid>";
      // How output splits into events depends on timing.
      if (key === "sequence") return "<sequence>";
    }
    return value;
  }
  const entries = Object.entries(value as Json)
    .filter(([name]) => name !== "traceId")
    .map(([name, item]) => [name, normalise(item, name)] as const)
    .toSorted(([a], [b]) => a.localeCompare(b));
  return Object.fromEntries(entries);
}

const outcome = (reply: Json) => outcomeOf(reply, normalise);

/** A stream's events with each run of output joined into one. */
function transcript(events: Json[]): unknown[] {
  const out: unknown[] = [];
  let text = "";
  let sequences: number[] = [];
  const flush = () => {
    if (sequences.length === 0 && text === "") return;
    const markersSeen = found(text);
    if (markersSeen.length > 0) out.push({ type: "output", markers: markersSeen });
    text = "";
    sequences = [];
  };
  let last = -1;
  let ordered = true;
  for (const event of events) {
    const sequence = event.sequence as number | undefined;
    if (sequence !== undefined) {
      ordered &&= sequence > last;
      last = sequence;
    }
    if (event.type === "output") {
      text += String(event.data);
      sequences.push(sequence ?? -1);
      continue;
    }
    flush();
    out.push(event.exit ? outcome(event) : normalise(event));
  }
  flush();
  out.push({ sequencesIncrease: ordered });
  return out;
}

async function scenario(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const record = (name: string, value: unknown) => steps.push([name, value]);
  let server = await start(kind, port);
  const env = { OCEAN_TERMINAL_SHELL: "cmd.exe" };
  const target = { threadId: "thread-compare", terminalId: "term-1" };
  const launch = { ...target, cwd: project, cols: 100, rows: 30, env };
  const has = (type: string) => (queue: Json[]) => queue.some((event) => event.type === type);
  const printed = (marker: string) => (queue: Json[]) =>
    plain(
      queue.map((event) => (event.type === "output" ? String(event.data) : "")).join(""),
    ).includes(marker);
  try {
    const socket = await connect(server);
    const metadata = socket.send("subscribeTerminalMetadata", {});
    await socket.until(metadata, has("snapshot"), "metadata");

    const opened = await socket.call("terminal.open", launch);
    record("open", outcome(opened));
    record("open again", outcome(await socket.call("terminal.open", launch)));
    const pid = (opened.exit as { value: { pid: number } }).value.pid;

    const attach = socket.send("terminal.attach", launch);
    await socket.until(attach, has("snapshot"), "snapshot");
    // Let the shell print its banner before typing.
    await sleep(1_500);
    record(
      "write",
      outcome(await socket.call("terminal.write", { ...target, data: "echo OCEAN_^ONE\r" })),
    );
    await socket.until(attach, printed("OCEAN_ONE"), "first marker");

    record(
      "resize",
      outcome(await socket.call("terminal.resize", { ...target, cols: 90, rows: 20 })),
    );
    await socket.until(attach, has("activity"), "resize activity");
    await sleep(500);

    const observe = socket.send("terminal.observe", {
      ...target,
      supportsSnapshotSequenceState: true,
    });
    await socket.until(observe, has("snapshot"), "observe snapshot");
    record("observe", transcript(socket.events(observe).slice(0, 1)));

    record("clear", outcome(await socket.call("terminal.clear", target)));
    await socket.until(attach, has("cleared"), "cleared");
    await socket.call("terminal.write", { ...target, data: "echo OCEAN_AFTER_^CLEAR\r" });
    await socket.until(attach, printed("OCEAN_AFTER_CLEAR"), "marker after clear");

    // A second client sees the history and then live output.
    const second = await connect(server);
    const reattach = second.send("terminal.attach", launch);
    await second.until(reattach, has("snapshot"), "reattach snapshot");
    record("reattach", transcript(second.events(reattach).slice(0, 1)));
    second.close();
    await sleep(300);

    await socket.call("terminal.write", { ...target, data: "exit 3\r" });
    await socket.until(attach, has("exited"), "exit");
    record(
      "write after exit",
      outcome(await socket.call("terminal.write", { ...target, data: "x" })),
    );
    record(
      "write with stale pid",
      outcome(await socket.call("terminal.write", { ...target, data: "x", expectedPid: pid })),
    );
    record("close", outcome(await socket.call("terminal.close", target)));
    await socket.until(attach, has("closed"), "closed");
    await socket.until(metadata, has("remove"), "metadata remove");
    record("attach events", transcript(socket.events(attach)));
    record(
      "metadata events",
      normalise(
        socket
          .events(metadata)
          .map((event) => event.type)
          .filter((type, index, all) => type !== all[index - 1]),
      ),
    );

    record(
      "write after close",
      outcome(await socket.call("terminal.write", { ...target, data: "x" })),
    );
    record("close unknown", outcome(await socket.call("terminal.close", target)));
    record(
      "clear unknown",
      outcome(await socket.call("terminal.clear", { ...target, terminalId: "term-9" })),
    );
    record(
      "resize unknown",
      outcome(
        await socket.call("terminal.resize", {
          ...target,
          terminalId: "term-9",
          cols: 80,
          rows: 24,
        }),
      ),
    );
    record(
      "open missing folder",
      outcome(
        await socket.call("terminal.open", {
          ...launch,
          terminalId: "term-2",
          cwd: NodePath.join(project, "missing"),
        }),
      ),
    );
    const unknown = await socket.call("terminal.attach", { ...target, terminalId: "term-3" });
    record("attach unknown without folder", outcome(unknown));
    record(
      "observe unknown",
      outcome(await socket.call("terminal.observe", { ...target, terminalId: "term-4" })),
    );
    const invalid = await socket.call("terminal.open", { ...launch, cols: 0 });
    record(
      "open with no columns",
      (invalid.exit as { cause?: Array<{ _tag: string }> }).cause?.[0]?._tag,
    );

    // Scopes: a reader may watch and not type.
    await socket.call("terminal.open", launch);
    const reader = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    record(
      "reader may not write",
      outcome(await reader.call("terminal.write", { ...target, data: "x" })),
    );
    record("reader may not open", outcome(await reader.call("terminal.open", launch)));
    const watched = reader.send("terminal.observe", target);
    await reader.until(watched, has("snapshot"), "reader snapshot");
    record("reader observes", "snapshot");
    reader.close();

    // History survives a restart of the server.
    await sleep(1_500);
    await socket.call("terminal.write", { ...target, data: "echo OCEAN_^TWO\r" });
    await sleep(1_500);
    socket.close();
    // The terminal outlives its socket.
    const after = await connect(server);
    const kept = after.send("terminal.attach", launch);
    await after.until(kept, has("snapshot"), "snapshot after disconnect");
    record("after disconnect", transcript(after.events(kept).slice(0, 1)));
    after.close();
    await server.stop();
    server = await start(kind, port + 20);
    const restarted = await connect(server);
    const reopened = await restarted.call("terminal.open", launch);
    record("after restart", outcome(reopened));
    await restarted.call("terminal.close", { threadId: target.threadId, deleteHistory: true });
    record("after delete", outcome(await restarted.call("terminal.open", launch)));
    await restarted.call("terminal.close", { threadId: target.threadId, deleteHistory: true });
    restarted.close();
  } finally {
    await server.stop();
  }
  return steps;
}

/** Split writes, incremental reattach, shared grids, restarts and heavy output. */
async function further(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const record = (name: string, value: unknown) => steps.push([name, value]);
  const server = await start(kind, port);
  const env = { OCEAN_TERMINAL_SHELL: "cmd.exe" };
  const target = { threadId: "thread-further", terminalId: "term-1" };
  const launch = { ...target, cwd: project, cols: 100, rows: 30, env };
  const has = (type: string) => (queue: Json[]) => queue.some((event) => event.type === type);
  const output = (queue: Json[]) =>
    plain(queue.map((event) => (event.type === "output" ? String(event.data) : "")).join(""));
  const printed = (marker: string) => (queue: Json[]) => output(queue).includes(marker);
  const snapshotOf = (queue: Json[]) =>
    queue.find((event) => event.type === "snapshot")?.snapshot as Json;
  try {
    const socket = await connect(server);
    const other = await connect(server);
    const attach = socket.send("terminal.attach", launch);
    await socket.until(attach, has("snapshot"), "snapshot");
    await sleep(1_500);
    const typeLine = async (data: string, marker: string) => {
      await socket.call("terminal.write", { ...target, data });
      await socket.until(attach, printed(marker), marker);
    };

    // Split writes.
    const write = async (name: string, fields: Json, from = socket) =>
      record(name, outcome(await from.call("terminal.write", { ...target, ...fields })));
    await write("continue without start", { data: "x", bracketedPaste: "continue" });
    await write("abort without start", { data: "x", bracketedPaste: "abort" });
    await write("start without marker", { data: "x", bracketedPaste: "start" });
    await write("paste start", { data: "\u001b[200~", bracketedPaste: "start" });
    await write("start while active", { data: "\u001b[200~", bracketedPaste: "start" });
    const waiting = other.send("terminal.write", { ...target, data: " " });
    await sleep(500);
    record("another writer waits", other.events(waiting).length);
    await write("paste end without marker", { data: "x", bracketedPaste: "end" });
    await write("paste end", { data: "\u001b[201~", bracketedPaste: "end" });
    await other.until(waiting, (queue) => queue.length > 0, "released writer");
    record("released writer", outcome(other.events(waiting)[0]!));
    await write("plain start", { data: "rem ", plainWrite: "start" });
    await write("plain mixed phase", { data: "x", bracketedPaste: "continue" });
    await write("plain end", { data: "x", plainWrite: "end" });
    await write("plain abort empty", { data: "", plainWrite: "abort" });
    await write("empty write", { data: "" });
    await write("too long", { data: "x".repeat(65_537) });
    await write("query reply", { data: " ", reply: true });
    await write("expected pid", {
      data: " ",
      expectedPid: snapshotOf(socket.events(attach)).pid,
    });
    await socket.call("terminal.write", { ...target, data: "\u0003" });
    await sleep(500);

    // Only what came after the viewer's cursor.
    await typeLine("echo OCEAN_^THREE\r", "OCEAN_THREE");
    await sleep(700);
    const cursor = other.send("terminal.observe", target);
    await other.until(cursor, has("snapshot"), "cursor");
    const seen = snapshotOf(other.events(cursor));
    await typeLine("echo OCEAN_^FOUR\r", "OCEAN_FOUR");
    await sleep(700);
    const after = async (name: string, fields: Json) => {
      const id = other.send("terminal.observe", { ...target, ...fields });
      await other.until(id, has("snapshot"), name);
      const found = snapshotOf(other.events(id));
      record(name, normalise({ incremental: found.incremental, history: found.history }));
      return found;
    };
    await after("incremental", {
      afterSequence: seen.sequence,
      sessionGeneration: seen.sessionGeneration,
    });
    await after("stale generation", {
      afterSequence: seen.sequence,
      sessionGeneration: "another",
    });
    const bounded = await after("bounded history", { maxHistoryBytes: 40 });
    record("bounded size", Buffer.byteLength(String(bounded.history)) <= 40);

    // Two viewers share the smaller grid.
    const grids = (queue: Json[]) =>
      queue
        .filter((event) => event.type === "activity" && event.cols !== undefined)
        .map((event) => `${String(event.cols)}x${String(event.rows)}`);
    const narrow = await connect(server);
    const narrowAttach = narrow.send("terminal.attach", { ...launch, cols: 60, rows: 20 });
    await narrow.until(narrowAttach, has("snapshot"), "narrow");
    await socket.until(attach, (queue) => grids(queue).includes("60x20"), "shrunk");
    await other.call("terminal.resize", { ...target, cols: 200, rows: 50 });
    await socket.call("terminal.resize", { ...target, cols: 120, rows: 40 });
    await sleep(500);
    narrow.close();
    await socket.until(attach, (queue) => grids(queue).includes("120x40"), "restored");
    record("grid changes", grids(socket.events(attach)));

    // A running command names the terminal while it runs.
    const metadata = other.send("subscribeTerminalMetadata", {});
    await other.until(metadata, has("snapshot"), "metadata");
    await socket.call("terminal.write", { ...target, data: "ping -n 5 127.0.0.1 >nul\r" });
    const states = (queue: Json[]) =>
      queue
        .filter((event) => event.type === "upsert")
        .map((event) => event.terminal as Json)
        .map((terminal) => `${String(terminal.hasRunningSubprocess)}:${String(terminal.label)}`)
        .filter((state, index, all) => state !== all[index - 1]);
    await other.until(
      metadata,
      (queue) => states(queue).join().includes("true:PING,false:Terminal 1"),
      "activity",
    );
    record("activity", states(other.events(metadata)));

    // More output than one acknowledgement window holds.
    await socket.call("terminal.write", {
      ...target,
      data: "for /L %i in (1,1,4000) do @echo line %i of many, padded to fill the window\r",
    });
    await socket.until(attach, printed("line 4000 of many"), "heavy output");
    await typeLine("echo OCEAN_^DONE\r", "OCEAN_DONE");
    record("heavy output", "delivered");

    // A changed launch context restarts the shell with empty history.
    const restarted = socket.send("terminal.attach", launch);
    await socket.until(restarted, has("snapshot"), "second stream");
    const changed = { ...launch, env: { ...env, OCEAN_COMPARE: "1" } };
    const reopened = await other.call("terminal.open", changed);
    record("restart on new environment", outcome(reopened));
    await socket.until(
      restarted,
      (queue) => queue.filter((event) => event.type === "snapshot").length === 2,
      "restart event",
    );
    record(
      "attach sees the restart",
      normalise(socket.events(restarted).filter((event) => event.type === "snapshot")[1]),
    );
    await sleep(1_000);

    // An exited shell stays exited until a viewer asks for a new one.
    await socket.call("terminal.write", { ...target, data: "exit 0\r" });
    await socket.until(restarted, has("exited"), "exited");
    const peek = async (name: string, fields: Json) => {
      const id = other.send("terminal.attach", { ...changed, ...fields });
      await other.until(id, has("snapshot"), name);
      const found = snapshotOf(other.events(id));
      record(name, { status: found.status, exitCode: found.exitCode });
    };
    await peek("attach to exited", {});
    await peek("attach restarting", { restartIfNotRunning: true });

    // Closing a thread closes all of its terminals.
    await socket.call("terminal.open", { ...changed, terminalId: "term-2" });
    const list = other.send("subscribeTerminalMetadata", {});
    await other.until(list, has("snapshot"), "list");
    record(
      "listed",
      (other.events(list)[0]!.terminals as Json[])
        .filter((terminal) => terminal.threadId === target.threadId)
        .map((terminal) => String(terminal.terminalId))
        .toSorted(),
    );
    record(
      "close thread",
      outcome(
        await socket.call("terminal.close", {
          threadId: target.threadId,
          deleteHistory: true,
        }),
      ),
    );
    await other.until(
      list,
      (queue) => queue.filter((event) => event.type === "remove").length === 2,
      "removals",
    );
    const resumed = other.send("terminal.attach", { ...changed, resume: true });
    await other.until(resumed, has("closed"), "resume after close");
    record("resume after close", transcript(other.events(resumed)).slice(0, 1));
    record(
      "unknown provider instance",
      outcome(
        await socket.call("terminal.open", { ...launch, providerInstanceId: "nobody-has-this" }),
      ),
    );
    for (const [name, fields] of [
      ["long id", { terminalId: "x".repeat(129) }],
      ["bad environment name", { env: { "1BAD": "x" } }],
      ["long environment value", { env: { ...env, LONG: "x".repeat(8_193) } }],
      ["blank folder", { cwd: " " }],
    ] as const) {
      const reply = await socket.call("terminal.open", { ...launch, ...fields });
      record(
        name,
        (reply.exit as { cause?: Array<{ _tag: string }> }).cause?.[0]?._tag ?? "Success",
      );
    }
    socket.close();
    other.close();
  } catch (error) {
    record("stopped", String(error).slice(0, 2_000));
  } finally {
    await server.stop();
  }
  return steps;
}

const node = [...(await scenario("node", 4911)), ...(await further("node", 4951))];
const rust = [...(await scenario("rust", 4912)), ...(await further("rust", 4952))];
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const [name, expected] = node[index] ?? ["missing", null];
  const actual = rust[index]?.[1] ?? null;
  if (JSON.stringify(expected) === JSON.stringify(actual)) {
    console.log(
      args.includes("--show") ? `PASS ${name} ${JSON.stringify(actual)}` : `PASS ${name}`,
    );
  } else {
    failed++;
    console.log(
      `FAIL ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}
console.log(`\nTerminal socket comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
