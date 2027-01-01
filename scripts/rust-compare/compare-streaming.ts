// Runs Node's streaming filter, usage checkpoints and event routing and the
// Rust ones over the same made-up steps, and compares what every step gives.
//
// Usage: node scripts/rust-compare/compare-streaming.ts --probe <stream_probe> [--cases n]
// oxlint-disable effecttsgo/global-console, effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import { makeAssistantStreamingFilter } from "../../apps/server/src/orchestration-v2/assistantStreaming.ts";
import {
  makeProviderEventRoutingState,
  routeProviderEvent,
} from "../../apps/server/src/orchestration-v2/RunExecutionService.ts";
import { makeTurnUsageCheckpoints } from "../../apps/server/src/orchestration-v2/turnUsageCheckpoints.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const probe = getFlag("--probe");
if (probe === undefined || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}
const count = Number(getFlag("--cases") ?? 4000);

let seed = 0x2545f491;
const random = (limit: number) => {
  seed ^= seed << 13;
  seed ^= seed >>> 17;
  seed ^= seed << 5;
  return (seed >>> 0) % limit;
};
const pick = <T>(values: ReadonlyArray<T>) => values[random(values.length)]!;

/** Pieces of Markdown that move the boundary rules. */
const PIECES = [
  "word ",
  "more words. ",
  "\n",
  "\n\n",
  "\r\n",
  "\r",
  "- item",
  "* item ",
  "1. item",
  "12) item",
  "1234567890. no",
  "  - nested",
  "```",
  "```ts",
  "~~~",
  "````",
  "```a`b",
  "- ```",
  "1. - ~~~",
  "-     ```",
  "# Heading",
  "###### Six",
  "####### Seven",
  "**Title**",
  "**Title**:",
  "**a** b **c**",
  "****",
  "   ",
  "\t",
  "  ",
  " ",
  "-",
  "é — 漢",
  "   ```",
  "      ```",
];

type Step = Record<string, unknown>;

function streamingCase(): { kind: string; mode: string; steps: Step[] } {
  const mode = pick(["paragraph", "paragraph", "paragraph", "token", "turn"]);
  const messages = new Map<string, { text: string; reasoning: boolean }>();
  const steps: Step[] = [];
  let now = 1000;
  const length = 5 + random(40);
  for (let index = 0; index < length; index++) {
    now += pick([0, 50, 120, 399, 400, 401, 700, 800, 801, 2000]);
    if (random(8) === 0) {
      steps.push({ now, take: true });
      continue;
    }
    const id = pick(["a", "a", "a", "b"]);
    const message = messages.get(id) ?? { text: "", reasoning: id === "b" && random(2) === 0 };
    messages.set(id, message);
    for (let piece = 0; piece <= random(4); piece++) message.text += pick(PIECES);
    // A provider can rewrite or shorten what it sent.
    if (random(25) === 0) message.text = message.text.slice(random(message.text.length + 1));
    const streaming = random(20) !== 0;
    const kind = random(6);
    const event =
      kind === 0
        ? { type: "node.updated", node: { kind: "assistant_message", status: "running", id } }
        : message.reasoning || kind === 1
          ? {
              type: "turn_item.updated",
              turnItem: {
                id,
                type: message.reasoning ? "reasoning" : "assistant_message",
                text: message.text,
                streaming,
              },
            }
          : {
              type: "message.updated",
              message: { id, role: "assistant", text: message.text, streaming },
            };
    steps.push({ now, event });
  }
  return { kind: "streaming", mode, steps };
}

function usageCase(): { kind: string; steps: Step[] } {
  const steps: Step[] = [];
  let now = 1000;
  let used = 0;
  let status = "running";
  let turn = "t1";
  let extra = 0;
  for (let index = 0; index < 5 + random(30); index++) {
    now += pick([0, 100, 5000, 9999, 10_000, 10_001]);
    const action = random(10);
    if (action === 0) {
      steps.push({ now, take: true });
      continue;
    }
    if (action === 1) {
      steps.push({ now, finish: true });
      continue;
    }
    if (random(6) === 0) extra += 1;
    if (random(8) === 0) turn = turn === "t1" ? "t2" : "t1";
    status = random(8) === 0 ? "completed" : "running";
    used += random(50);
    const providerTurn = {
      id: turn,
      status,
      extra,
      ...(random(8) === 0 ? {} : { tokenUsage: { usedTokens: used } }),
    };
    steps.push({
      now,
      event: { type: "provider_turn.updated", providerTurn },
      immediate: random(10) === 0,
    });
  }
  return { kind: "usage", steps };
}

/** A few ids of each kind, so events often meet what the run owns. */
const THREADS = ["thread", "child-1", "child-2", "other"];
const RUNS = ["run", "run", "run-old", "run-new", null];
const ATTEMPTS = ["attempt", "attempt-old"];
const PROVIDER_THREADS = ["pt", "pt-child", "pt-other"];
const TURNS = ["turn", "turn-child", "turn-other"];
const ITEMS = ["item-1", "item-2", "item-3"];
const STATUSES = ["pending", "running", "waiting", "completed", "failed", "interrupted"];
const ITEM_TYPES = [
  "command_execution",
  "dynamic_tool",
  "subagent",
  "todo_list",
  "proposed_plan",
  "assistant_message",
];

function routeEvent(): Record<string, unknown> {
  const thread = pick(THREADS);
  const maybe = <T>(values: ReadonlyArray<T>) => (random(3) === 0 ? null : pick(values));
  const optional = (key: string, value: unknown) => (value === null ? {} : { [key]: value });
  switch (random(12)) {
    case 0:
      return {
        type: "app_thread.created",
        appThread: {
          id: pick(THREADS),
          lineage: {
            relationshipToParent: pick(["subagent", "subagent", "fork"]),
            parentThreadId: maybe(THREADS),
          },
        },
      };
    case 1:
      return {
        type: "provider_thread.updated",
        providerThread: { id: pick(PROVIDER_THREADS), appThreadId: maybe(THREADS) },
      };
    case 2:
      return {
        type: "provider_turn.updated",
        ...optional("threadId", maybe(THREADS)),
        providerTurn: {
          id: pick(TURNS),
          providerThreadId: pick(PROVIDER_THREADS),
          runAttemptId: maybe(ATTEMPTS),
        },
      };
    case 3:
      return {
        type: "node.updated",
        node: {
          threadId: thread,
          runId: pick(RUNS),
          kind: pick(["todo_list", "plan", "tool_call", "subagent"]),
          providerThreadId: maybe(PROVIDER_THREADS),
        },
      };
    case 4:
    case 5:
      return {
        type: "subagent.updated",
        subagent: {
          id: pick(ITEMS),
          threadId: thread,
          runId: pick(RUNS),
          childThreadId: maybe(THREADS),
          providerThreadId: maybe(PROVIDER_THREADS),
          origin: pick(["provider_native", "provider_native", "app_owned"]),
          status: pick(STATUSES),
          ...(random(4) === 0
            ? { workflow: { agents: [{ childThreadId: pick(THREADS) }, {}] } }
            : {}),
        },
      };
    case 6:
      return { type: "message.updated", message: { threadId: thread, runId: pick(RUNS) } };
    case 7:
      return {
        type: "turn_item.updated",
        turnItem: {
          id: pick(ITEMS),
          threadId: thread,
          runId: pick(RUNS),
          type: pick(ITEM_TYPES),
          status: pick(STATUSES),
        },
      };
    case 8:
      return { type: "plan.updated", plan: { threadId: thread, runId: pick(RUNS) } };
    case 9:
      return {
        type: "runtime_request.updated",
        ...optional("threadId", maybe(THREADS)),
        runtimeRequest: { providerTurnId: maybe(TURNS) },
      };
    case 10:
      return pick<Record<string, unknown>>([
        { type: "background_work.updated", providerTurnId: pick(TURNS) },
        { type: "steer.updated", runId: pick(RUNS) },
        { type: "thread_model_selection.updated", threadId: thread },
        { type: "provider_session.updated" },
        { type: "command_output.delta" },
      ]);
    default:
      return { type: "turn.terminal", providerTurnId: pick(TURNS) };
  }
}

function routeCase() {
  return {
    kind: "route",
    identity: {
      threadId: "thread",
      runId: "run",
      attemptId: "attempt",
      providerThreadId: "pt",
    },
    providerTurnId: random(3) === 0 ? "turn" : null,
    relatedThreads: random(4) === 0 ? ["child-1"] : [],
    relatedProviderThreads: random(4) === 0 ? ["pt-child"] : [],
    inherited: random(3) === 0 ? [{ id: "item-1", runId: "run-old" }] : [],
    steps: Array.from({ length: 5 + random(40) }, () => ({ event: routeEvent() })),
  };
}

type Case = { kind: string; mode?: string; steps: Step[] } & Record<string, unknown>;

function runNode(testCase: Case) {
  if (testCase.kind === "route") {
    let state = makeProviderEventRoutingState({
      identity: testCase["identity"] as never,
      providerTurnId: testCase["providerTurnId"] as never,
      relatedThreadIds: testCase["relatedThreads"] as never,
      relatedProviderThreadIds: testCase["relatedProviderThreads"] as never,
      inheritedBackgroundTurnItems: testCase["inherited"] as never,
    });
    return testCase.steps.map((step) => {
      const [accepted, next] = routeProviderEvent(
        step["event"] as never,
        testCase["identity"] as never,
        state,
      );
      state = next;
      return accepted;
    });
  }
  if (testCase.kind === "usage") {
    const usage = makeTurnUsageCheckpoints();
    return testCase.steps.map((step) => {
      const now = step["now"] as number;
      const result = step["take"]
        ? { flush: usage.takeDue(now) ?? null }
        : step["finish"]
          ? { flush: usage.finish() ?? null }
          : (() => {
              const { flush, hold } = usage.offer(
                step["event"] as never,
                now,
                step["immediate"] as boolean,
              );
              return { flush: flush ?? null, hold };
            })();
      const due = usage.dueAt();
      return { result, due: due === Infinity ? null : due };
    });
  }
  const filter = makeAssistantStreamingFilter(testCase.mode as never);
  return testCase.steps.map((step) => {
    const now = step["now"] as number;
    const result = step["take"]
      ? filter.takeIdleFlushes(now)
      : filter.filter(step["event"] as never, now);
    return { result, due: filter.nextIdleFlushAt() };
  });
}

const cases: Case[] = Array.from({ length: count }, (_, index) =>
  index % 5 === 4 ? usageCase() : index % 5 === 3 ? routeCase() : streamingCase(),
);
const directory = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "stream-compare-"));
const file = NodePath.join(directory, "cases.json");
NodeFS.writeFileSync(file, JSON.stringify(cases));
const output = JSON.parse(
  NodeChildProcess.execFileSync(probe, [file], { encoding: "utf8", maxBuffer: 512 * 1024 * 1024 }),
) as unknown[];
let failures = 0;
let steps = 0;
// What the streams reached, so a pass is known to mean something.
let partial = 0;
let idle = 0;
let held = 0;
let routed = 0;
let refused = 0;
for (const [index, testCase] of cases.entries()) {
  const expected = JSON.parse(JSON.stringify(runNode(testCase))) as unknown;
  steps += testCase.steps.length;
  if (testCase.kind === "route") {
    const taken = (expected as boolean[]).filter(Boolean).length;
    routed += taken;
    refused += testCase.steps.length - taken;
  }
  for (const [position, outcome] of (expected as Array<{ result: unknown }>).entries()) {
    const step = testCase.steps[position]!;
    const event = step["event"] as Record<string, { text?: string }> | undefined;
    const sent = (event?.["message"] ?? event?.["turnItem"])?.text;
    const result = outcome.result as Record<string, { text?: string }> | null;
    const shown = (result?.["message"] ?? result?.["turnItem"])?.text;
    if (sent !== undefined && shown !== undefined && shown.length < sent.length) partial += 1;
    if (testCase.kind === "streaming" && Array.isArray(outcome.result)) {
      idle += outcome.result.length;
    }
    if ((outcome.result as { hold?: boolean } | null)?.hold === true) held += 1;
  }
  try {
    NodeAssert.deepStrictEqual(output[index], expected);
  } catch {
    failures += 1;
    if (failures <= 2) {
      console.log(`DIFFER case ${index}: ${JSON.stringify(testCase).slice(0, 1500)}`);
      console.log(`  node ${JSON.stringify(expected).slice(0, 800)}`);
      console.log(`  rust ${JSON.stringify(output[index]).slice(0, 800)}`);
    }
  }
}
console.log(
  `${cases.length - failures}/${cases.length} streams exact, ${steps} steps (${partial} partial deliveries, ${idle} idle flushes, ${held} held usage snapshots, ${routed} events routed in and ${refused} out)`,
);
NodeFS.rmSync(directory, { recursive: true, force: true });
if (failures > 0) process.exitCode = 1;
