#!/usr/bin/env node
// Has a stand-in Claude Code propose a plan, sends the message that implements
// it, and compares the plan and the replies to asking again.
//
//   node scripts/rust-compare/compare-claude-plan-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { run, project, start, connect, sleep } = openWorkspace("claude-plan");

const script = NodePath.join(import.meta.dirname, "fake-claude.mjs");
const wrapper = NodePath.join(run, "claude.cmd");
NodeFS.writeFileSync(wrapper, `@echo off\r\n"${process.execPath}" "${script}" %*\r\n`);

interface Thread {
  readonly runs: ReadonlyArray<Json & { readonly status: string }>;
  readonly plans: ReadonlyArray<Json>;
}

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      // The Agent SDK runs a script with Node itself; Rust starts the command file.
      providers: {
        claudeAgent: { binaryPath: kind === "node" ? script : wrapper },
        codex: { enabled: false },
      },
    }),
  );
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${kind} ${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("orchestration.dispatchCommand", {
      type: "thread.create",
      commandId: "create",
      threadId: "plan",
      projectId: "p1",
      title: "made up",
      modelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-4-6" },
      runtimeMode: "full-access",
      interactionMode: "plan",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    const dispatch = async (id: string, text: string, more: Json = {}) => {
      const reply = (await socket.call("orchestration.dispatchCommand", {
        type: "message.dispatch",
        commandId: id,
        threadId: "plan",
        messageId: id,
        text,
        attachments: [],
        dispatchMode: { type: "start_immediately" },
        createdBy: "user",
        creationSource: "web",
        ...more,
      })) as { exit: { _tag: string; cause?: unknown } };
      const refused = JSON.stringify(reply.exit.cause ?? null).match(/"message":"([^"]*)"/)?.[1];
      // A plan's id ends in a random part.
      return [reply.exit._tag, refused?.replace(/[0-9a-f-]{36}/, "<uuid>")];
    };
    const settled = async (runs: number) => {
      for (const deadline = Date.now() + 45_000; ; await sleep(200)) {
        const thread = (await call("orchestration.getThreadProjection", {
          threadId: "plan",
        })) as Thread;
        const status = thread.runs[runs - 1]?.status;
        if (status === "completed" || status === "failed" || Date.now() > deadline) return thread;
      }
    };
    const shown = (thread: Thread) => [
      thread.plans.map((plan) => [plan.kind, plan.status, plan.markdown]),
      thread.runs.map((entry) => [
        entry.status,
        entry.sourcePlanRef === undefined ? null : "implements the plan",
      ]),
    ];
    await dispatch("m0", "propose a plan");
    const proposed = await settled(1);
    steps.push(["proposed", shown(proposed)]);
    const planId = proposed.plans.find((plan) => plan.kind === "proposed_plan")?.id;
    const ref = (id: unknown) => ({ sourcePlanRef: { threadId: "plan", planId: id } });
    steps.push(["implement", await dispatch("m1", "do it", ref(planId))]);
    steps.push(["implemented", shown(await settled(2))]);
    steps.push(["again", await dispatch("m2", "do it twice", ref(planId))]);
    steps.push(["unknown", await dispatch("m3", "do another", ref("no-such-plan"))]);
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Claude plan", node, rust, false) === 0 ? 0 : 1;
