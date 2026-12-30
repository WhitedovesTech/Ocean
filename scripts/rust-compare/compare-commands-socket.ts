#!/usr/bin/env node
// Adds, changes and removes projects and threads on the Node server and the Rust
// server, over their real sockets. No message is sent, so no provider starts.
//
//   node scripts/rust-compare/compare-commands-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf, sleep } = openWorkspace("commands");

const folder = (name: string) => NodePath.join(run, "tree", name);
for (const name of ["one", "two", "hosted"]) NodeFS.mkdirSync(folder(name), { recursive: true });
for (const gitArgs of [
  ["init", "--quiet"],
  ["remote", "add", "origin", "https://someone:secret@github.com/Fork/Widget.git"],
  ["remote", "add", "upstream", "git@github.com:Acme/Widget.git"],
]) {
  NodeChildProcess.execFileSync("git", gitArgs, { cwd: folder("hosted") });
}

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  NodeFS.rmSync(folder("made"), { recursive: true, force: true });
  const server = await start(kind, port);
  try {
    const socket = await connect(server);
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => {
          if (key === "cause") return undefined;
          return typeof part === "string" && /^\d{4}-\d\d-\d\dT[\d:.]+Z$/.test(part)
            ? "<time>"
            : part;
        }),
      );
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const result = outcomeOf(await on.call(tag, payload), normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };
    const project = (name: string, mutation: Json) =>
      call(`project ${name}`, "projects.mutate", mutation);
    const create = (commandId: string, projectId: string, path: string, more: Json = {}) => ({
      type: "project.create",
      commandId,
      projectId,
      title: ` ${projectId} `,
      workspaceRoot: path,
      defaultModelSelection: null,
      ...more,
    });
    const update = (commandId: string, projectId: string, more: Json) => ({
      type: "project.update",
      commandId,
      projectId,
      ...more,
    });
    const remove = (commandId: string, projectId: string, more: Json = {}) => ({
      type: "project.delete",
      commandId,
      projectId,
      ...more,
    });

    await project("create", create("c1", "p1", folder("one")));
    await project("create again", create("c1", "p1", folder("one")));
    await project("same id", create("c2", "p1", folder("two")));
    await project("same folder", create("c3", "p2", folder("one").toUpperCase()));
    await project("missing folder", create("c4", "p2", folder("nowhere")));
    await project(
      "made folder",
      create("c5", "p2", `${folder("made")}\\`, { createWorkspaceRootIfMissing: true }),
    );
    await project("title", update("u1", "p1", { title: "Renamed" }));
    await project("pin", update("u2", "p1", { pinned: true }));
    await project("archive", update("u3", "p1", { archived: true }));
    await project("unarchive", update("u4", "p1", { archived: false, pinned: false }));
    await project("moved", update("u5", "p1", { workspaceRoot: folder("two") }));
    await project("moved onto another", update("u6", "p1", { workspaceRoot: folder("made") }));
    await project(
      "long monogram",
      update("u7", "p1", { projectIcon: { kind: "monogram", text: "ABC", color: "red" } }),
    );
    await project(
      "bad script",
      update("u8", "p1", {
        scripts: [
          { id: "No Good", name: "x", command: "x", icon: "play", runOnWorktreeCreate: false },
        ],
      }),
    );
    await project("unknown project", update("u9", "none", { title: "x" }));
    await project("reused command", update("u1", "p2", { title: "x" }));
    await project("no title", update("u10", "p1", { title: "  " }));
    await project("no type", { commandId: "u11", projectId: "p1" });

    const command = (name: string, payload: Json, on = socket) =>
      call(`command ${name}`, "orchestration.dispatchCommand", payload, on);
    const thread = (commandId: string, threadId: string, projectId: string) => ({
      type: "thread.create",
      commandId,
      threadId,
      projectId,
      title: "A thread",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      createdBy: "user",
      creationSource: "web",
    });
    await command("create thread", thread("k1", "th1", "p1"));
    await command("create thread again", thread("k1", "th1", "p1"));
    await command("thread id in use", thread("k2", "th1", "p1"));
    await command("thread without a project", thread("k3", "th3", "none"));
    await command("refused command again", thread("k3", "th3", "none"));
    await command("command of another thread", thread("k1", "th4", "p1"));
    await command("rename thread", {
      type: "thread.metadata.update",
      commandId: "k4",
      threadId: "th1",
      title: "Named",
    });
    await command("unknown thread", {
      type: "thread.archive",
      commandId: "k5",
      threadId: "none",
    });
    await command("no command id", { type: "thread.archive", threadId: "th1" });

    // No first message, so neither server starts a provider.
    const launch = (name: string, payload: Json, on = socket) =>
      call(`launch ${name}`, "orchestration.launchThread", payload, on);
    const launched = (commandId: string, threadId: string, projectId: string, more: Json = {}) => ({
      commandId,
      threadId,
      projectId,
      title: "Launched",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      ...more,
    });
    await launch("empty thread", launched("l1", "th-l1", "p1"));
    await launch("again", launched("l1", "th-l1", "p1"));
    await launch("thread id in use", launched("l2", "th-l1", "p1"));
    await launch("unknown project", launched("l3", "th-l3", "none"));
    await launch("no title", launched("l4", "th-l4", "p1", { title: " " }));

    const shell = socket.send("orchestration.subscribeShell", {});
    const [first] = await socket.until(shell, (queue) => queue.length > 0, "the shell");
    const snapshot = (first as { snapshot: { projects: Json[]; threads: Json[] } }).snapshot;
    steps.push(["shell projects", normalise(snapshot.projects)]);
    steps.push(["shell threads", normalise(snapshot.threads)]);

    // More settled threads than the shell keeps, in a repository on a public host.
    await project("hosted", create("h1", "hosted", folder("hosted")));
    for (let index = 0; index < 28; index++) {
      const id = `old-${String(index).padStart(2, "0")}`;
      await socket.call("orchestration.dispatchCommand", thread(`make-${id}`, id, "hosted"));
      await socket.call("orchestration.dispatchCommand", {
        type: "thread.settle",
        commandId: `settle-${id}`,
        threadId: id,
      });
      await sleep(5);
    }
    type Shell = {
      projects: Array<{ id: string; repositoryIdentity: unknown }>;
      threads: Array<{ id: string }>;
      olderSettled?: unknown;
    };
    const trimmed = async () => {
      const id = socket.send("orchestration.subscribeShell", { omitOlderSettled: true });
      const [item] = await socket.until(id, (queue) => queue.length > 0, "the trimmed shell");
      return (item as { snapshot: Shell }).snapshot;
    };
    // Node names a repository after its first answer.
    await trimmed();
    await sleep(3_000);
    const small = await trimmed();
    steps.push([
      "repository name",
      normalise(small.projects.find((one) => one.id === "hosted")?.repositoryIdentity),
    ]);
    steps.push(["threads kept", small.threads.map((one) => one.id).toSorted()]);
    // Node deletes superseded events, so its numbers run a little ahead.
    const older = small.olderSettled as { asOfSequence: number };
    steps.push([
      "older threads counted",
      normalise({
        ...older,
        asOfSequence:
          older.asOfSequence === (small as { snapshotSequence?: number }).snapshotSequence,
      }),
    ]);

    await project("remove with a thread", remove("d1", "p1"));
    await project("remove with force", remove("d2", "p1", { force: true }));
    await project("remove again", remove("d3", "p1"));
    await project("remove repeated", remove("d2", "p1", { force: true }));
    await project("remove empty", remove("d4", "p2"));
    await project("remove unknown", remove("d5", "none"));
    await project("change a removed project", update("u12", "p2", { title: "x" }));

    /** Only the settings a change named, which each server must now agree on. */
    const saved = async (name: string, payload: Json, keys: string[], on = socket) => {
      const reply = outcomeOf(await on.call("server.updateSettings", payload), normalise) as {
        success?: Json;
        failure?: string;
        error?: Json;
      };
      const picked = reply.success
        ? Object.fromEntries(keys.map((key) => [key, reply.success![key] ?? null]))
        : reply.failure === "Die"
          ? "defect"
          : { tag: reply.error?._tag, operation: reply.error?.operation };
      steps.push([`settings ${name}`, picked]);
    };
    const instance = { driver: "codex", displayName: "Second", config: { binaryPath: "codex2" } };
    await saved(
      "plain values",
      { patch: { defaultRuntimeMode: "approval-required", defaultAutoPull: true } },
      ["defaultRuntimeMode", "defaultAutoPull"],
    );
    await saved(
      "a model",
      { patch: { defaultModelSelection: { instanceId: "codex", model: "gpt-6-luna" } } },
      ["defaultModelSelection", "defaultRuntimeMode"],
    );
    await saved(
      "new provider",
      {
        patch: {},
        providerInstanceMutation: { operation: "create", instanceId: "second", instance },
      },
      ["providerInstances"],
    );
    await saved(
      "same provider again",
      {
        patch: {},
        providerInstanceMutation: { operation: "create", instanceId: "second", instance },
      },
      ["providerInstances"],
    );
    await saved(
      "remove provider",
      { patch: {}, providerInstanceMutation: { operation: "remove", instanceId: "second" } },
      ["providerInstances"],
    );
    await saved(
      "project settings",
      { patch: { projectSettingsOverrides: { p1: { defaultAutoPull: false } } } },
      ["projectSettingsOverrides"],
    );
    await saved("cleared project settings", { patch: { projectSettingsOverrides: { p1: {} } } }, [
      "projectSettingsOverrides",
    ]);
    await saved("wrong value", { patch: { defaultRuntimeMode: "sometimes" } }, []);

    const narrow = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    await saved("without permission", { patch: { defaultAutoPull: false } }, [], narrow);
    await call(
      "project without permission",
      "projects.mutate",
      create("n1", "p9", folder("one")),
      narrow,
    );
    await command("without permission", thread("n2", "th9", "p1"), narrow);
    await launch("without permission", launched("n3", "th-n3", "p1"), narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node", 4985);
const rust = await ask("rust", 4986);
const failed = compareSteps("Commands", node, rust, args.includes("--show"));
if (!args.includes("--keep"))
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
