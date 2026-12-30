#!/usr/bin/env node
// The project and launch tools of Ocean's MCP server, asked the same things on
// the Node server and the Rust server, by stand-in agents, over folders and
// repositories made for the run.
//
//   node scripts/rust-compare/compare-mcp-projects-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-projects");
const { run, args } = workspace;

// The identity the named projects' first commits are made with.
NodeFS.writeFileSync(
  NodePath.join(run, "home", ".gitconfig"),
  "[user]\n\tname = Probe\n\temail = probe@example.invalid\n[init]\n\tdefaultBranch = main\n",
);

function git(cwd: string, ...parts: Array<string>) {
  NodeChildProcess.execFileSync("git", parts, {
    cwd,
    stdio: "ignore",
    env: {
      ...process.env,
      HOME: NodePath.join(run, "home"),
      USERPROFILE: NodePath.join(run, "home"),
      GIT_CONFIG_NOSYSTEM: "1",
    },
  });
}

/** A repository with one commit on `main` and a branch `feature/one`. */
function repository(path: string) {
  NodeFS.mkdirSync(path, { recursive: true });
  git(path, "init", "-b", "main");
  NodeFS.writeFileSync(NodePath.join(path, "README.md"), "# one\n");
  git(path, "add", "-A");
  git(path, "commit", "-m", "one");
  git(path, "branch", "feature/one");
}
repository(NodePath.join(run, "source"));

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const own = NodePath.join(run, `${kind}-own`);
  NodeFS.mkdirSync(own, { recursive: true });
  const repo = NodePath.join(own, "repo");
  repository(repo);
  const plain = NodePath.join(own, "plain");
  NodeFS.mkdirSync(plain);
  NodeFS.writeFileSync(NodePath.join(plain, "keep.txt"), "kept\n");
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
    settings: { threadGroupsEnabled: true },
  });
  // Folders differ between the servers only where each keeps its own state.
  const home = kind === "node" ? NodePath.join(run, "node") : run;
  const places: Array<[string, string]> = [
    [own, "<own>"],
    [NodePath.join(home, "projects"), "<named>"],
    [NodePath.join(home, "scratch"), "<scratch>"],
    [NodePath.join(home, "worktrees"), "<worktrees>"],
    [run, "<run>"],
  ];
  const scrubText = (text: string) => {
    let out = text;
    for (const [from, to] of places) {
      for (const form of [from, from.replaceAll("\\", "/")]) {
        out = out.replaceAll(JSON.stringify(form).slice(1, -1), to).replaceAll(form, to);
      }
    }
    return (
      out
        .replace(/mcp:launch:[0-9a-f]{64}/g, "mcp:launch:<key>")
        .replace(/(mcp:)[0-9a-f]{8}-[0-9a-f-]{27}/g, "$1<id>")
        .replace(/(ocean-thread:\/\/v2\/)[^/]+\//g, "$1<environment>/")
        .replace(/(environment )[0-9a-f-]{36}/g, "$1<environment>")
        // The run id of a keyed launch holds the hash of the credential and key.
        .replace(/(launch%3A)[0-9a-f]+/g, "$1<key>")
        // A worktree's folder ends in a hash of its repository's path.
        .replace(/(<worktrees>[\\/]+repo[\\/]+[a-z-]+-)[0-9a-f]{16}/g, "$1<hash>")
        // A scratch folder ends in the last of its thread's id.
        .replace(/(<scratch>[\\/]+\d{4}-\d\d-\d\d-[a-z-]+-)[0-9a-f]{8}/g, "$1<id>")
        .replace(/\d{4}-\d\d-\d\d-(?=[a-z])/g, "<date>-")
    );
  };
  const scrub = (value: unknown): unknown => {
    if (typeof value === "string") return scrubText(value);
    if (Array.isArray(value)) return value.map(scrub);
    if (value && typeof value === "object") {
      return Object.fromEntries(Object.entries(value).map(([key, one]) => [key, scrub(one)]));
    }
    return value;
  };
  try {
    const live = await agent.open(agent.tokenOf("held"));
    const idle = await agent.open(agent.tokenOf("main"));
    const call = async (name: string, tool: string, input: object, session: typeof live = live) => {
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
              : {
                  error: result.isError,
                  value: result.structuredContent ?? result.content,
                },
          ),
        ),
      ]);
      return (result?.structuredContent ?? {}) as Record<string, unknown>;
    };
    await projects(agent, call, { live, idle, own, repo, plain, steps });
    await environment(call, { live, idle, own, repo, plain, steps });
    await launches(agent, call, { live, idle, own, repo, plain, steps });
    return steps;
  } finally {
    await agent.close();
  }
}

type Session = Awaited<ReturnType<Agent["open"]>>;
type Call = (
  name: string,
  tool: string,
  input: object,
  session?: Session,
) => Promise<Record<string, unknown>>;
interface World {
  readonly live: Session;
  readonly idle: Session;
  readonly own: string;
  readonly repo: string;
  readonly plain: string;
  readonly steps: Array<[string, unknown]>;
}

async function projects(agent: Agent, call: Call, world: World) {
  const { idle, own, repo, plain } = world;
  const there = "00000000-0000-4000-8000-000000000000";
  const id = (value: Record<string, unknown>) => String(value.id);
  await call("list", "ocean_project_list", {});
  await call("list with no turn under way", "ocean_project_list", {}, idle);
  await call("list with a bad limit", "ocean_project_list", { limit: 0 });
  await call("read", "ocean_project_read", { projectId: "p1" });
  await call("read an unknown project", "ocean_project_read", { projectId: "nope" });
  await call("read on another machine", "ocean_project_read", {
    projectId: "p1",
    environmentId: there,
  });
  await call("create on another machine", "ocean_project_create", {
    title: "far",
    environmentId: there,
  });
  await call("create with no turn under way", "ocean_project_create", { title: "x" }, idle);

  const made = await call("create", "ocean_project_create", {
    title: "  The repo ",
    workspaceRoot: repo,
    scripts: [{ id: "t", name: "Test", command: "true", icon: "test", runOnWorktreeCreate: false }],
  });
  await call("create the same folder again", "ocean_project_create", {
    title: "again",
    workspaceRoot: repo,
  });
  await call("create a missing folder", "ocean_project_create", {
    title: "missing",
    workspaceRoot: NodePath.join(own, "missing"),
  });
  const added = await call("create a folder that is made", "ocean_project_create", {
    title: "made",
    workspaceRoot: NodePath.join(own, "made"),
    createWorkspaceRootIfMissing: true,
  });
  await call("create with a default model", "ocean_project_create", {
    title: "model",
    workspaceRoot: plain,
    defaultModelSelection: { instanceId: "codex", model: "gpt-6-luna" },
  });
  const kept = await call("create a plain folder", "ocean_project_create", {
    title: "plain",
    workspaceRoot: plain,
    defaultModelSelection: null,
  });
  await call("create from a title with scripts", "ocean_project_create", {
    title: "x",
    scripts: [{ id: "t", name: "Test", command: "true", icon: "test", runOnWorktreeCreate: false }],
  });
  await call("create from a title", "ocean_project_create", { title: "My New App!" });
  await call("create from a title again", "ocean_project_create", { title: "My New App!" });

  await call("update nothing", "ocean_project_update", { projectId: id(made) });
  await call("update", "ocean_project_update", {
    projectId: id(made),
    title: "Renamed",
    autoPull: true,
    pinned: true,
    defaultThreadEnvMode: "worktree",
    defaultModelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    projectIcon: { kind: "emoji", emoji: "x" },
  });
  await call("update clearing", "ocean_project_update", {
    projectId: id(made),
    title: null,
    defaultModelSelection: null,
    projectIcon: null,
    defaultThreadEnvMode: null,
    pinned: false,
  });
  await call("update to a taken folder", "ocean_project_update", {
    projectId: id(made),
    workspaceRoot: plain,
  });
  await call("update an unknown project", "ocean_project_update", {
    projectId: "nope",
    title: "x",
  });
  await call("list after", "ocean_project_list", { limit: 3, cursor: 1 });

  await call("delete a project with threads", "ocean_project_delete", { projectId: "p1" });
  await call("delete an unknown project", "ocean_project_delete", { projectId: "nope" });
  await call(
    "delete with no turn under way",
    "ocean_project_delete",
    { projectId: id(added) },
    idle,
  );
  await call("delete", "ocean_project_delete", { projectId: id(kept) });
  world.steps.push([
    "the deleted project's folder is untouched",
    NodeFS.readFileSync(NodePath.join(plain, "keep.txt"), "utf8"),
  ]);
  await call("delete forced", "ocean_project_delete", { projectId: id(added), force: true });
  world.steps.push(["the made folder stays", NodeFS.existsSync(NodePath.join(own, "made"))]);
  await call("list after deleting", "ocean_project_list", {});

  const source = NodePath.join(run, "source");
  await call("clone", "ocean_project_clone", {
    remoteUrl: source,
    destinationPath: NodePath.join(own, "clone"),
  });
  world.steps.push([
    "the clone is there",
    NodeFS.existsSync(NodePath.join(own, "clone", "README.md")),
  ]);
  await call("clone into a folder with files", "ocean_project_clone", {
    remoteUrl: source,
    destinationPath: plain,
  });
  await call("clone without a source", "ocean_project_clone", {
    destinationPath: NodePath.join(own, "nothing"),
  });
}

async function environment(call: Call, world: World) {
  const { idle } = world;
  // Rust reads no machine load; Node's own field for it is left out of both.
  const read = async (name: string) => {
    const before = world.steps.length;
    await call(name, "ocean_environment_read", {});
    const value = (world.steps[before]![1] as { value?: { machine?: unknown } }).value;
    delete value?.machine;
  };
  await read("read the environment");
  const prefer = (name: string, input: object, session?: Session) =>
    call(`preferences ${name}`, "ocean_environment_preferences_update", input, session);
  await prefer("with no turn under way", { environmentName: "x" }, idle);
  await prefer("changed", {
    environmentName: "Probe machine",
    defaultThreadEnvMode: "worktree",
    newWorktreesStartFromOrigin: true,
    enableProviderUpdateChecks: false,
    backgroundActivity: { profile: "balanced" },
    sourceControlWritingStyle: {
      mode: "custom",
      followChangeRequestTemplates: false,
      customInstructions: `x${"\u{1F469}\u200D\u{1F4BB}".repeat(2_000)}`,
    },
  });
  await read("read the environment changed");
  await prefer("cleared", {
    environmentName: "",
    defaultThreadEnvMode: "local",
    sourceControlWritingStyle: { mode: "repo_conventions", customInstructions: "" },
  });

  const servers = (name: string, input: object = {}) =>
    call(`mcp servers ${name}`, "ocean_mcp_servers_read", input);
  const save = (name: string, input: object, session?: Session) =>
    call(`mcp server ${name}`, "ocean_mcp_server_update", input, session);
  // A port nothing answers on: saving one must not need it.
  const url = "http://127.0.0.1:9/mcp";
  await servers("none");
  await save("with no turn under way", { name: "a", server: null }, idle);
  await save("with neither", { name: "a", server: {} });
  await save("with both", { name: "a", server: { command: "x", url } });
  await save("headers on a command", { name: "a", server: { command: "x", headers: {} } });
  await save("args on an address", { name: "a", server: { url, args: [] } });
  await save("oauth on a command", {
    name: "a",
    server: { command: "x", oauth: { clientId: "c" } },
  });
  await save("keeping a secret never held", {
    name: "a",
    server: { command: "x", env: { KEY: { stored: true } } },
  });
  await save("a command", {
    name: "tools",
    server: { command: "node", args: ["a.js"], env: { KEY: "${PROBE_KEY}" } },
  });
  await save("an address", {
    name: "site",
    server: { url, headers: { Authorization: "Bearer ${PROBE_KEY}" }, oauth: { clientId: "c" } },
  });
  await save("switched off", { name: "site", server: { url, enabled: false } });
  await servers("saved");
  await servers("of a project", { projectId: "p1" });
  await servers("of an unknown project", { projectId: "nope" });
  await save("switched for a project", {
    name: "tools",
    projectId: "p1",
    server: { enabled: false },
  });
  await save("switching one that is not there", {
    name: "gone",
    projectId: "p1",
    server: { enabled: false },
  });
  await save("values without a command", { name: "tools", projectId: "p1", server: { env: {} } });
  await save("of a project's own", {
    name: "own",
    projectId: "p1",
    server: { command: "node", args: [] },
  });
  await servers("of the project after", { projectId: "p1" });
  await save("removed from the project", { name: "own", projectId: "p1", server: null });
  await save("removed", { name: "site", server: null });
  await save("removed too", { name: "tools", server: null });
  await servers("at the end");
}

async function launches(agent: Agent, call: Call, world: World) {
  const { idle, own, repo } = world;
  const here = (await call("the repo project", "ocean_project_list", {})) as {
    projects?: Array<{ id: string; workspaceRoot: string }>;
  };
  const project = here.projects?.find((one) => one.workspaceRoot === repo)?.id ?? "nope";
  const launch = async (name: string, input: object, session?: Session) => {
    const result = await call(`launch ${name}`, "ocean_thread_launch", input, session);
    // The turn it started ends, and its checkpoint is taken, before the next.
    if (typeof result.threadId === "string") await agent.settled(result.threadId);
    return result;
  };
  const read = (name: string, result: Record<string, unknown>) =>
    call(`the thread ${name} launched`, "ocean_thread_read", {
      threadId: String(result.threadId),
    });

  await launch("with no turn under way", { title: "x" }, idle);
  await launch("an idle thread", { title: "\n Idle one \nrest" });
  const sent = await launch("with a message", { title: "Sent", message: "go" });
  await read("with a message", sent);
  await launch("a blank message", { title: "Blank", message: "  " });
  const keyed = { title: "Keyed", message: "go", clientRequestId: "key 1" };
  await launch("with a key", keyed);
  await launch("with the same key again", { ...keyed, title: "Keyed again" });
  await launch("the same key in another project", { ...keyed, projectId: project });
  await launch("a title to generate without text", { title: "g", generateTitle: true });
  await launch("in an unknown project", { title: "x", projectId: "nope" });
  await launch("an unlisted model", {
    title: "x",
    modelSelection: { instanceId: "codex", model: "gpt-nothing" },
  });
  await launch("an unknown option", {
    title: "x",
    modelSelection: {
      instanceId: "codex",
      model: "gpt-6-luna",
      options: [{ id: "nothing", value: "x" }],
    },
  });
  await launch("on a disabled provider", {
    title: "x",
    modelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-5" },
  });
  await launch("scratch with a project", { title: "x", scratch: true, projectId: project });
  const scratch = await launch("scratch", { title: "Loose", scratch: true });
  await read("in scratch", scratch);
  await launch("a narrower mode", {
    title: "Narrow",
    runtimeMode: "approval-required",
    interactionMode: "plan",
  });
  await launch("a review thread for no pull request", {
    title: "x",
    reviewPullRequest: "https://example.invalid/nothing",
  });

  const worktree = (name: string, strategy: object, extra: object = {}) =>
    launch(name, {
      title: name,
      projectId: project,
      message: "go",
      workspaceStrategy: { type: "worktree", ...strategy },
      ...extra,
    });
  await worktree("a base that is not there", { baseRef: "nowhere" });
  await worktree("a branch that exists", { baseRef: "main", branch: "feature/one" });
  await worktree("a branch under one", { baseRef: "main", branch: "feature/one/deeper" });
  await launch("a worktree of a plain folder", {
    title: "x",
    workspaceStrategy: { type: "worktree", baseRef: "main" },
  });
  const branched = await worktree("a new worktree", {
    baseRef: "main",
    branch: "feature/two",
    startFromOrigin: false,
  });
  // Until its worktree is made and the turn in it is over.
  const deadline = Date.now() + 60_000;
  for (;;) {
    const projection = (await agent.call("orchestration.getThreadProjection", {
      threadId: String(branched.threadId),
    })) as { success?: { runs: Array<{ status: string }> } };
    const status = projection.success?.runs[0]?.status;
    if (status === "completed" || status === "failed" || Date.now() > deadline) break;
    await workspace.sleep(250);
  }
  await read("in a worktree", branched);
  await launch("a folder that is no worktree", {
    title: "x",
    projectId: project,
    workspaceStrategy: { type: "existing_worktree", worktreePath: own },
  });
  await launch("the checkout as a worktree", {
    title: "Bound",
    projectId: project,
    workspaceStrategy: { type: "existing_worktree", worktreePath: repo, branch: "main" },
  });
  await launch("on the root branch", {
    title: "Root",
    projectId: project,
    workspaceStrategy: { type: "root" },
  });
  await call("threads after launching", "ocean_thread_list", { allProjects: true });

  await agent.chat("held-auto", { runtimeMode: "auto" });
  const limited = await agent.open(agent.tokenOf("held-auto"));
  await launch("from a finished limited chat", { title: "x" }, limited);
}

/** A live chat that may not do everything. */
async function limits(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, { threads: ["base"], held: ["limited"] });
  try {
    await agent.chat("limited", { runtimeMode: "auto", interactionMode: "plan" });
    const session = await agent.open(agent.tokenOf("limited"));
    const call = async (name: string, tool: string, input: object) => {
      const answer = await session.tool(tool, input as never);
      const result = (answer.body as { result: Record<string, unknown> }).result;
      steps.push([name, agent.normalise(result.isError === true ? result.content : "answered")]);
    };
    await call("limited: create", "ocean_project_create", { title: "x" });
    await call("limited: update", "ocean_project_update", { projectId: "p1", title: "x" });
    await call("limited: delete", "ocean_project_delete", { projectId: "p1" });
    await call("limited: clone", "ocean_project_clone", { destinationPath: "x" });
    await call("limited: read", "ocean_project_read", { projectId: "p1" });
    await call("limited: preferences", "ocean_environment_preferences_update", {});
    await call("limited: mcp server", "ocean_mcp_server_update", { name: "a", server: null });
    await call("limited: mcp servers", "ocean_mcp_servers_read", {});
    await call("limited: a broader mode", "ocean_thread_launch", {
      title: "x",
      runtimeMode: "full-access",
    });
    await call("limited: a broader interaction", "ocean_thread_launch", {
      title: "x",
      interactionMode: "default",
    });
    await call("limited: its own modes", "ocean_thread_launch", { title: "x" });
    await workspace.sleep(1_000);
    return steps;
  } finally {
    await agent.close();
  }
}

/**
 * Which chats' launches run the project's setup script: the project's own code
 * runs for an agent only from a chat that may do anything.
 */
async function setupScripts(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const repo = NodePath.join(run, `${kind}-scripted`);
  repository(repo);
  const agent = await openAgent(workspace, kind, {
    threads: ["base"],
    held: ["careful", "trusted"],
  });
  try {
    await agent.call("projects.mutate", {
      type: "project.create",
      commandId: "scripted",
      projectId: "scripted",
      title: "scripted",
      workspaceRoot: repo,
      scripts: [
        {
          id: "mark",
          name: "Mark",
          command: `node -e "require('fs').writeFileSync('ran.txt','x')"`,
          icon: "configure",
          runOnWorktreeCreate: true,
          async: false,
        },
      ],
    });
    for (const [chat, runtimeMode] of [
      ["trusted", "full-access"],
      ["careful", "approval-required"],
    ] as const) {
      await agent.chat(chat, { runtimeMode });
      const session = await agent.open(agent.tokenOf(chat));
      const answer = await session.tool("ocean_thread_launch", {
        title: chat,
        projectId: "scripted",
        message: "go",
        workspaceStrategy: { type: "worktree", baseRef: "main" },
      } as never);
      const threadId = (answer.body as { result?: { structuredContent?: { threadId?: string } } })
        .result?.structuredContent?.threadId;
      let thread: { worktreePath?: string | null } | undefined;
      let status: string | undefined;
      const deadline = Date.now() + 60_000;
      while (threadId && status !== "completed" && status !== "failed" && Date.now() < deadline) {
        await workspace.sleep(250);
        const projection = (await agent.call("orchestration.getThreadProjection", {
          threadId,
        })) as {
          success?: { thread: { worktreePath?: string | null }; runs: Array<{ status: string }> };
        };
        thread = projection.success?.thread;
        status = projection.success?.runs[0]?.status;
      }
      steps.push([
        `setup script of a launch from a ${runtimeMode} chat`,
        {
          status: status ?? null,
          ran: thread?.worktreePath
            ? NodeFS.existsSync(NodePath.join(thread.worktreePath, "ran.txt"))
            : null,
        },
      ]);
    }
    return steps;
  } finally {
    await agent.close();
  }
}

const answers = async (kind: Kind) => [
  ...(await ask(kind)),
  ...(await limits(kind)),
  ...(await setupScripts(kind)),
];
const node = await answers("node");
if (args.includes("--node-only")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 1500));
  process.exit(0);
}
// Each server starts over: the folders of one must not meet the other's.
const rust = await answers("rust");
if (args.includes("--show-node")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 900));
}
const failed = compareSteps("MCP projects", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
