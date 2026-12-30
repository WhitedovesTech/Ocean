#!/usr/bin/env node
// The thread calls of Ocean's MCP server, send, wait and interrupt, asked the
// same things on the Node server and the Rust server by stand-in agents.
//
//   node scripts/rust-compare/compare-mcp-calls-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-calls");
const { run, args, sleep } = workspace;

type Session = Awaited<ReturnType<Agent["open"]>>;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held", "steered", "stopped", "archived", "closing", "finishing"],
    held: ["held", "steered", "stopped", "closing"],
    late: ["finishing"],
  });
  const scrub = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null)
        // Each server numbers its own ids for what it makes.
        .replace(/(mcp:)[0-9a-f-]{36}/g, "$1<id>")
        .replace(/(mcp%3A)[0-9a-f-]{36}/g, "$1<id>")
        .replace(/(mcp:)[^:"\\]+(:thread-)/g, "$1<credential>$2")
        .replace(/(mcp%3A)[^%"\\]+(%3Athread-)/g, "$1<credential>$2")
        .replace(/(thread-(?:send|stop|interrupt):)[0-9a-f-]{36}/g, "$1<key>")
        .replace(/(ocean-thread:\/\/v2\/)[^/]+\//g, "$1<environment>/")
        // Rust reaches no linked environment, so it gives no hint about them.
        .replace(
          /\s*Thread ids belong to one environment: for a thread on a linked one, find it with `ocean_environment_links` and pass its `environmentId` to a tool that takes one\./g,
          "",
        )
        // How many events each server has stored is not an answer.
        .replace(/(\\*"sequence\\*":)\d+/g, "$10"),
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
    const send = (name: string, input: object, session?: Session) =>
      call(`send ${name}`, "ocean_thread_send", input, session);
    const wait = (name: string, input: object, session?: Session) =>
      call(`wait ${name}`, "ocean_thread_wait", input, session);
    const interrupt = (name: string, input: object, session?: Session) =>
      call(`interrupt ${name}`, "ocean_thread_interrupt", input, session);
    const read = (name: string, threadId: string) =>
      call(`read ${name}`, "ocean_thread_read", { threadId, view: "activity" });
    const there = "00000000-0000-4000-8000-000000000000";

    await agent.call("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "archive",
      threadId: "archived",
      createdBy: "user",
      creationSource: "web",
    });
    await sleep(500);

    // An agent closing its own thread is mid-turn: nothing happens until it ends.
    const closing = await agent.open(agent.tokenOf("closing"));
    const finishing = await agent.open(agent.tokenOf("finishing"));
    const organize = (name: string, action: string, session: Session) =>
      call(`organize ${name}`, "ocean_thread_organize", { action }, session);
    await organize("archive its own thread", "archive", finishing);
    await organize("archive it once more", "archive", finishing);
    await organize("archive a turn that will be stopped", "archive", closing);
    await sleep(1_000);
    await read("the closing thread mid-turn", "closing");
    await call("stop the turn", "ocean_thread_interrupt", { threadId: "closing" });
    // Read well before the unconfirmed Stop is settled for the program.
    await sleep(1_500);
    await read("the thread after its stopped turn", "closing");
    await sleep(9_000);
    await read("the thread after its finished turn", "finishing");
    await call("the archived ones", "ocean_thread_list", { archived: true });

    await send("with no turn under way", { threadId: "steered", message: "x" }, idle);
    await send("to an unknown thread", { threadId: "nope", message: "x" });
    await send("to an archived thread", { threadId: "archived", message: "x" });
    await send("on another machine", { threadId: "main", message: "x", environmentId: there });
    await send("a steer to an idle thread", { threadId: "main", message: "x", mode: "steer" });
    const sent = { threadId: "main", message: "go on", clientRequestId: "a key" };
    await send("to a finished thread", sent);
    await wait("for it", { threadId: "main" });
    await agent.settled("main");
    await send("again with the key", sent);
    await send("another message with the key", { ...sent, message: "other" });
    await read("the finished thread", "main");

    await send("queued behind a turn", { threadId: "steered", message: "later", mode: "queue" });
    await send("into a turn", { threadId: "steered", message: "now", mode: "steer" });
    await sleep(1_000);
    await send("by itself into a turn", { threadId: "steered", message: "also" });
    await sleep(3_000);
    await read("the steered thread", "steered");

    await wait("a zero timeout", { threadId: "main", timeoutMs: 0 });
    await wait("too long", { threadId: "main", timeoutMs: 50_000 });
    await wait("an unknown run", { threadId: "main", runId: "nope" });
    await wait("an unknown thread", { threadId: "nope" });
    await wait("a turn still running", { threadId: "stopped", timeoutMs: 700 });
    await wait("a finished thread", { threadId: "main", timeoutMs: 700 }, idle);
    await wait("its delegated work", {
      threadId: "main",
      untilDelegatedWorkSettled: true,
      timeoutMs: 700,
    });
    const empty = await call("launch an idle thread", "ocean_thread_launch", { title: "Empty" });
    await wait("a thread with no run", { threadId: String(empty.threadId) });
    await interrupt("a thread with no run", { threadId: String(empty.threadId) });

    await interrupt("a finished thread", { threadId: "main" });
    await interrupt("an unknown run", { threadId: "stopped", runId: "nope" });
    await interrupt("with no turn under way", { threadId: "stopped" }, idle);
    await interrupt("a running turn", { threadId: "stopped", reason: "enough" });
    await sleep(1_500);
    await interrupt("it again", { threadId: "stopped" });
    await read("the interrupted thread", "stopped");
    await interrupt("by stopping", { threadId: "steered", stop: true, clientRequestId: "s" });
    await sleep(1_500);
    await interrupt("by stopping again", { threadId: "steered", stop: true, clientRequestId: "s" });
    await read("the stopped thread", "steered");

    const told = await call("launch to be told", "ocean_thread_launch", {
      title: "Told",
      message: "go",
      notifyOnCompletion: true,
    });
    await wait("the launched thread", { threadId: String(told.threadId) });
    await sleep(2_000);
    await call("the notice", "ocean_thread_read", { threadId: "held", view: "activity" });
    await call("the queue", "ocean_queue", { action: "list", threadId: "held" });
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
if (args.includes("--node-only")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 1500));
  process.exit(0);
}
const rust = await ask("rust");
if (args.includes("--show-node")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 900));
}
const failed = compareSteps("MCP calls", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
