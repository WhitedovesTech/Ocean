#!/usr/bin/env node
// `delegate_task` and `task_status` of Ocean's MCP server, asked the same
// things on the Node server and the Rust server by stand-in agents.
//
//   node scripts/rust-compare/compare-mcp-delegation-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-delegation");
const { run, args, sleep } = workspace;

type Session = Awaited<ReturnType<Agent["open"]>>;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
  });
  const ids = new Map<string, string>();
  const scrub = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null);
    // Ids built from the task's, numbered in the order they appear.
    for (const [id] of text.matchAll(/delegated-task(?:%3A|:)[^"\\/)]+/g)) {
      const key = decodeURIComponent(id);
      if (!ids.has(key)) ids.set(key, `<task ${ids.size + 1}>`);
    }
    for (const [key, name] of [...ids].toSorted(([a], [b]) => b.length - a.length)) {
      for (const form of [
        key,
        encodeURIComponent(key),
        encodeURIComponent(encodeURIComponent(key)),
      ]) {
        text = text.replaceAll(form, name);
      }
    }
    return JSON.parse(
      text
        .replace(/(ocean-thread:\/\/v2\/)[^/]+\//g, "$1<environment>/")
        .replace(/(mcp(?::|%3A))[0-9a-f-]{36}/g, "$1<id>")
        .replace(
          /("(?:latestTerminalResultContextTransferId|resultContextTransferId)":")[^"]+"/g,
          '$1<transfer>"',
        ),
    ) as unknown;
  };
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
    const delegate = (name: string, input: object, session?: Session) =>
      call(`delegate ${name}`, "delegate_task", input, session);
    const status = (name: string, taskId: unknown, session?: Session) =>
      call(`status ${name}`, "task_status", { taskId }, session);
    const there = "00000000-0000-4000-8000-000000000000";

    await delegate("with no turn under way", { task: "x" }, idle);
    await delegate("on another machine", { task: "x", target: { environmentId: there } });
    await delegate("in another project", { task: "x", target: { projectId: "nope" } });
    await delegate("to an unknown instance", {
      task: "x",
      target: { providerInstanceId: "nope" },
    });
    await delegate("to a disabled provider", {
      task: "x",
      target: { providerInstanceId: "claudeAgent" },
    });
    await delegate("to an unknown driver", { task: "x", target: { driverKind: "nope" } });
    await delegate("to an unlisted model", { task: "x", target: { model: "gpt-nothing" } });
    await delegate("with an unknown option", {
      task: "x",
      target: { options: { nothing: "x" } },
    });
    await status("of an unknown task", "nope");

    const waited = await delegate("and wait", {
      task: "do it",
      mode: "wait",
      title: "A check\nsecond line",
      role: "review",
      clientRequestId: "w",
    });
    await status("after waiting", waited.taskId);
    await delegate("the same key again", {
      task: "do it",
      mode: "wait",
      clientRequestId: "w",
    });
    await call("its child", "ocean_thread_read", {
      threadId: String(waited.childThreadId),
      view: "messages",
    });
    await status("from another thread", waited.taskId, idle);

    const slow = await delegate("a slow one and give up", {
      task: "keep this turn open",
      mode: "wait",
      timeoutMs: 700,
    });
    await status("while it runs", slow.taskId);
    await call("wait for the child", "ocean_thread_wait", {
      threadId: String(slow.childThreadId),
      timeoutMs: 700,
    });

    const background = await delegate("in the background", {
      task: "do it",
      target: { options: [] },
      interactionMode: "plan",
      runtimeMode: "approval-required",
    });
    await call("wait for its child", "ocean_thread_wait", {
      threadId: String(background.childThreadId),
    });
    await sleep(3_000);
    await status("when it ended", background.taskId);
    await sleep(1_000);
    await call("what waits to wake the parent", "ocean_queue", {
      action: "list",
      threadId: "held",
    });
    await status("of an unknown task with some open", "nope");
    await call("the parent", "ocean_thread_read", { threadId: "held", view: "activity" });

    await agent.chat("limited", { runtimeMode: "auto" });
    const limited = await agent.open(agent.tokenOf("limited"));
    await delegate("from a finished limited chat", { task: "x" }, limited);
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
const failed = compareSteps("MCP delegation", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
