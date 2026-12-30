#!/usr/bin/env node
// Launches threads that need a workspace prepared (new worktrees, setup
// scripts, refusals) on the Node server and the Rust server, one after the
// other on a rebuilt copy of the same repositories at the same paths, and
// compares replies, setup progress, what was stored and what is on disk.
//
//   node scripts/rust-compare/compare-launch-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("launch");

const work = NodePath.join(run, "work");
NodeFS.writeFileSync(
  NodePath.join(run, "gitconfig"),
  "[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n",
);
process.env.GIT_CONFIG_GLOBAL = NodePath.join(run, "gitconfig");
process.env.GIT_CONFIG_NOSYSTEM = "1";
process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");
delete process.env.GH_TOKEN;
delete process.env.GITHUB_TOKEN;

const fake = NodePath.join(run, "codex.cmd");
// Answers the one-shot branch name request too; the turn itself is the recorded one.
NodeFS.writeFileSync(
  NodePath.join(run, "codex.mjs"),
  `import * as fs from "node:fs";
const args = process.argv.slice(2);
if (args.includes("mcp")) {
  if (fs.existsSync(${JSON.stringify(NodePath.join(run, "naming-fails"))})) process.exit(1);
  process.stdout.write("[]");
} else if (args.includes("exec")) {
  let prompt = "";
  for await (const chunk of process.stdin) prompt += chunk;
  const wanted = /Name it ([^.]*)\\./.exec(prompt)?.[1] ?? "unnamed";
  const out = args[args.indexOf("--output-last-message") + 1];
  fs.writeFileSync(out, JSON.stringify({ branch: wanted, title: "A title", needsRefinement: false }));
} else {
  await import(${JSON.stringify(`file:///${NodePath.join(import.meta.dirname, "fake-codex.mjs").replaceAll("\\", "/")}`)});
}
`,
);
NodeFS.writeFileSync(fake, `@echo off\r\nnode "${NodePath.join(run, "codex.mjs")}" %*\r\n`);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

let commitSecond = 1_700_000_000;
function git(cwd: string, ...gitArgs: string[]): string {
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Compare",
    GIT_AUTHOR_EMAIL: "compare@example.invalid",
    GIT_COMMITTER_NAME: "Compare",
    GIT_COMMITTER_EMAIL: "compare@example.invalid",
    GIT_AUTHOR_DATE: `${commitSecond} +0000`,
    GIT_COMMITTER_DATE: `${commitSecond} +0000`,
  };
  const result = NodeChildProcess.spawnSync("git", gitArgs, { cwd, env, encoding: "utf8" });
  if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}
function commit(cwd: string, message: string, file: string, content: string) {
  NodeFS.writeFileSync(NodePath.join(cwd, file), content);
  git(cwd, "add", "-A");
  git(cwd, "commit", "-m", message);
}

const at = (...parts: string[]) => NodePath.join(work, ...parts);

function seed() {
  commitSecond = 1_700_000_000;
  const source = at("source");
  NodeFS.mkdirSync(source, { recursive: true });
  git(source, "init");
  commit(source, "one", "file.txt", "one\n");
  git(work, "clone", "--bare", source, at("origin.git"));
  const repo = at("repo");
  git(work, "clone", at("origin.git"), repo);
  git(repo, "branch", "taken");
  git(repo, "branch", "nest/inner");
  // The remote moves on after the clone.
  commitSecond += 100;
  commit(source, "two", "file.txt", "two\n");
  git(source, "push", at("origin.git"), "main");
  NodeFS.mkdirSync(at("plain"));
}

const defaultDir = (kind: Kind) =>
  kind === "node" ? NodePath.join(run, "node", "worktrees") : NodePath.join(run, "worktrees");

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(work, { recursive: true });
  seed();
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0)).stop();
    NodeFS.writeFileSync(NodePath.join(run, "rust-state", "settings.json"), settings);
  }
  const steps: Array<[string, unknown]> = [];
  const ids = new Map<string, string>();
  const spellings = (folder: string) => [
    folder.replaceAll("\\", "\\\\"),
    folder.replaceAll("\\", "/"),
    folder,
  ];
  const normalise = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null, (key, part: unknown) =>
      key === "cause" || key === "traceId"
        ? undefined
        : part !== null && typeof part === "object" && !Array.isArray(part)
          ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)))
          : part,
    );
    for (const [folder, name] of [
      [defaultDir(kind), "<worktrees>"],
      [run, "<run>"],
    ] as const) {
      for (const spelling of spellings(folder)) text = text.replaceAll(spelling, name);
    }
    return JSON.parse(
      text
        .replaceAll(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, "<time>")
        .replaceAll(/ocean([/-])[0-9a-f]{8}-[0-9a-f]{16}/g, "<temporary folder>")
        .replaceAll(/ocean[/-][0-9a-f]{8}(?![0-9a-f])/g, "<temporary branch>")
        .replaceAll(/<temporary branch>-[0-9a-f]{16}/g, "<temporary folder>")
        // Custom naming leaves the temporary branch as its random token alone.
        .replaceAll(/(?<![0-9a-f-])[0-9a-f]{8}-[0-9a-f]{16}(?![0-9a-f-])/g, "<temporary folder>")
        .replaceAll(/"[0-9a-f]{8}"/g, '"<temporary branch>"')
        .replaceAll(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) => {
          if (!ids.has(id)) ids.set(id, `<id ${ids.size + 1}>`);
          return ids.get(id)!;
        }),
    );
  };
  const record = (name: string, value: unknown) => steps.push([name, normalise(value)]);
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const result = outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
      if (name !== "") record(name, result.failure === "Die" ? { failure: "Die" } : result);
      return result;
    };
    const project = (id: string, root: string) =>
      call("", "projects.mutate", {
        type: "project.create",
        commandId: `c-${id}`,
        projectId: id,
        title: id,
        workspaceRoot: root,
      });
    await project("repo", at("repo"));
    await project("plain", at("plain"));

    /** Waits until the setup ends and returns its last snapshot. */
    const setupOf = async (threadId: string) => {
      const id = socket.send("subscribeWorktreeSetup", { threadId, includeProjectCheck: true });
      const events = await socket.until(
        id,
        (queue) =>
          queue.some((event) => {
            const phase = (event as Json | null)?.phase;
            return phase !== undefined && phase !== "running";
          }),
        `${kind} ${threadId} setup`,
      );
      const last = events.findLast((event) => event !== null) as Json;
      const { sequence: _sequence, attemptId: _attemptId, stages, ...rest } = last;
      return {
        ...rest,
        // The terminal redraws the typed command in pieces, and the script's
        // first line can share one, at different places on each side. So only
        // the line that always stands alone is compared.
        stages: (stages as Json[]).map(({ percent: _percent, tail, ...stage }) => ({
          ...stage,
          tail: (tail as string[]).filter((line) => line === "output-2"),
        })),
      };
    };

    /** The thread's stored state, once its run (if any) has settled. */
    const stored = async (threadId: string) => {
      const deadline = Date.now() + 60_000;
      for (;;) {
        const reply = await call("", "orchestration.getThreadProjection", { threadId });
        const projection = reply.success as {
          thread: Json;
          runs: Json[];
          turnItems: Json[];
        };
        const busy = projection.runs.some((entry) =>
          ["preparing", "starting", "running", "queued"].includes(entry.status as string),
        );
        if (!busy || Date.now() > deadline) {
          return {
            branch: projection.thread.branch,
            worktreePath: projection.thread.worktreePath,
            runs: projection.runs.map((entry) => entry.status),
            items: projection.turnItems
              .filter((item) =>
                ["command_execution", "error", "system_notice"].includes(item.type as string),
              )
              .map((item) => [
                item.type,
                item.title,
                item.status,
                item.outputOmitted ??
                  item.output ??
                  item.message ??
                  (item.failure as Json | undefined)?.message,
              ]),
          };
        }
        await sleep(100);
      }
    };

    let count = 0;
    const launch = async (
      name: string,
      strategy: Json,
      options: { project?: string; message?: string; setup?: boolean } = {},
    ) => {
      count++;
      const threadId = `thread:launch-${count}`;
      const payload: Json = {
        commandId: `launch-${count}`,
        threadId,
        projectId: options.project ?? "repo",
        title: name,
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "approval-required",
        interactionMode: "default",
        workspaceStrategy: strategy,
        creationSource: "web",
        ...(options.message === undefined
          ? {}
          : {
              initialMessage: {
                messageId: `message:launch-${count}`,
                text: options.message,
                attachments: [],
              },
            }),
      };
      const reply = await call("", "orchestration.launchThread", payload);
      const success = reply.success as { resumed?: boolean } | undefined;
      record(
        `${name}: reply`,
        success === undefined ? reply : { launched: true, resumed: success.resumed },
      );
      if (success === undefined) return payload;
      if (options.setup !== false) record(`${name}: setup`, await setupOf(threadId));
      record(`${name}: stored`, await stored(threadId));
      return payload;
    };
    const worktree = (more: Json = {}) => ({ type: "worktree", baseRef: "main", ...more });

    await launch("named branch", worktree({ branch: "feature/one" }));
    const first = await launch("temporary branch", worktree());
    await launch("from origin", worktree({ branch: "fresh", startFromOrigin: true }));
    await launch("branch with a message", worktree({ branch: "talk" }), { message: "Say hello." });
    await launch("temporary with a message", worktree(), {
      message: "Name it Add Search Box!. Add a search box.",
    });
    await launch("name already taken", worktree(), {
      message: "Name it Add Search Box!. Once more.",
    });
    await launch("name under a branch", worktree(), { message: "Name it taken/child. Go." });
    await launch("name with accents", worktree(), { message: "Name it Łódź / Straße 'fix'. Go." });
    await call("", "server.updateSettings", { patch: { branchNamingMode: "semantic" } });
    await launch("semantic name", worktree(), { message: "Name it feat/add-thing. Go." });
    await call("", "server.updateSettings", { patch: { branchNamingMode: "custom" } });
    await launch("custom name", worktree(), { message: "Name it  Team/MyThing-9. Go." });
    await call("", "server.updateSettings", { patch: { branchNamingMode: "static" } });
    NodeFS.writeFileSync(NodePath.join(run, "naming-fails"), "");
    await launch("naming fails", worktree(), { message: "Name it nothing. Go." });
    NodeFS.rmSync(NodePath.join(run, "naming-fails"));
    await launch("no base", { type: "worktree", branch: "nobase" });
    await launch("unknown base", worktree({ baseRef: "nothing", branch: "x" }));
    await launch("branch taken", worktree({ branch: "taken" }));
    await launch("branch conflict", worktree({ branch: "nest" }));
    await launch("plain folder", worktree(), { project: "plain", setup: false });
    await launch("parent of temporary names", worktree({ branch: "ocean/0a0a0a0a" }));
    record(
      "repeat of the temporary launch",
      await (async () => {
        const reply = await call("", "orchestration.launchThread", first);
        const success = reply.success as { resumed?: boolean } | undefined;
        return success === undefined ? reply : { resumed: success.resumed };
      })(),
    );

    const script = (command: string, more: Json = {}) =>
      call("", "server.updateSettings", {
        patch: {
          defaultProjectScripts: [
            {
              id: "setup",
              name: "Setup",
              command,
              icon: "play",
              runOnWorktreeCreate: true,
              ...more,
            },
          ],
        },
      });
    await script(
      'Set-Content -Path made.txt -Value "$env:OCEAN_PROJECT_ROOT|$env:OCEAN_WORKTREE_PATH"; Write-Output output-1; Write-Output output-2',
      { async: false },
    );
    await launch("setup waited for", worktree({ branch: "waited" }), { message: "Go." });
    await launch(
      "setup in an existing worktree",
      {
        type: "existing_worktree",
        worktreePath: at("repo"),
      },
      { setup: false, message: "Go." },
    );
    await script("Write-Output later", {});
    await launch("setup not waited for", worktree({ branch: "later" }), { message: "Go." });
    await script("cmd /c exit 3", { async: false });
    await launch("setup failed", worktree({ branch: "failed" }), { message: "Go." });
    await script("cmd /c exit 3", {});
    await launch("setup failed after the agent", worktree({ branch: "failed-later" }), {
      message: "Go.",
    });
    await script("Start-Sleep -Seconds 60", { async: false });
    count++;
    const cancelled = `thread:launch-${count}`;
    await call("", "orchestration.launchThread", {
      commandId: `launch-${count}`,
      threadId: cancelled,
      projectId: "repo",
      title: "cancelled",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      workspaceStrategy: worktree({ branch: "cancelled" }),
      creationSource: "web",
      initialMessage: { messageId: "message:cancelled", text: "Go.", attachments: [] },
    });
    const watching = socket.send("subscribeWorktreeSetup", { threadId: cancelled });
    await socket.until(
      watching,
      (queue) => queue.some((event) => ((event as Json | null)?.setupScript ?? null) !== null),
      "setup script start",
    );
    await call("cancel", "worktreeSetup.cancel", { threadId: cancelled });
    record("cancelled: setup", await setupOf(cancelled));
    record("cancelled: stored", await stored(cancelled));
    await call("cancel again", "worktreeSetup.cancel", { threadId: cancelled });
    await call("cancel nothing", "worktreeSetup.cancel", { threadId: "thread:none" });

    await sleep(500);
    record(
      "worktrees",
      git(at("repo"), "worktree", "list", "--porcelain")
        .trim()
        .split("\n\n")
        .map((block) =>
          normalise(block.replaceAll(defaultDir(kind).replaceAll("\\", "/"), "<worktrees>")),
        )
        .toSorted(),
    );
    record(
      "branches",
      git(at("repo"), "branch", "--list", "--format=%(refname:short) %(objectname:short)")
        .trim()
        .split("\n")
        .map((line) => line.replace(/^ocean[/-][0-9a-f]{8}/, "<temporary branch>"))
        .toSorted(),
    );
    record(
      "made by setup",
      NodeFS.readdirSync(NodePath.join(defaultDir(kind), "repo"))
        .flatMap((folder) => {
          const made = NodePath.join(defaultDir(kind), "repo", folder, "made.txt");
          return NodeFS.existsSync(made) ? [NodeFS.readFileSync(made, "utf8").trim()] : [];
        })
        .toSorted(),
    );
    socket.close();
  } finally {
    await server.stop();
  }
  await moveAside(kind);
  return steps;
}

/** The next side gets the same repositories at the same paths. */
async function moveAside(kind: Kind) {
  for (let attempt = 0; ; attempt++) {
    try {
      NodeFS.renameSync(work, `${work}-${kind}`);
      return;
    } catch (error) {
      // A program the server started can outlive it for a moment.
      if (attempt === 100) throw error;
      await sleep(200);
    }
  }
}

const node = await scenario("node");
const rust = await scenario("rust");
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const [name, expected] = node[index] ?? ["missing", null];
  const actual = rust[index]?.[1] ?? null;
  if (JSON.stringify(expected) === JSON.stringify(actual)) {
    console.log(
      args.includes("--show") ? `PASS ${name} ${JSON.stringify(actual)}` : `PASS ${name}`,
    );
  } else {
    failed++;
    console.log(
      `FAIL ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}
console.log(`\nLaunch comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
