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
    held: ["held", "stopper"],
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
        // How many events each server has stored is not the tool's answer.
        .replace(/(\\*"sequence\\*":)\d+/g, "$10")
        // KNOWN DIFFERENCE: the Rust server links no environments, so it gives
        // no hint about them.
        .replaceAll(
          " Thread ids belong to one environment: for a thread on a linked one, find it with `ocean_environment_links` and pass its `environmentId` to a tool that takes one.",
          "",
        )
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

    const capabilities = (name: string, input: object, session?: Session) =>
      call(`capabilities ${name}`, "orchestrator_capabilities", input, session);
    await capabilities("", {});
    await capabilities("from a finished chat", {}, idle);
    await capabilities("searched by model", { search: "LUNA" });
    await capabilities("searched by provider", { search: "codex" });
    await capabilities("searched by part of a provider", { search: "claude nothing" });
    await capabilities("refreshed", { refresh: true });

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
    const misspelt = { providerInstanceId: "codex", modelName: "gpt-6-luna" };
    await delegate("with an unknown target key", { task: "x", target: misspelt });
    await delegate("with that target as JSON text", {
      task: "x",
      target: JSON.stringify(misspelt),
    });
    await delegate("with a target as JSON text", {
      task: "x",
      target: JSON.stringify({ providerInstanceId: "nope" }),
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
    // The child's checkpoint item follows its run, later on one server than the other.
    await sleep(3_000);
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

    const create = (name: string, input: object, session?: Session) =>
      call(`create threads ${name}`, "create_threads", input, session);
    await create("with no turn under way", { threads: [{ prompt: "x" }] }, idle);
    await create("with none", { threads: [] });
    await create("on an unknown instance", {
      threads: [{ target: { providerInstanceId: "nope" } }],
    });
    const two = {
      threads: [
        { prompt: `do it\nand more`, runtimeMode: "approval-required" },
        { title: "  Named one  ", interactionMode: "plan" },
        {},
        { prompt: `${"long words ".repeat(12)}end` },
      ],
      clientRequestId: "make/1",
    };
    const made = await create("", two);
    await sleep(3_000);
    await create("again with the same key", two);
    const threads = (made.threads ?? []) as Array<{ threadId: string }>;
    await call("a created thread", "ocean_thread_read", {
      threadId: String(threads[0]?.threadId),
      view: "messages",
    });
    await call("the list with them", "ocean_thread_list", {});
    await call("the parent after creating", "ocean_thread_read", {
      threadId: "held",
      view: "activity",
      limit: 100,
    });

    const cancel = (name: string, input: object, session?: Session) =>
      call(`cancel ${name}`, "task_cancel", input, session);
    await cancel("an unknown task", { taskId: "nope" });
    await cancel("with no turn under way", { taskId: slow.taskId }, idle);
    const stop = { taskId: slow.taskId, reason: " not needed ", clientRequestId: "c1" };
    await cancel("a running task", stop);
    await sleep(2_000);
    await cancel("it again with the same key", stop);
    await status("after cancelling", slow.taskId);
    await cancel("a finished task", { taskId: background.taskId });
    await call("the parent after cancelling", "ocean_thread_read", {
      threadId: "held",
      view: "activity",
      limit: 100,
    });
    await call("the cancelled child", "ocean_thread_read", {
      threadId: String(slow.childThreadId),
      view: "activity",
    });

    await agent.chat("stopper");
    const stopper = await agent.open(agent.tokenOf("stopper"));
    const orphaned = await delegate(
      "before its parent is stopped",
      {
        task: "keep this turn open",
      },
      stopper,
    );
    await sleep(1_000);
    await call("stop a thread and its tasks", "ocean_thread_interrupt", {
      threadId: "stopper",
      stop: true,
      reason: "enough",
    });
    await sleep(3_000);
    await call("its stopped child", "ocean_thread_read", {
      threadId: String(orphaned.childThreadId),
      view: "activity",
    });

    const configure = (name: string, input: object, session?: Session) =>
      call(`configure ${name}`, "ocean_thread_configure", input, session);
    await configure("read its own", {});
    await configure("read another", { threadId: "main" });
    await configure("read one there is not", { threadId: "nope" });
    await configure("read from a finished chat", {}, idle);
    const astra = { instanceId: "codex", model: "gpt-6.3-astra" };
    await configure("change, no turn under way", { threadId: "main", modelSelection: astra }, idle);
    await configure("change another's model", { threadId: "main", modelSelection: astra });
    await configure("read it back", { threadId: "main" });
    await configure("change to an unknown instance", {
      threadId: "main",
      modelSelection: { instanceId: "nope", model: "x" },
    });
    const group = (name: string, input: object, session?: Session) =>
      call(`group ${name}`, "ocean_thread_group", input, session);
    await group("while switched off", { threadId: "main", action: "ungroup" });
    await agent.call("server.updateSettings", { patch: { threadGroupsEnabled: true } });
    await sleep(500);
    const mine = { id: "g1", name: "Work", icon: { kind: "emoji", emoji: "⭐" } };
    await group("without one", { threadId: "main", action: "group" });
    await group("a thread", { threadId: "main", action: "group", group: mine });
    await group("it again, renamed", {
      threadId: "main",
      action: "group",
      group: { id: "g1", name: "Renamed" },
    });
    await group("into another group", {
      threadId: "main",
      action: "group",
      group: { id: "g2", name: "Other" },
    });
    await group("read after", { threadId: "main", action: "ungroup" });
    await group("ungroup again", { threadId: "main", action: "ungroup" });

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
// The Rust v0.2 server cannot run these drivers; every other provider and
// every field, including ordering, remains part of the comparison.
const postponed = new Set(["cursor", "grok", "kiro", "pi", "muse", "fx"]);
let postponedRows = false;
const coverage: Array<[string, string[]]> = [];
const required = ["antigravity", "claudeAgent", "codex", "opencode"].toSorted();
for (let index = 0; index < node.length; index++) {
  if (!node[index]![0].startsWith("capabilities")) continue;
  const left = node[index]![1] as { value?: { providers?: Array<{ driverKind?: string }> } };
  const right = rust[index]?.[1] as
    | { value?: { providers?: Array<{ driverKind?: string }> } }
    | undefined;
  const rows = left?.value?.providers;
  const rustRows = right?.value?.providers;
  for (const [side, providers] of [
    ["node", rows],
    ["rust", rustRows],
  ] as const) {
    coverage.push([
      `${node[index]![0]} required ${side}`,
      Array.isArray(providers)
        ? providers
            .flatMap((row) => (required.includes(row.driverKind ?? "") ? [row.driverKind!] : []))
            .toSorted()
        : [],
    ]);
  }
  if (
    !Array.isArray(rows) ||
    !Array.isArray(rustRows) ||
    rustRows.some((row) => postponed.has(row.driverKind ?? ""))
  )
    continue;
  const kept = rows.filter((row) => !postponed.has(row.driverKind ?? ""));
  if (kept.length !== rows.length) {
    postponedRows = true;
    left.value!.providers = kept;
  }
}
for (const [name, actual] of coverage) {
  node.push([name, required]);
  rust.push([name, actual]);
}
if (postponedRows)
  console.log("KNOWN DIFFERENCE: Rust v0.2 does not offer postponed provider drivers.");
const failed = compareSteps("MCP delegation", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
