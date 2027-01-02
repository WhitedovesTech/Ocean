#!/usr/bin/env node
// `ocean_worktree_handoff` on the Node server and the Rust server: stand-in
// agents with a turn under way move their chat into a new worktree. Compares
// what the tool answers, what is stored, and what is on disk and in Git.
//
//   node scripts/rust-compare/compare-handoff-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("handoff");
const { run, sleep, args } = workspace;

NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  '[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[protocol "file"]\n\tallow = always\n',
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";

let commitSecond = 1_700_000_000;
function git(cwd: string, ...parts: Array<string>): string {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
    GIT_AUTHOR_DATE: `${commitSecond} +0000`,
    GIT_COMMITTER_DATE: `${commitSecond} +0000`,
  };
  const result = NodeChildProcess.spawnSync("git", parts, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) throw new Error(`git ${parts.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}
function commit(cwd: string, file: string, content: string) {
  commitSecond += 1;
  NodeFS.writeFileSync(NodePath.join(cwd, file), content);
  git(cwd, "add", "-A");
  git(cwd, "commit", "-q", "-m", file);
}

const work = NodePath.join(run, "work");
const at = (...parts: Array<string>) => NodePath.join(work, ...parts);
const repo = at("repo");
const worktrees = at("worktrees");

/** The same repository for each server: `main` behind its remote, and a branch in use. */
function seed() {
  commitSecond = 1_700_000_000;
  NodeFS.rmSync(work, { recursive: true, force: true });
  NodeFS.mkdirSync(repo, { recursive: true });
  git(repo, "init", "-q");
  commit(repo, "one.txt", "one\n");
  git(at(), "clone", "-q", "--bare", repo, "origin.git");
  git(repo, "remote", "add", "origin", at("origin.git"));
  git(repo, "fetch", "-q", "origin");
  git(at(), "clone", "-q", "origin.git", "other");
  commit(at("other"), "two.txt", "two\n");
  git(at("other"), "push", "-q", "origin", "main");
  git(repo, "branch", "spare");
  git(repo, "worktree", "add", "-q", at("taken"), "-b", "taken");
  // A folder that is no repository, holding two.
  for (const name of ["api", "web"]) {
    NodeFS.mkdirSync(at("many", name), { recursive: true });
    git(at("many", name), "init", "-q");
    commit(at("many", name), `${name}.txt`, `${name}\n`);
  }
  NodeFS.writeFileSync(
    NodePath.join(repo, ".git", "hooks", "post-checkout"),
    "#!/bin/sh\necho hook > hook-ran.txt\n",
    { mode: 0o755 },
  );
}

const HELD = "keep this turn open until stopped";

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  seed();
  const agent = await openAgent(workspace, kind, {
    project: repo,
    threads: ["idle"],
    held: ["full", "limited", "planning", "plain", "moved", "several"],
    settings: { worktreesDirectory: worktrees },
  });
  try {
    const record = (name: string, value: unknown) => {
      let text = JSON.stringify(value ?? null);
      for (const form of [run, run.replaceAll("\\", "/")]) {
        text = text.replaceAll(JSON.stringify(form).slice(1, -1), "<run>");
      }
      text = text.replace(/(mcp%3A|mcp:)[0-9a-f-]{36}/g, "$1<id>");
      steps.push([name, agent.normalise(JSON.parse(text))]);
    };
    await agent.call("projects.mutate", {
      type: "project.update",
      commandId: "scripts",
      projectId: "p1",
      scripts: [
        {
          id: "setup",
          name: "Setup",
          command: "echo ran > setup-ran.txt",
          icon: "play",
          runOnWorktreeCreate: true,
        },
      ],
    });
    await agent.call("projects.mutate", {
      type: "project.create",
      commandId: "many",
      projectId: "p2",
      title: "many",
      workspaceRoot: at("many"),
    });
    // Each chat is started when its turn comes, and holds that turn while it calls.
    const open = async (threadId: string, overrides: Json = {}) => {
      // A real agent reports the end of the turn the handoff stops.
      await agent.chat(threadId, {
        initialMessage: { messageId: `m-${threadId}`, text: HELD, attachments: [] },
        ...overrides,
      });
      sessions.set(threadId, await agent.open(agent.tokenOf(threadId)));
    };
    const sessions = new Map<string, Awaited<ReturnType<typeof agent.open>>>();
    const handoff = async (name: string, threadId: string, input: Json) => {
      const answer = await sessions.get(threadId)!.tool("ocean_worktree_handoff", input);
      const body = answer.body as {
        result?: { structuredContent?: unknown; content?: unknown; isError?: boolean };
        error?: unknown;
      };
      record(
        name,
        body.result === undefined
          ? { status: answer.status, error: body.error }
          : {
              error: body.result.isError,
              value: body.result.structuredContent ?? body.result.content,
            },
      );
      return (body.result?.structuredContent ?? {}) as { worktreePath?: string };
    };
    const state = async (name: string, threadId: string, worktreePath: string | undefined) => {
      await agent.settled(threadId);
      const seen = (await agent.call("orchestration.getThreadProjection", { threadId })) as {
        success: {
          thread: Json;
          runs: Array<Json>;
          messages: Array<Json>;
          turnItems: Array<Json>;
        };
      };
      const { thread, runs, messages } = seen.success;
      record(`${name}: stored`, {
        branch: thread.branch,
        worktreePath: thread.worktreePath,
        runs: runs.map((one) => one.status),
        // The first messages are each server's own wording of the same setup.
        messages: messages
          .filter((one) => one.role === "user")
          .map((one) => [one.createdBy, one.creationSource, one.text]),
      });
      if (worktreePath === undefined) return;
      // The setup script runs in a shell that takes a while to start.
      for (let tries = 0; tries < 300 && threadId === "full"; tries += 1) {
        if (NodeFS.existsSync(NodePath.join(worktreePath, "setup-ran.txt"))) break;
        await sleep(100);
      }
      if (threadId !== "full") await sleep(3000);
      record(`${name}: on disk`, {
        files: NodeFS.readdirSync(worktreePath).sort(),
        head: git(worktreePath, "log", "-1", "--format=%H %D"),
        worktrees: git(repo, "worktree", "list", "--porcelain"),
        branches: git(repo, "branch", "-vv"),
      });
    };

    sessions.set("idle", await agent.open(agent.tokenOf("idle")));
    await handoff("no turn under way", "idle", { branch: "idle" });
    await open("moved", {
      workspaceStrategy: { type: "existing_worktree", worktreePath: at("taken"), branch: "taken" },
    });
    await handoff("already in a worktree", "moved", { branch: "again" });
    await open("full");
    await handoff("a branch that exists", "full", { branch: "spare" });
    await handoff("a branch in use", "full", { branch: "taken" });
    await handoff("a base that is not there", "full", {
      branch: "nowhere",
      baseRef: "no-such-branch",
      startFromOrigin: false,
    });
    const full = await handoff("full access", "full", {
      branch: "handed-off",
      startFromOrigin: true,
      continuationPrompt: "  go on in the worktree ",
    });
    await state("full access", "full", full.worktreePath);
    await handoff("called again with the old turn's credential", "full", { branch: "twice" });

    await open("limited", { runtimeMode: "auto-accept-edits" });
    const limited = await handoff("below full access", "limited", {
      branch: "limited",
      startFromOrigin: false,
    });
    await state("below full access", "limited", limited.worktreePath);

    await open("planning", { interactionMode: "plan" });
    const planning = await handoff("from plan mode", "planning", {
      branch: "planning",
      baseRef: "spare",
      runSetupScript: false,
    });
    await state("from plan mode", "planning", planning.worktreePath);

    await open("plain");
    const plain = await handoff("without the setup script", "plain", {
      branch: "feature/plain",
      runSetupScript: false,
      startFromOrigin: false,
    });
    await state("without the setup script", "plain", plain.worktreePath);

    // The folder takes a worktree of every repository in it.
    await open("several", { projectId: "p2" });
    await handoff("several repositories, a branch name in use nowhere", "several", {
      branch: "together",
      startFromOrigin: false,
    }).then(async ({ worktreePath }) => {
      await state("several repositories", "several", undefined);
      if (worktreePath === undefined) return;
      record("several repositories: on disk", {
        files: NodeFS.readdirSync(worktreePath).sort(),
        branches: ["api", "web"].map((name) => [
          name,
          git(NodePath.join(worktreePath, name), "branch", "--show-current"),
          git(at("many", name), "worktree", "list", "--porcelain"),
        ]),
      });
    });

    record(
      "what each agent was started in",
      NodeFS.readFileSync(agent.log, "utf8")
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line) as { method?: string; params?: { cwd?: string } })
        .filter((entry) => entry.method === "thread/start" || entry.method === "thread/resume")
        .map((entry) => `${entry.method} ${entry.params?.cwd}`)
        .sort(),
    );
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
const rust = await ask("rust");
process.exitCode = compareSteps("handoff", node, rust, args.includes("--show")) ? 1 : 0;
