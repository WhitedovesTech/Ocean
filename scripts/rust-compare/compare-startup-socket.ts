#!/usr/bin/env node
// What a client asks for as it connects: the probe, the lifecycle stream and
// the shell snapshot over plain HTTP, on the Node server and the Rust server.
//
//   node scripts/rust-compare/compare-startup-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { canonical, compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, project, args, outcomeOf } =
  openWorkspace("startup");

/** Values each server chooses for itself. */
const normalise = (value: unknown): unknown =>
  JSON.parse(
    JSON.stringify(value ?? null, (key, part: unknown) => {
      if (["traceId", "environmentId", "cause"].includes(key)) return "<own>";
      if (typeof part !== "string") return part;
      return /^\d{4}-\d\d-\d\dT/.test(part) ? "<time>" : part;
    }),
  );

async function ask(kind: Kind, port: number, extra: string[]) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, port, extra);
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: unknown, on = socket) => {
      const reply = await on.call(tag, payload as Json);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      // A refused payload differs only in its wording.
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };
    await call("probe", "server.probe", {});
    await call("probe with a wrong payload", "server.probe", "text");
    const lifecycle = socket.send("subscribeServerLifecycle", {});
    await socket.until(
      lifecycle,
      (queue) => queue.length >= 2 || queue.some((entry) => "exit" in entry),
      "lifecycle",
    );
    // Each server's events carry its own description of itself; what the two
    // can do differs, and that description is not this step's subject.
    const descriptor = await (
      await fetch(`http://127.0.0.1:${server.port}/.well-known/ocean/environment`)
    ).json();
    steps.push([
      "lifecycle",
      normalise(
        (socket.events(lifecycle).slice(0, 2) as Json[]).map((event) => {
          const payload = event.payload as Json | undefined;
          // A refusal has no payload.
          if (payload === undefined) return event;
          const own = canonical(payload.environment) === canonical(descriptor);
          return { ...event, payload: { ...payload, environment: { own } } };
        }),
      ),
    ]);

    const tasks = socket.send("scheduledTasks.subscribe", {});
    const [list] = await socket.until(tasks, (queue) => queue.length > 0, "scheduled tasks");
    // Rust names no time zone, which the contract allows.
    steps.push(["scheduled tasks", { tasks: (list as Json).tasks ?? list }]);

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("probe without permission", "server.probe", {}, narrow);
    await call("lifecycle without permission", "subscribeServerLifecycle", {}, narrow);
    await call("tasks without permission", "scheduledTasks.subscribe", {}, narrow);
    narrow.close();

    const shell = async (name: string, query: string, headers: Record<string, string>) => {
      const response = await fetch(
        `http://127.0.0.1:${server.port}/api/orchestration/shell${query}`,
        {
          headers,
        },
      );
      const text = await response.text();
      // A route that is missing answers with the web page.
      const body = text.startsWith("<") ? { page: true } : text ? (JSON.parse(text) as Json) : null;
      // Node also names each project's repository, which Rust does not read yet.
      delete (body as Json | null)?.projectIdentities;
      steps.push([name, { status: response.status, body: normalise(body) }]);
    };
    const own = { cookie: server.cookie, "x-ocean-orchestration-protocol": "2" };
    await shell("shell", "", own);
    await shell("shell without idle subagents", "?omitIdleSubagents=1", own);
    await shell("shell without the protocol header", "", { cookie: server.cookie });
    await shell("shell with another protocol", "", {
      ...own,
      "x-ocean-orchestration-protocol": "1",
    });
    await shell("shell signed out", "", { "x-ocean-orchestration-protocol": "2" });
    await shell("shell without permission", "", {
      ...own,
      cookie: await restrictedCookie(server, ["terminal:read"]),
    });
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

async function seed() {
  const server = await start("node", 4981);
  try {
    const socket = await connect(server);
    const send = async (tag: string, payload: Json) => {
      const reply = await socket.call(tag, payload);
      if ((reply.exit as Json)._tag !== "Success") throw new Error(JSON.stringify(reply));
    };
    await send("projects.mutate", {
      type: "project.create",
      commandId: "command-1",
      projectId: "project-1",
      title: "Start",
      workspaceRoot: project,
    });
    await send("orchestration.dispatchCommand", {
      type: "thread.create",
      createdBy: "user",
      creationSource: "web",
      commandId: "command-2",
      threadId: "t1",
      projectId: "project-1",
      title: "t1",
      modelSelection: { instanceId: "codex", model: "gpt-5" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
    });
    socket.close();
  } finally {
    await server.stop();
  }
}

/** A first start in a folder, with nothing stored: the project and thread made. */
const fresh = openWorkspace("bootstrap");

async function firstStart(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const env = { OCEAN_AUTO_BOOTSTRAP_PROJECT_FROM_CWD: "true" };
  // A second start finds what the first one made.
  for (const [name, created] of [
    ["first start", true],
    ["second start", false],
  ] as const) {
    const server = await fresh.start(kind, port, [], env);
    try {
      const socket = await fresh.connect(server);
      const lifecycle = socket.send("subscribeServerLifecycle", {});
      const [welcome] = await socket.until(lifecycle, (queue) => queue.length >= 2, "welcome");
      const payload = welcome!.payload as Json;
      const shell = socket.send("orchestration.subscribeShell", {});
      const [item] = await socket.until(shell, (queue) => queue.length > 0, "the shell");
      const { projects, threads } = (item as { snapshot: { projects: Json[]; threads: Json[] } })
        .snapshot;
      steps.push([
        name,
        {
          projects: projects.map((one) => ({
            title: one.title,
            root: one.workspaceRoot === fresh.project,
            welcomed: one.id === payload.bootstrapProjectId,
          })),
          threads: threads.map((one) => ({
            title: one.title,
            welcomed: one.id === payload.bootstrapThreadId,
            createdBy: one.createdBy,
            creationSource: one.creationSource,
            model: one.modelSelection,
            runtimeMode: one.runtimeMode,
            branch: one.branch,
          })),
          made: [payload.bootstrapProjectCreated, payload.bootstrapThreadCreated],
          expected: created,
        },
      ]);
      socket.close();
    } finally {
      await server.stop();
    }
  }
  return steps;
}

await seed();
const node = await ask("node", 4981, []);
const database = NodePath.join(run, "node", "userdata", "statev2.sqlite");
const rust = await ask("rust", 4982, ["--db", database]);
node.push(...(await firstStart("node", 4981)));
rust.push(...(await firstStart("rust", 4982)));
const failed = compareSteps("Startup", node, rust, args.includes("--show"));
NodeFS.rmSync(fresh.run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
