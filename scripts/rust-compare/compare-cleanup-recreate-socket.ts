#!/usr/bin/env node
// Lets the Node server and the Rust server bring back removed worktrees, and
// compares what happens: the turn waits for the setup script, runs it once,
// runs it again after it failed, finishes submodules a stopped checkout left
// out, leaves setup to the next turn when a terminal brought the folder back,
// and says why a worktree cannot come back. The agent is the scripted stand-in.
//
//   node scripts/rust-compare/compare-cleanup-recreate-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";

const workspace = openWorkspace("cleanup-recreate");
const { sleep, run } = workspace;
const modelSelection = { instanceId: "codex", model: "gpt-6-luna" };
const slashed = (path: string) => path.replaceAll("\\", "/");

const git = (cwd: string, ...args: string[]) =>
  NodeChildProcess.execFileSync(
    "git",
    [
      "-c",
      "user.name=Compare",
      "-c",
      "user.email=compare@example.invalid",
      "-c",
      "core.autocrlf=false",
      "-c",
      "protocol.file.allow=always",
      ...args,
    ],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  ).trim();

const script = NodePath.join(run, "setup.mjs");
NodeFS.writeFileSync(
  script,
  `import * as fs from "node:fs";
import * as path from "node:path";
const log = process.argv[2];
fs.appendFileSync(log, path.basename(process.cwd()) + "\\n");
if (fs.existsSync(log + ".fail")) process.exit(1);
await new Promise((resolve) => setTimeout(resolve, 3_000));
fs.writeFileSync("setup-done.ign", "ok\\n");
`,
);

function repository(folder: string, file: string) {
  NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(folder, file), "one\n");
  NodeFS.writeFileSync(NodePath.join(folder, ".gitignore"), "*.ign\n");
  git(folder, "init", "-q", "-b", "main");
  git(folder, "add", "-A");
  git(folder, "commit", "-q", "-m", "one");
  return folder;
}

async function side(kind: Kind) {
  const work = NodePath.join(run, "work", kind);
  const dependency = repository(NodePath.join(work, "dependency"), "lib.txt");
  const repo = repository(NodePath.join(work, "repo"), "a.txt");
  git(repo, "submodule", "add", "-q", slashed(dependency), "dependency");
  git(repo, "commit", "-q", "-m", "dependency");
  const managed = NodePath.join(work, "worktrees");
  const log = NodePath.join(work, "setup.log");
  const agent = await openAgent(workspace, kind, {
    threads: ["main"],
    // An agent can send only while its own turn is under way.
    held: ["main"],
    project: repo,
    // Submodules are cloned from a folder.
    env: {
      GIT_CONFIG_COUNT: "1",
      GIT_CONFIG_KEY_0: "protocol.file.allow",
      GIT_CONFIG_VALUE_0: "always",
    },
    settings: {
      worktreesDirectory: managed,
      defaultProjectScripts: [
        {
          id: "setup",
          name: "Setup",
          command: `node "${slashed(script)}" "${slashed(log)}"`,
          icon: "play",
          runOnWorktreeCreate: true,
          async: false,
        },
      ],
    },
  });
  const seen: Record<string, unknown> = {};
  const path = (name: string) => NodePath.join(managed, "repo", name);
  const ran = (name: string) =>
    NodeFS.existsSync(log)
      ? NodeFS.readFileSync(log, "utf8")
          .split("\n")
          .filter((line) => line === name).length
      : 0;
  const tidy = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null)
        .replaceAll(slashed(work), "<work>")
        .replaceAll(JSON.stringify(work).slice(1, -1), "<work>"),
    );
  const projection = async (thread: string) =>
    (
      (await agent.call("orchestration.getThreadProjection", { threadId: thread })) as {
        success?: {
          runs: Array<{ status: string }>;
          turnItems: Array<{
            type: string;
            title: string;
            failure?: { message: string; code: string | null };
          }>;
        };
      }
    ).success;
  const ended = async (thread: string) =>
    (await projection(thread))?.runs.filter((each) => ["completed", "failed"].includes(each.status))
      .length ?? 0;
  /** A message from the person, to the end of its turn. */
  let sent = 0;
  const turn = async (thread: string, folder: string) => {
    const before = await ended(thread);
    const id = `send-${++sent}`;
    await agent.call("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: id,
      threadId: thread,
      messageId: `m-${id}`,
      text: "Go.",
      attachments: [],
      modelSelection,
      dispatchMode: { type: "start_immediately" },
      createdBy: "user",
      creationSource: "web",
    });
    for (const deadline = Date.now() + 90_000; Date.now() < deadline; await sleep(100)) {
      if ((await ended(thread)) > before) break;
    }
    // Read at once: a turn that did not wait ends before the script does.
    const done = NodeFS.existsSync(NodePath.join(path(folder), "setup-done.ign"));
    const found = await projection(thread);
    return tidy({
      runs: found?.runs.map((each) => each.status),
      done,
      ran: ran(folder),
      errors: found?.turnItems
        .filter((item) => item.type === "error")
        .map((item) => ({
          title: item.title,
          message: item.failure?.message,
          code: item.failure?.code,
        })),
    });
  };
  const chat = async (name: string, folder = name) => {
    if (!NodeFS.existsSync(path(folder))) {
      git(repo, "worktree", "add", "-q", "-b", `wt/${folder}`, path(folder), "main");
    }
    await agent.call("orchestration.dispatchCommand", {
      type: "thread.create",
      createdBy: "user",
      creationSource: "web",
      commandId: `create-${name}`,
      threadId: name,
      projectId: "p1",
      title: name,
      modelSelection,
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: `wt/${folder}`,
      worktreePath: path(folder),
    });
  };
  const remove = (folder: string) => git(repo, "worktree", "remove", "--force", path(folder));

  try {
    // Two chats share one checkout: its setup runs once.
    await chat("first", "shared");
    await chat("second", "shared");
    remove("shared");
    seen["recreated, first turn"] = await turn("first", "shared");
    seen["the chat sharing it"] = await turn("second", "shared");

    await chat("failing");
    remove("failing");
    NodeFS.writeFileSync(`${log}.fail`, "");
    seen["setup fails"] = await turn("failing", "failing");
    NodeFS.rmSync(`${log}.fail`);
    seen["setup runs again"] = await turn("failing", "failing");

    // Git made the checkout; the submodules never came.
    await chat("half");
    const admin = git(path("half"), "rev-parse", "--absolute-git-dir");
    const mark = NodePath.join(admin, "ocean-submodules-pending");
    NodeFS.writeFileSync(mark, "");
    await turn("half", "half");
    seen["submodules finished"] = {
      file: NodeFS.existsSync(NodePath.join(path("half"), "dependency", "lib.txt")),
      marked: NodeFS.existsSync(mark),
    };

    await chat("terminal");
    remove("terminal");
    await agent.call("terminal.open", {
      threadId: "terminal",
      terminalId: "default",
      cwd: path("terminal"),
      worktreePath: path("terminal"),
      cols: 80,
      rows: 24,
    });
    await sleep(6_000);
    seen["brought back by a terminal"] = {
      folder: NodeFS.existsSync(NodePath.join(path("terminal"), "a.txt")),
      ran: ran("terminal"),
    };
    seen["its next turn"] = await turn("terminal", "terminal");

    // The branch is checked out in the project folder, so Git refuses.
    await chat("refused");
    remove("refused");
    git(repo, "checkout", "-q", "wt/refused");
    seen["cannot come back, on a turn"] = await turn("refused", "refused");
    const session = await agent.open(agent.tokenOf("main"));
    const reply = (await session.tool("ocean_thread_send", {
      threadId: "refused",
      message: "Again.",
      clientRequestId: "again",
    })) as { body: { result: { content: Array<{ text: string }> } } };
    // The answer is JSON inside a string; its folders are tidied once parsed.
    seen["cannot come back, on an agent's send"] = tidy(
      JSON.parse(reply.body.result.content[0]!.text),
    );
  } finally {
    if (process.env.DEBUG_CLEANUP) console.log(agent.server.output().slice(-3000));
    agent.socket.close();
    await agent.server.stop();
  }
  return seen;
}

const node = await side("node");
const rust = await side("rust");
NodeFS.writeFileSync(NodePath.join(run, "seen.json"), JSON.stringify({ node, rust }, null, 1));
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  const [left, right] = [JSON.stringify(node[name]), JSON.stringify(rust[name])];
  if (left === right) passed += 1;
  else {
    failed += 1;
    console.log(`DIFFER  ${name}\n  node=${left}\n  rust=${right}`);
  }
}
console.log(`Worktree recreation socket comparison: ${passed} passed, ${failed} failed.`);
process.exit(failed === 0 ? 0 : 1);
