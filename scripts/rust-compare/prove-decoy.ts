#!/usr/bin/env node
// Puts another application's folder, with made-up data of the same shape as
// Ocean's, in a test user profile; runs each server with a fresh Ocean home
// beside it, chats with the fake agent, restarts and stops; then checks the
// folder was never opened for its data, never changed and never copied.
//
//   node scripts/rust-compare/prove-decoy.ts --rust-bin <ocean-server.exe> \
//     --work-dir <new folder> --decoy <name of the other folder in the profile>
//
// It cannot show that no program listed the folder's names.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { fakeAgentSettings, watch } from "./decoy.ts";
import { type DesktopServer, type Start, startDesktop, testProfile } from "./desktop-server.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";

const { args, connect, run, sleep } = openWorkspace("decoy");
const flag = (name: string) => args[args.indexOf(name) + 1]!;
const decoyName = args.includes("--decoy") ? flag("--decoy") : "";
if (!decoyName) throw new Error("Pass --decoy <folder name>");
const rustBin = flag("--rust-bin");
const webDir = NodePath.join(run, "web");

/** A server that is stopped however its step ends. */
async function withServer<T>(options: Start, step: (server: DesktopServer) => Promise<T>) {
  const server = await startDesktop(options);
  try {
    return await step(server);
  } finally {
    await server.stop();
  }
}

async function shellProjects(server: DesktopServer) {
  const socket = await connect(server);
  const shell = socket.send("orchestration.subscribeShell", {});
  const [first] = await socket.until(shell, (queue) => queue.length > 0, "the shell");
  const config = await socket.call("server.getConfig", {});
  socket.close();
  const snapshot = (first as { snapshot: { projects: Array<{ title: string }> } }).snapshot;
  return { projects: snapshot.projects.map((one) => one.title), answers: [first, config] };
}

/** One project and one chat with the fake agent, answered. */
async function chat(server: DesktopServer, folder: string, id: string, title: string) {
  const socket = await connect(server);
  NodeFS.mkdirSync(folder, { recursive: true });
  const ok = (reply: Json) => {
    const exit = reply.exit as { _tag: string; value?: unknown };
    if (exit._tag !== "Success") throw new Error(JSON.stringify(reply));
    return exit.value as { runs: Array<{ status: string }>; messages: Array<{ role: string }> };
  };
  ok(
    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: `p-${id}`,
      projectId: id,
      title,
      workspaceRoot: folder,
    }),
  );
  ok(
    await socket.call("orchestration.launchThread", {
      commandId: `l-${id}`,
      threadId: `t-${id}`,
      projectId: id,
      title: "Chat",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: `m-${id}`, text: "hello", attachments: [] },
    }),
  );
  const deadline = Date.now() + 90_000;
  for (;;) {
    const thread = ok(
      await socket.call("orchestration.getThreadProjection", { threadId: `t-${id}` }),
    );
    if (thread.runs.length === 1 && thread.runs[0]!.status === "completed") {
      socket.close();
      return thread.messages.filter((message) => message.role === "assistant").length;
    }
    if (Date.now() > deadline) throw new Error(`no answer: ${JSON.stringify(thread.runs)}`);
    await sleep(200);
  }
}

const filesUnder = (folder: string) =>
  NodeFS.readdirSync(folder, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => NodePath.join(entry.parentPath, entry.name));

let failed = false;
for (const kind of ["node", "rust"] as const) {
  const root = NodePath.join(run, kind);
  const { env, profile } = testProfile(root);
  const settings = fakeAgentSettings(root);
  const decoy = NodePath.join(profile, decoyName);
  const roaming = NodePath.join(profile, "AppData", "Roaming", decoyName.replace(/^\./, ""));
  const marker = `decoy-${NodeCrypto.randomBytes(8).toString("hex")}`;
  const server = { kind: "node" as const, rustBin, webDir, env };

  // The other folder: a home written by the Node server, then left alone.
  const data = NodePath.join(decoy, "userdata");
  NodeFS.mkdirSync(data, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(data, "settings.json"), settings);
  await withServer({ ...server, home: decoy }, (maker) =>
    chat(maker, NodePath.join(root, "decoy-project"), "decoy", marker),
  );
  NodeFS.writeFileSync(
    NodePath.join(data, "settings.json"),
    JSON.stringify({ environmentName: marker }),
  );
  NodeFS.writeFileSync(
    NodePath.join(data, "keybindings.json"),
    `[{"key":"mod+j","command":"${marker}"}]`,
  );
  NodeFS.copyFileSync(NodePath.join(data, "statev2.sqlite"), NodePath.join(data, "state.sqlite"));
  NodeFS.mkdirSync(NodePath.join(decoy, "worktrees", "one"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(decoy, "worktrees", "one", "notes.txt"), marker);
  NodeFS.mkdirSync(roaming, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(roaming, "Local State"), JSON.stringify({ marker }));

  const home = NodePath.join(profile, ".ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), settings);
  await sleep(3_000);

  const watched = await watch(root, [decoy, roaming]);
  let log = "";
  const replies = await withServer({ ...server, kind, home }, async (started) => {
    const replies = await chat(started, NodePath.join(root, "project"), "mine", "mine");
    log = started.output();
    return replies;
  });
  const again = await withServer({ ...server, kind, home }, async (restarted) => {
    const answer = await shellProjects(restarted);
    log += restarted.output();
    return answer;
  });
  const after = await watched.end();

  const result = {
    server: kind,
    filesWatched: after.files,
    opened: after.opened.map((line) => NodePath.relative(profile, line.slice("opened ".length))),
    unchanged: after.unchanged,
    markerInOceanHome: filesUnder(home)
      .filter((file) => NodeFS.readFileSync(file).includes(marker))
      .map((file) => NodePath.relative(home, file)),
    markerInAnswersOrLog: JSON.stringify(again.answers).includes(marker) || log.includes(marker),
    replies,
    projectsAfterRestart: again.projects,
  };
  console.log(JSON.stringify(result, null, 1));
  failed ||=
    result.filesWatched === 0 ||
    result.opened.length > 0 ||
    !result.unchanged ||
    result.markerInOceanHome.length > 0 ||
    result.markerInAnswersOrLog ||
    replies !== 1;
}
process.exitCode = failed ? 1 : 0;
