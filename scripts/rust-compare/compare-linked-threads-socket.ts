#!/usr/bin/env node
// The linked-thread lists of pull requests and issues are told to refresh when a
// thread's links change or a linked thread is used, on both servers.
//
//   node scripts/rust-compare/compare-linked-threads-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/global-console -- Standalone CLI comparison harness.
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, project, start, connect, sleep } = openWorkspace("linked-threads");

async function see(kind: Kind) {
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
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
    const refreshes = socket.send("pullRequests.subscribeLinkedThreadRefreshes", {});
    let seen = 0;
    let commands = 0;
    /** Runs one command and says whether a refresh followed it. */
    const step = async (label: string, command: Json) => {
      commands += 1;
      await call("orchestration.dispatchCommand", { commandId: `c${commands}`, ...command });
      await sleep(1_500);
      const now = socket.events(refreshes).length;
      steps.push([label, now > seen]);
      seen = now;
    };
    const thread = (threadId: string) => ({
      type: "thread.create",
      threadId,
      projectId: "p1",
      title: threadId,
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    const link = (type: string, threadId: string) => ({
      type,
      threadId,
      host: "github.com",
      repository: "acme/widgets",
      number: 7,
      url: "https://github.com/acme/widgets/pull/7",
      source: "manual",
    });
    const rename = (threadId: string, title: string) => ({
      type: "thread.metadata.update",
      threadId,
      title,
    });
    await step("an unlinked thread", thread("one"));
    await step("renaming it", rename("one", "renamed"));
    await step("a link", link("thread.pull-request.link", "one"));
    await step("renaming a linked thread", rename("one", "again"));
    await step("another unlinked thread", thread("two"));
    await step("renaming the unlinked one", rename("two", "other"));
    // Past the ten seconds that reorders are held apart.
    await sleep(10_000);
    await step("settling the linked thread", { type: "thread.settle", threadId: "one" });
    await step("archiving it", { type: "thread.archive", threadId: "one" });
    await step("taking the link away", {
      type: "thread.pull-request.unlink",
      threadId: "one",
      host: "github.com",
      repository: "acme/widgets",
      number: 7,
    });
    await step("renaming it once unlinked", rename("one", "last"));
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("linked threads", node, rust, args.includes("--show")) ? 1 : 0;
