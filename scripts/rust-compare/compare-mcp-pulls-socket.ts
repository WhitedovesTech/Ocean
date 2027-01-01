#!/usr/bin/env node
// The pull request tools on both servers, each over its own copy of the fake
// pull request world: what each answers and what it asks GitHub for.
//   node scripts/rust-compare/compare-mcp-pulls-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
import { actions, addFailingChecks } from "./ci-fixtures.ts";
import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { openAgent } from "./mcp-agent.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("mcp-pulls");
const { repository, finish, ghRules, apis, serverEnv } = workspace;
const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });

const fakes = (["node", "rust"] as const).map((kind) => {
  const world = createWorld();
  addFailingChecks(world);
  const fake = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    intercept: (request) => actions(request.method, request.url),
  });
  apis[kind] = fake.api;
  return fake;
});

ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

type Answer = { body: { result?: { structuredContent?: Record<string, any> } } };

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
    project: widgets,
    env: serverEnv(kind),
  });
  try {
    const idle = await agent.open();
    const live = await agent.open(agent.tokenOf("held"));
    const call = async (name: string, tool: string, args: Json, session = live) => {
      const answer = await session.tool(tool, args);
      const shown = workspace.normalise({ status: answer.status, body: answer.body });
      steps.push([name, agent.normalise(shown)]);
      return (answer as unknown as Answer).body.result?.structuredContent ?? {};
    };
    const listed = (await live.send("tools/list", {})) as unknown as {
      body: { result: { tools: Array<{ name: string }> } };
    };
    steps.push([
      "pull request tools offered on a forge project",
      listed.body.result.tools.map((tool) => tool.name).includes("pull_request_read"),
    ]);
    await call("branches", "ocean_worktree_list", {});
    await call("branches by name", "ocean_worktree_list", { query: "mai", limit: 1 });
    await call("branches of a thread there is not", "ocean_worktree_list", { threadId: "nope" });
    await call("list", "pull_request_list", {});
    await call("list closed", "pull_request_list", { state: "closed" });
    await call("list mine", "pull_request_list", { involvement: "authored", query: "widget" });
    const first = await call("list one", "pull_request_list", { limit: 1 });
    await call("list the next", "pull_request_list", { limit: 1, cursor: first.nextCursor ?? "" });
    await call("list with a bad cursor", "pull_request_list", { cursor: "nonsense" });
    await call("read with no branch PR", "pull_request_read", {});
    const read = await call("read", "pull_request_read", { number: 7 });
    const whole = await call("read every section", "pull_request_read", {
      number: 7,
      include: ["body", "checks", "threads", "comments", "diff", "artifacts"],
    });
    await call("read resolved threads too", "pull_request_read", {
      number: 7,
      include: ["threads"],
      includeResolved: true,
    });
    await call("read a closed one", "pull_request_read", { number: 10, include: ["comments"] });
    await call("read a missing one", "pull_request_read", { number: 999 });
    await call("read with a bad cursor", "pull_request_read", { number: 7, cursor: "e30" });
    await call("update nothing", "pull_request_update", { number: 7 });
    await call("update, no turn under way", "pull_request_update", { number: 7, title: "x" }, idle);
    await call("retitle", "pull_request_update", { number: 7, title: "New title", body: "Body" });
    await call("label", "pull_request_update", { number: 7, addLabels: ["enhancement"] });
    await call("unlabel", "pull_request_update", { number: 7, removeLabels: ["enhancement"] });
    await call("ask a reviewer", "pull_request_update", { number: 7, requestReviewers: ["hubot"] });
    await call("ask nobody", "pull_request_update", { number: 7, requestReviewers: ["nobody"] });
    await call("to draft", "pull_request_update", { number: 7, ready: false });
    await call("ready again", "pull_request_update", { number: 7, ready: true });
    await call("close", "pull_request_update", { number: 7, state: "closed" });
    await call("reopen", "pull_request_update", { number: 7, state: "open" });
    await call("respond with nothing", "pull_request_respond", { number: 7 });
    await call("resolve no thread", "pull_request_respond", {
      number: 7,
      body: "x",
      resolved: true,
    });
    await call("comment", "pull_request_respond", { number: 7, body: "Thanks." });
    const review = whole.conversation?.reviewThreads?.[0]?.id ?? "none";
    await call("reply and resolve", "pull_request_respond", {
      number: 7,
      reviewThreadId: review,
      body: "Done.",
      resolved: true,
    });
    await call("unresolve", "pull_request_respond", {
      number: 7,
      reviewThreadId: review,
      resolved: false,
    });
    await call("logs with no branch PR", "ci_logs", {});
    await call("logs", "ci_logs", { number: 7 });
    await call("their last two lines", "ci_logs", { number: 7, tailLines: 2 });
    await call("logs of a check that is not a job", "ci_logs", { number: 7, check: "Lint" });
    await call("logs of a check there is not", "ci_logs", { number: 7, check: "nope" });
    await call("rerun, no turn under way", "ci_rerun", { number: 7 }, idle);
    await call("rerun the failing checks", "ci_rerun", { number: 7 });
    await call("rerun one", "ci_rerun", { number: 7, check: "build" });

    await call("thread's pull requests, none", "list_thread_pull_requests", {});
    await call("unlink with none linked", "unlink_pull_requests", { states: ["closed"] });
    await call("link for the list", "link_pull_requests", {
      pullRequests: [{ number: 7 }, { number: 10 }, { number: 8 }],
    });
    // The host's status reaches the links in the background.
    await workspace.sleep(4_000);
    await call("thread's pull requests", "list_thread_pull_requests", {});
    await call("only the closed", "list_thread_pull_requests", { states: ["closed", "merged"] });
    await call("an empty filter", "list_thread_pull_requests", { states: [] });
    await call("past the end", "list_thread_pull_requests", { cursor: "~" });
    await call("of a thread there is not", "list_thread_pull_requests", { threadId: "nope" });
    await call("watch", "watch_pull_request", { number: 7 });
    await call("watch again until merged", "watch_pull_request", { number: 7, until: "merged" });
    await call("watch a closed one", "watch_pull_request", { number: 10 });
    await call("watch one there is not", "watch_pull_request", { number: 999 });
    await call("watch without a target", "watch_pull_request", {});
    await call("watch, no turn under way", "watch_pull_request", { number: 7 }, idle);
    await call("the watched in the list", "list_thread_pull_requests", {});
    await call("unwatch", "unwatch_pull_request", { number: 7 });
    await call("unwatch what is not watched", "unwatch_pull_request", { number: 8 });
    await call("unlink the closed", "unlink_pull_requests", { states: ["closed", "merged"] });
    await call("left after unlinking", "list_thread_pull_requests", {});

    await call("read a guide not yet written", "read_pull_request_guide", { number: 7 });
    await call("read a guide elsewhere", "read_pull_request_guide", {
      url: "https://github.com/other/place/pull/1",
    });
    await call("read a guide of no target", "read_pull_request_guide", {});
    // Writing one starts a model, so it is asked for with guides off.
    await call("write guides, switched off", "write_pull_request_guides", {
      pullRequests: [{ number: 7 }, { url: "https://github.com/other/place/pull/1" }, {}],
    });
    await call(
      "write guides, no turn under way",
      "write_pull_request_guides",
      {
        pullRequests: [{ number: 7 }],
      },
      idle,
    );

    await call("merge a moved head", "pull_request_merge", {
      number: 7,
      expectedHeadSha: "f".repeat(40),
    });
    await call("merge", "pull_request_merge", {
      number: 7,
      expectedHeadSha: read.headSha ?? "",
      method: "squash",
    });
    await call("read after merging", "pull_request_read", { number: 7 });
    return steps;
  } catch (error) {
    steps.push(["stopped", String(error).slice(0, 2_000)]);
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
const rust = await ask("rust");
node.push(["fake lacks", [...fakes[0]!.lacking].toSorted()]);
rust.push(["fake lacks", [...fakes[1]!.lacking].toSorted()]);
// The chats' own checkpoints, which the checkpoint comparisons cover.
finish("MCP pulls comparison", node, rust, {
  differs: {
    "branches of a thread there is not":
      "Rust links no environments, so it gives no hint about them",
    "of a thread there is not": "Rust links no environments, so it gives no hint about them",
  },
  known: [
    [
      /^git .*(refs\/ocean\/orchestration-v2|rev-parse|add -A|write-tree|commit-tree)/,
      "the chats' checkpoints",
    ],
    [
      /^request .*"operationName":"(PullRequestActivity|ReviewThreads|ReviewThreadComments|ReactorNames|PullRequestCommitStats)"/,
      "Rust reads the conversation as the app does; Node's agent read is lighter",
    ],
  ],
});
