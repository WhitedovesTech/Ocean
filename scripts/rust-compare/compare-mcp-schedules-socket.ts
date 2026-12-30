#!/usr/bin/env node
// The scheduled task tools of Ocean's MCP server, asked the same things on the
// Node server and the Rust server by stand-in agents.
//
//   node scripts/rust-compare/compare-mcp-schedules-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-schedules");
const { run, args, sleep } = workspace;

type Session = Awaited<ReturnType<Agent["open"]>>;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
  });
  const ids = new Map<string, string>();
  const scrub = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null)
        .replace(/scheduled-task:[^"\\]+/g, (id) => {
          if (!ids.has(id)) ids.set(id, `<task ${ids.size + 1}>`);
          return ids.get(id)!;
        })
        // Each server's own thread ids.
        .replace(/thread:project:p1:[0-9a-f-]{36}/g, "<thread>")
        .replace(/thread%3Aproject%3Ap1%3A[0-9a-f-]{36}/g, "<thread>")
        .replace(/(mcp:)[0-9a-f-]{36}/g, "$1<id>")
        .replace(/(ocean-thread:\/\/v2\/)[^/]+\//g, "$1<environment>/")
        .replace(/http:\/\/127\.0\.0\.1:\d+\/[^"\\]*hooks\/[^"\\]+/g, "<webhook>"),
    ) as unknown;
  try {
    const live = await agent.open(agent.tokenOf("held"));
    const idle = await agent.open(agent.tokenOf("main"));
    const call = async (name: string, tool: string, input: object, session: Session = live) => {
      const answer = await session.tool(tool, input as never);
      const body = answer.body as {
        result?: { structuredContent?: unknown; content?: unknown; isError?: boolean };
        error?: unknown;
      };
      const result = body.result;
      steps.push([
        name,
        agent.normalise(
          scrub(
            result === undefined
              ? { status: answer.status, error: body.error }
              : { error: result.isError, value: result.structuredContent ?? result.content },
          ),
        ),
      ]);
      return (result?.structuredContent ?? {}) as Record<string, unknown>;
    };
    const schedule = (name: string, input: object, session?: Session) =>
      call(`schedule ${name}`, "schedule_task", input, session);
    const list = (name: string, input: object = {}, session?: Session) =>
      call(`list ${name}`, "list_scheduled_tasks", input, session);
    const remove = (name: string, input: object, session?: Session) =>
      call(`delete ${name}`, "delete_scheduled_task", input, session);
    const hourly = { type: "interval", everyMs: 3_600_000 };

    await list("none");
    await schedule("with no turn under way", { prompt: "x", schedule: hourly }, idle);
    await schedule("without a prompt", { schedule: hourly });
    await schedule("without a schedule", { prompt: "x" });
    await schedule("too often", { prompt: "x", schedule: { type: "interval", everyMs: 5 } });
    await schedule("in an unknown project", { prompt: "x", schedule: hourly, projectId: "nope" });
    await schedule("once in the past", {
      prompt: "x",
      schedule: { type: "once", runAt: "2020-01-01T00:00:00.000Z" },
    });

    const here = await schedule("on this thread", {
      prompt: "\n  Check the build \nand report",
      schedule: hourly,
      sendMode: "auto",
    });
    const keyed = {
      prompt: "Keyed",
      title: "A title\nsecond line",
      schedule: { type: "fixed_time", timeOfDay: "09:30", weekdays: [1, 3] },
      clientRequestId: "k 1",
      bindToCurrentThread: false,
    };
    const own = await schedule("on its own thread", keyed);
    await schedule("the same key again", { ...keyed, prompt: "Keyed again" });
    const fresh = await schedule("fresh each time", {
      prompt: "Fresh",
      schedule: { type: "once", runAt: "2099-01-01T00:00:00.000Z" },
      freshSession: true,
      enabled: false,
    });
    const hook = await schedule("on a webhook", {
      prompt: "Got {{body}}",
      schedule: { type: "webhook" },
    });

    await list("all");
    await list("with no turn under way", {}, idle);
    await list("one", { scheduledTaskId: here.scheduledTaskId });
    await list("another project", { projectId: "nope" });

    const change = (name: string, task: Record<string, unknown>, input: object) =>
      schedule(`change ${name}`, { scheduledTaskId: task.scheduledTaskId, ...input });
    await change("nothing", here, {});
    await change("the words", here, { title: "Renamed", prompt: "Other", enabled: false });
    await change("unbinding", here, { bindToCurrentThread: false });
    await change("binding", here, { bindToCurrentThread: true });
    await change("unbind and fresh", here, { bindToCurrentThread: false, freshSession: true });
    await change("fresh", own, { freshSession: true });
    await change("not fresh", own, { freshSession: false, sendMode: "queue" });
    await change("the schedule", fresh, { schedule: hourly, enabled: true });
    await schedule("change an unknown task", { scheduledTaskId: "scheduled-task:nope" });

    const now = (name: string, task: unknown, session?: Session) =>
      call(`run ${name}`, "run_scheduled_task_now", { taskId: task }, session);
    await now("an unknown task", "scheduled-task:nope");
    await now("with no turn under way", own.scheduledTaskId, idle);
    await now("on its own thread", own.scheduledTaskId);
    await sleep(3_000);
    await list("after the run", { scheduledTaskId: own.scheduledTaskId });

    await remove("with no turn under way", { scheduledTaskId: hook.scheduledTaskId }, idle);
    await remove("an unknown task", { scheduledTaskId: "scheduled-task:nope" });
    await remove("one", { scheduledTaskId: hook.scheduledTaskId });
    await list("after deleting");

    // A caller narrower than the task.
    await agent.chat("limited", { runtimeMode: "auto" });
    const limited = await agent.open(agent.tokenOf("limited"));
    await call(
      "limited: change",
      "schedule_task",
      { scheduledTaskId: here.scheduledTaskId, title: "x" },
      limited,
    );
    await call("limited: list", "list_scheduled_tasks", {}, limited);
    return steps;
  } finally {
    await agent.close();
  }
}

/** A live chat that may not do everything. */
async function limits(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, { threads: ["base"], held: ["narrow"] });
  try {
    await agent.chat("narrow", { runtimeMode: "auto" });
    const session = await agent.open(agent.tokenOf("narrow"));
    const call = async (name: string, tool: string, input: object) => {
      const answer = await session.tool(tool, input as never);
      const result = (answer.body as { result: Record<string, unknown> }).result;
      steps.push([name, agent.normalise(result.isError === true ? result.content : "answered")]);
    };
    const all = await session.tool("list_scheduled_tasks", {});
    const [task] = (
      all.body as { result: { structuredContent: { tasks: Array<{ scheduledTaskId: string }> } } }
    ).result.structuredContent.tasks;
    const id = task?.scheduledTaskId ?? "none";
    await call("narrow: change a broader task", "schedule_task", {
      scheduledTaskId: id,
      title: "x",
    });
    await call("narrow: delete a broader task", "delete_scheduled_task", { scheduledTaskId: id });
    await call("narrow: run now", "run_scheduled_task_now", { taskId: id });
    await call("narrow: its own", "schedule_task", {
      prompt: "x",
      schedule: { type: "interval", everyMs: 3_600_000 },
    });
    return steps;
  } finally {
    await agent.close();
  }
}

const answers = async (kind: Kind) => [...(await ask(kind)), ...(await limits(kind))];
const node = await answers("node");
if (args.includes("--node-only")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 1500));
  process.exit(0);
}
const rust = await answers("rust");
if (args.includes("--show-node")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 900));
}
// Node names the value inside `schedule` that is wrong; Rust words nested
// argument errors approximately. One that stops differing fails.
const NESTED = "schedule too often";
const message = (steps: typeof node) =>
  steps.find(([name]) => name === NESTED)![1] as { error: { message: string } };
const approximate = message(node).error.message !== message(rust).error.message;
for (const steps of [node, rust]) message(steps).error.message = "<nested argument>";
console.log(
  approximate
    ? `KNOWN DIFFERENCE ${NESTED}: the message for a value nested in an argument`
    : `FAIL ${NESTED}: expected the messages to differ`,
);
const failed =
  (approximate ? 0 : 1) + compareSteps("MCP scheduled tasks", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
