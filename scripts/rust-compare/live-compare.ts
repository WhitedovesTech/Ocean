// Runs the Rust live adapter against the fake provider with Node's adapter
// calls, and compares everything: the events, the records the calls returned,
// and what the fake saw (arguments, environment and every line sent to it).
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

interface HostCall {
  readonly method: string;
  readonly input: unknown;
  readonly result?: unknown;
  readonly failed?: boolean;
  readonly streamFailed?: boolean;
}

interface Comparison {
  readonly probe: string;
  readonly driver: string;
  /** Holds Node's recording and log; Rust's go beside them. */
  readonly dir: string;
  readonly host: ReadonlyArray<HostCall>;
  readonly extra: ReadonlyArray<HostCall>;
  readonly events: ReadonlyArray<unknown>;
  /**
   * Claude: Node's own replay of the recording. Its events are the canonical
   * order (Node's real adapter races permission requests against messages), and
   * Rust takes its ids and recording from it.
   */
  readonly replay?:
    | {
        readonly host: ReadonlyArray<HostCall>;
        readonly events: ReadonlyArray<unknown>;
        readonly script: string;
      }
    | undefined;
  readonly withoutStartupSteps?: boolean;
  /** For a paced recording: told how many chunks were held to a deadline. */
  readonly timed?: ((chunks: number) => void) | undefined;
  /** For Node's values, whose clock times are near its capture. */
  readonly normalize: (value: unknown) => unknown;
  /** For Rust's, whose clock times are near this run. */
  readonly normalizeNow: (value: unknown) => unknown;
  readonly firstDiff: (path: string, expected: unknown, actual: unknown) => string | null;
}

type Line = Record<string, any>;

const readLog = (path: string): Array<Line> =>
  NodeFS.existsSync(path)
    ? NodeFS.readFileSync(path, "utf8")
        .split("\n")
        .filter((line) => line.length > 0)
        .map((line) => JSON.parse(line) as Line)
    : [];

// Node's copy of the native thread has only the fields its schema knows; Rust
// passes the thread on as Codex sent it. Nothing reads it.
function withoutProviderPayload(result: unknown): unknown {
  if (result === null || typeof result !== "object") return result;
  const { providerPayload: _, ...rest } = result as Record<string, unknown>;
  return rest;
}

/** The SDK's request ids are random; number them in the order they appear. */
function numberRequestIds(frames: Array<any>): Array<any> {
  const ids = new Map<string, string>();
  return frames.map((frame) => {
    if (frame?.type !== "control_request") return frame;
    const id = String(frame.request_id);
    if (!ids.has(id)) ids.set(id, `request-${ids.size + 1}`);
    return { ...frame, request_id: ids.get(id) };
  });
}

// A subagent's model is looked up beside the turn, so where the lookup lands
// among the other messages is not fixed. The lookups are compared as their own
// list, and request numbers are left out of a run that has any.
const isLookup = (frame: any) =>
  (frame?.method === "thread/read" && frame.params?.includeTurns === false) ||
  (frame?.method === "thread/resume" &&
    frame.params?.excludeTurns === true &&
    frame.params?.config === undefined);

function apartFromLookups(node: Array<any>, rust: Array<any>): [unknown, unknown] {
  const subagents = (frames: Array<any>) =>
    new Set(
      frames
        .filter((frame) => frame?.method === "thread/resume" && isLookup(frame))
        .map((frame) => frame.params.threadId),
    );
  const ids = subagents(node);
  if (ids.size === 0) return [node, rust];
  const split = (frames: Array<any>) => {
    const without = frames.map((frame) => {
      if (frame?.method === undefined) return frame;
      const { id: _, ...rest } = frame;
      return rest;
    });
    const lookup = (frame: any) => isLookup(frame) && ids.has(frame.params.threadId);
    return { main: without.filter((f) => !lookup(f)), lookups: without.filter(lookup) };
  };
  return [split(node), split(rust)];
}

const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
// Each run makes its own temporary workspace and state folder.
const TEMP_FOLDER = /(ocean-orchestrat(?:or|ion)-v2(?:-replay)?-[a-z0-9_]+)-[A-Za-z0-9]{6}/g;

/** Replaces what differs from run to run, numbering ids as they appear. */
function stable(value: unknown, ids: Map<string, string>): unknown {
  if (typeof value === "string") {
    if (value.startsWith("{")) {
      try {
        return stable(JSON.parse(value), ids);
      } catch {
        // Not JSON after all.
      }
    }
    return value.replace(TEMP_FOLDER, "$1").replace(UUID, (id) => {
      if (!ids.has(id)) ids.set(id, `<id-${ids.size + 1}>`);
      return ids.get(id)!;
    });
  }
  if (Array.isArray(value)) return value.map((item) => stable(item, ids));
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.keys(value)
      .sort()
      .map((key) => [key, stable((value as Record<string, unknown>)[key], ids)]),
  );
}

/**
 * Node's host calls, with the live setup and the moments held frames were
 * let go taken from the run of Node's real adapter.
 */
function replayCalls(
  replay: ReadonlyArray<HostCall>,
  live: ReadonlyArray<HostCall>,
): Array<HostCall> {
  const calls: Array<HostCall> = live.filter((call) => call.method === "liveSetup");
  const releases = new Map<number, Array<HostCall>>();
  let made = 0;
  for (const call of live) {
    if (call.method === "gateReleased") {
      releases.set(made, [...(releases.get(made) ?? []), call]);
    } else if (call.method !== "liveSetup") {
      made++;
    }
  }
  let index = 0;
  for (const call of replay) {
    // The labels list is about the recording, not a call the host made.
    if (call.method !== "gatedLabels") calls.push(...(releases.get(index++) ?? []));
    calls.push(call);
  }
  calls.push(...(releases.get(index) ?? []));
  return calls;
}

/** How each process was started and what it was sent. */
function view(log: Array<Line>) {
  const starts = log
    .filter((line) => line.start !== undefined)
    .map(({ start }) => ({
      args: start.args,
      cwd: start.cwd,
      env: Object.fromEntries(
        Object.entries(start.env as Record<string, string>).filter(
          ([name]) => !name.startsWith("OCEAN_FAKE_"),
        ),
      ),
    }));
  const sent = numberRequestIds(
    log
      .filter((line) => line.in !== undefined)
      .map((line) => {
        try {
          return JSON.parse(line.in);
        } catch {
          return line.in;
        }
      }),
  );
  return { starts, sent, mismatches: log.filter((line) => line.mismatch !== undefined) };
}

/** How long Node's coalescer holds streamed text, and the slack a loaded machine gets. */
const FLUSH_MS = 50;
const PLAN_FLUSH_MS = 400;
const LATE_SLACK_MS = 150;
/** A gap after a chunk this long means the recording paused there. */
const PAUSE_MS = 200;

const CODEX_STREAMS = [
  "item/agentMessage/delta",
  "item/reasoning/summaryTextDelta",
  "item/reasoning/textDelta",
  "item/plan/delta",
];

/** Frames that add to or complete a text, after which its running state no longer matters. */
const ENDS_TEXT = /delta|content_block_stop|^assistant$|^result$|completed/i;

/** Whether the recording paused after a chunk, before anything could complete its text. */
function pausedAfter(sent: ReadonlyArray<Line>, index: number): boolean {
  for (let next = index + 1; next < sent.length; next += 1) {
    if (sent[next]!.at - sent[next - 1]!.at >= PAUSE_MS) return true;
    const frame = sent[next]!.emitted;
    if (ENDS_TEXT.test(frame.method ?? frame.event?.type ?? frame.type ?? "")) return false;
  }
  return false;
}

/**
 * Streamed text that was not on screen in time. A replay has no time pass, so
 * equal events alone would not show text held until its item completes.
 */
function lateText(
  log: ReadonlyArray<Line>,
  nodeEvents: ReadonlyArray<any>,
  events: ReadonlyArray<any>,
  times: ReadonlyArray<number>,
): { readonly problems: Array<string>; readonly checked: number } {
  const sent = log.filter((line) => line.emitted !== undefined);
  // Deadlines hold where Node shows text while it streams; a buffered wake, say, it does not.
  const streamedByNode = new Set(
    nodeEvents
      .filter((event) => event.turnItem?.streaming === true)
      .map((event) => event.turnItem.text ?? event.turnItem.markdown),
  );
  const texts = new Map<string, string>();
  const problems: Array<string> = [];
  let checked = 0;
  let message = "";
  sent.forEach((line, index) => {
    const frame = line.emitted;
    let key: string | undefined;
    let delta = "";
    let plan = false;
    if (CODEX_STREAMS.includes(frame.method)) {
      const params = frame.params;
      key = [
        params.turnId,
        params.itemId,
        frame.method,
        params.summaryIndex ?? params.contentIndex,
      ].join(" ");
      delta = params.delta;
      plan = frame.method === "item/plan/delta";
    } else if (frame.type === "stream_event" && !frame.parent_tool_use_id) {
      const event = frame.event;
      if (event.type === "message_start") message = event.message.id;
      const block = `${message} ${event.index}`;
      if (event.type === "content_block_start") {
        texts.set(block, event.content_block.text ?? event.content_block.thinking ?? "");
      }
      if (event.type === "content_block_delta") {
        const text = event.delta.text ?? event.delta.thinking;
        if (typeof text === "string") {
          key = block;
          delta = text;
        }
      }
    }
    if (key === undefined) return;
    const text = (texts.get(key) ?? "") + delta;
    texts.set(key, text);
    if (delta.trim() === "" || !pausedAfter(sent, index) || !streamedByNode.has(text)) return;
    checked += 1;
    const shown = events.findIndex(
      (event) => (event.turnItem?.text ?? event.turnItem?.markdown) === text,
    );
    const limit = (plan ? PLAN_FLUSH_MS : FLUSH_MS) + LATE_SLACK_MS;
    const tail = JSON.stringify(text.slice(-40));
    if (shown < 0) problems.push(`late: never shown, …${tail}`);
    else if (times[shown]! - line.at > limit) {
      problems.push(`late: shown after ${times[shown]! - line.at} ms (limit ${limit}), …${tail}`);
    }
  });
  return { problems: problems.slice(0, 4), checked };
}

/** Rust's failures that Node did not have, and Node's that Rust did not. */
function unexpectedErrors(
  errors: ReadonlyArray<string>,
  host: ReadonlyArray<HostCall>,
): Array<string> {
  // The probe numbers calls as the capture lists them.
  const calls = host.filter((call) => call.method !== "liveSetup" && call.method !== "gatedLabels");
  const streamFailed = calls.some((call) => call.streamFailed === true);
  const failed = calls.filter((call) => call.failed === true);
  const problems = errors
    .filter((error) => {
      if (error.startsWith("session failed: ")) return !streamFailed;
      return !failed.some(
        (call) =>
          error.startsWith(`${call.method}: `) ||
          error.startsWith(`call ${calls.indexOf(call)} ${call.method}: `),
      );
    })
    .map((error) => `error: ${error}`);
  for (const call of failed) {
    if (!errors.some((error) => error.startsWith(`${call.method}: `))) {
      problems.push(`error: ${call.method} failed in Node and not in Rust`);
    }
  }
  return problems;
}

/** The lines sent, with the lookups put in child order: each keeps its own order. */
function byThread(sent: unknown): unknown {
  const value = sent as { lookups?: ReadonlyArray<any> };
  if (!Array.isArray(value.lookups)) return sent;
  return {
    ...value,
    lookups: value.lookups.toSorted((left, right) =>
      String(left?.params?.threadId).localeCompare(String(right?.params?.threadId)),
    ),
  };
}

export function compareLive(input: Comparison): Array<string> {
  const setup = input.host.find((call) => call.method === "liveSetup");
  if (setup === undefined) return ["the Node capture has no live setup; capture with --fake"];
  const hostPath = NodePath.join(input.dir, "host.json");
  const log = NodePath.join(input.dir, "rust.log.ndjson");
  const state = NodePath.join(input.dir, "rust.state");
  NodeFS.rmSync(log, { force: true });
  NodeFS.rmSync(state, { force: true });
  for (const file of NodeFS.readdirSync(input.dir)) {
    if (file.startsWith("rust.state.release.")) NodeFS.rmSync(NodePath.join(input.dir, file));
  }
  let host = input.host;
  if (input.replay !== undefined) {
    // The setup names the live run's recording; Rust plays the replay's.
    const script = NodePath.join(input.dir, "replay.ndjson");
    NodeFS.writeFileSync(script, input.replay.script);
    host = replayCalls(input.replay.host, input.host).map((call) =>
      call.method === "liveSetup"
        ? {
            ...call,
            input: {
              ...(call.input as Record<string, unknown>),
              instanceEnvironment: (
                call.input as { instanceEnvironment: Array<{ name: string; value: string }> }
              ).instanceEnvironment.map((entry) =>
                entry.name === "OCEAN_FAKE_SCRIPT" ? { ...entry, value: script } : entry,
              ),
            },
          }
        : call,
    );
  }
  NodeFS.writeFileSync(hostPath, JSON.stringify([...host, ...input.extra]));
  // Node removes its workspace after a run; the program is started inside it.
  for (const call of host) {
    const cwd = (call.input as { runtimePolicy?: { cwd?: string } })?.runtimePolicy?.cwd;
    if (typeof cwd === "string") NodeFS.mkdirSync(cwd, { recursive: true });
  }
  const output = JSON.parse(
    NodeChildProcess.execFileSync(
      input.probe,
      ["live", input.driver === "codex" ? "codex" : "claude", hostPath, log, state],
      { encoding: "utf8", maxBuffer: 64 * 1024 * 1024, timeout: 180_000 },
    ),
  ) as {
    events: unknown[];
    times: number[];
    errors: string[];
    results: Record<string, unknown>;
  };

  const problems: Array<string> = unexpectedErrors(output.errors, host);
  if (input.timed !== undefined) {
    const late = lateText(
      readLog(log),
      input.replay?.events ?? input.events,
      output.events,
      output.times,
    );
    input.timed(late.checked);
    problems.push(...late.problems);
  }
  // Node's replay has no MCP servers to register, so a comparison against it with an
  // MCP session leaves the startup steps out on both sides.
  const comparable = (list: ReadonlyArray<unknown>) =>
    input.withoutStartupSteps === true
      ? list.filter(
          (event) =>
            (event as { providerSession?: { startupPhase?: string } }).providerSession
              ?.startupPhase === undefined,
        )
      : [...list];
  const expected = input.normalize(comparable(input.replay?.events ?? input.events));
  const shown = input.normalizeNow(comparable(output.events));
  const events = input.firstDiff("events", expected, shown);
  if (events !== null) problems.push(events);

  host
    .filter((call) => call.method !== "liveSetup" && call.method !== "gatedLabels")
    .forEach((call, index) => {
      if (call.result === undefined || call.result === null) return;
      const difference = input.firstDiff(
        `${call.method}.result`,
        input.normalize(withoutProviderPayload(call.result)),
        input.normalizeNow(withoutProviderPayload(output.results[String(index)] ?? null)),
      );
      if (difference !== null) problems.push(difference);
    });

  const node = view(readLog(NodePath.join(input.dir, "node.log.ndjson")));
  const rust = view(readLog(log));
  if (input.replay !== undefined) {
    const nodeIds = new Map<string, string>();
    const rustIds = new Map<string, string>();
    for (const part of ["starts", "sent", "mismatches"] as const) {
      node[part] = stable(node[part], nodeIds) as never;
      rust[part] = stable(rust[part], rustIds) as never;
    }
  }
  const [nodeSent, rustSent] = apartFromLookups(node.sent, rust.sent);
  for (const part of ["starts", "sent", "mismatches"] as const) {
    const difference =
      part === "sent"
        ? input.firstDiff(part, nodeSent, rustSent)
        : input.firstDiff(part, node[part], rust[part]);
    if (difference === null) continue;
    // Node forks one read-then-resume per new child, as Rust does; which
    // child is resumed before the next is read depends on when replies arrive.
    const perChild =
      part === "sent" && input.firstDiff(part, byThread(nodeSent), byThread(rustSent)) === null;
    problems.push(
      perChild
        ? `${difference} (each child's lookups match in order; only the order between children differs, which follows reply timing: Node's code sets no order)`
        : difference,
    );
  }
  return problems.map((problem) => problem.slice(0, 500));
}
