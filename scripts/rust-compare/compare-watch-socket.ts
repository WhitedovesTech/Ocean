#!/usr/bin/env node
// Watches pull requests from threads on the Node server and the Rust server,
// against a fake GitHub with a stand-in for the agent program, and compares
// what each thread is woken with, the watch each link keeps, and what each
// server asked of GitHub. Includes news found after a restart, one wake for two
// pull requests, a merge, a settled thread and a pull request that cannot be
// read.
//
//   node scripts/rust-compare/compare-watch-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { connection, createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("watch");
const { run, repository, seed, scenario, finish, ghRules, apis, sleep, stateDir } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets.git" });
await seed([["widgets", widgets]]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

/** Every time set while the comparison runs differs between the two sides. */
const began = Date.now();
const timeless = <T>(value: T): T =>
  JSON.parse(
    JSON.stringify(value ?? null).replace(
      /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z/g,
      (found) => (Date.parse(found) >= began - 60_000 ? "<now>" : found),
    ),
  ) as T;

/** The pull requests an aliased read names. */
const named = (variables: Json) =>
  Object.keys(variables).flatMap((key) => {
    const index = /^_(\d+)_number$/.exec(key)?.[1];
    return index === undefined
      ? []
      : [`${variables[`_${index}_owner`]}/${variables[`_${index}_name`]}#${variables[key]}`];
  });

type Pull = Json & {
  statusCheckRollup: { contexts: ReturnType<typeof connection> };
  comments: ReturnType<typeof connection>;
  updatedAt: string;
};

const results = {} as Record<Kind, Array<[string, unknown]>>;
/** What a fake was asked for and does not hold, which would skew both sides alike. */
const holes = new Set<string>();
// How often the status sync reads a pull request depends on whether its own pass
// or the watch's goes first: Node itself reads one once or twice after a restart
// from run to run. So each step compares which were read, the whole run that
// Rust read them no more often, and compare-pull-sync-socket counts them.
const statusReads = { node: 0, rust: 0 };
const isStatusRead = (operation: string) => operation.startsWith("PullRequestSummary");

for (const kind of ["node", "rust"] as const) {
  const world = createWorld();
  const github = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
  });
  apis[kind] = github.api;

  if (kind === "rust") {
    // The Rust server makes its state folder itself and refuses one in use. It
    // copies the seeded database only while it has none, so this start takes it.
    const seeded = ["--db", NodePath.join(run, "seed-db", "statev2.sqlite")];
    const env = { PATH: `${workspace.shim};${process.env.PATH}`, GIT_ALLOW_PROTOCOL: "file" };
    await (await workspace.start(kind, 0, seeded, env)).stop();
  }
  NodeFS.mkdirSync(stateDir(kind), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(stateDir(kind), "settings.json"), settings);

  const pull = (number: number) =>
    world.repositories.get("acme/widgets")!.prs.get(number) as unknown as Pull;
  const nodes = (read: ReturnType<typeof connection>) => read({}).nodes as Json[];
  const comment = (number: number, id: string, body: string) => {
    const pr = pull(number);
    const before = nodes(pull(7).comments);
    const at = new Date().toISOString();
    pr.comments = connection([
      ...nodes(pr.comments),
      world.known({
        ...before[0]!,
        id,
        body,
        createdAt: at,
        url: `${String(pr.url)}#${id}`,
      } as Json & {
        id: string;
      }),
    ]);
    pr.updatedAt = at;
  };
  const failCheck = (number: number, name: string) => {
    const rollup = pull(number).statusCheckRollup;
    const checks = nodes(rollup.contexts);
    rollup.contexts = world.contexts([...checks, { ...checks[0]!, name, conclusion: "FAILURE" }]);
    pull(number).updatedAt = new Date().toISOString();
  };

  const collected: Array<[string, unknown]> = [];
  let seen = 0;

  const phase = async (steps: (tools: ReturnType<typeof toolsFor>) => Promise<void>) => {
    collected.push(
      ...(await scenario(kind, async ({ socket, record }) => steps(toolsFor(socket, record)))),
    );
  };

  function toolsFor(
    socket: Parameters<Parameters<typeof scenario>[1]>[0]["socket"],
    record: (name: string, value: unknown) => void,
  ) {
    const dispatch = async (label: string, command: Json) => {
      const reply = (await socket.call("orchestration.dispatchCommand", command)) as {
        exit?: { _tag?: string };
      };
      record(label, reply.exit?._tag);
    };
    const projection = async (threadId: string) =>
      (
        workspace.outcomeOf(
          await socket.call("orchestration.getThreadProjection", { threadId }),
          (value) => value,
        ) as {
          success?: { thread: { pullRequests?: Json[] }; runs: Json[]; turnItems?: Json[] };
        }
      ).success;
    // Read where each server stores them: Node leaves a finished wake out of the
    // projection a client asks for.
    const wakes = async (threadId: string) => {
      const database = new NodeSqlite.DatabaseSync(
        NodePath.join(stateDir(kind), "statev2.sqlite"),
        { readOnly: true },
      );
      try {
        return database
          .prepare(
            `SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ? ORDER BY created_at, message_id`,
          )
          .all(threadId)
          .map((row) => JSON.parse(row.payload_json as string) as Json)
          .filter((message) => message.role === "user");
      } finally {
        database.close();
      }
    };
    /** What the thread's timeline shows for them. */
    const notices = async (threadId: string) =>
      ((await projection(threadId))?.turnItems ?? []).filter(
        (item) => item.type === "notification",
      );
    const links = async (threadId: string) =>
      (await projection(threadId))?.thread.pullRequests ?? [];
    const until = async (done: () => Promise<boolean>) => {
      const deadline = Date.now() + 25_000;
      while (!(await done()) && Date.now() < deadline) await sleep(200);
    };
    /** A wake starts a run, and some commands are refused while one goes. */
    const idle = async (threadId: string) =>
      until(async () =>
        ((await projection(threadId))?.runs ?? []).every(
          (one) => !["queued", "preparing", "starting", "running"].includes(one.status as string),
        ),
      );
    /** What each thread was told and watches now, and what was asked. */
    const state = async (label: string, threads: ReadonlyArray<string>) => {
      // What follows a stored change has happened by now.
      await sleep(1_500);
      for (const threadId of threads) {
        await idle(threadId);
        record(
          `${label}: ${threadId} was told`,
          timeless(
            (await wakes(threadId)).map(
              ({
                id: _id,
                threadId: _thread,
                runId: _run,
                nodeId: _node,
                updatedAt: _updated,
                ...rest
              }) => rest,
            ),
          ),
        );
        record(
          `${label}: ${threadId} timeline`,
          timeless(
            (await notices(threadId)).map(
              ({
                id: _id,
                threadId: _thread,
                runId: _run,
                nodeId: _node,
                providerThreadId: _provider,
                ordinal: _ordinal,
                updatedAt: _updated,
                startedAt: _started,
                completedAt: _completed,
                messageId: _message,
                ...rest
              }) => rest,
            ),
          ),
        );
        record(
          `${label}: ${threadId} watches`,
          timeless(
            (await links(threadId))
              .map((link) => ({
                number: link.number,
                source: link.source,
                watch: link.watch,
                endedWatch: link.endedWatch,
              }))
              .toSorted((left, right) => Number(left.number) - Number(right.number)),
          ),
        );
      }
      const since = github.log.slice(seen);
      seen = github.log.length;
      const asked: string[] = [];
      const status = new Set<string>();
      for (const exchange of since) {
        const operation = exchange.operationName?.replace(/\d+$/, "") ?? exchange.url;
        const aliased = named((exchange.variables ?? {}) as Json);
        if (isStatusRead(operation)) {
          statusReads[kind] += aliased.length;
          for (const one of aliased) status.add(one);
        } else if (aliased.length > 0) {
          // Which of them share a request depends on when each arrives.
          asked.push(...aliased.map((one) => `${operation} ${one}`));
        } else {
          asked.push(
            JSON.stringify([exchange.method, operation, workspace.normalise(exchange.variables)]),
          );
        }
      }
      record(`${label}: asked of GitHub`, timeless(asked.toSorted()));
      record(`${label}: statuses read`, [...status].toSorted());
    };
    const thread = (threadId: string) =>
      dispatch(`make ${threadId}`, {
        type: "thread.create",
        commandId: `create-${threadId}`,
        threadId,
        projectId: "widgets",
        title: threadId,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
    const watch = (threadId: string, number: number) =>
      dispatch(`watch ${number} from ${threadId}`, {
        type: "thread.pull-request.watch",
        commandId: `watch-${threadId}-${number}`,
        threadId,
        host: "github.com",
        repository: "acme/widgets",
        number,
        watching: true,
        link: { url: `https://github.com/acme/widgets/pull/${number}`, source: "manual" },
      });
    const watching = (threadId: string, number: number) =>
      until(async () =>
        (await links(threadId)).some(
          (link) =>
            link.number === number && typeof (link.watch as Json | undefined)?.headSha === "string",
        ),
      );
    const told = (threadId: string, count: number) =>
      until(async () => (await wakes(threadId)).length >= count);
    return { dispatch, thread, watch, watching, told, until, idle, links, state };
  }

  await phase(async ({ thread, watch, watching, told, state }) => {
    await sleep(2_000);
    seen = github.log.length;
    await thread("one");
    await watch("one", 7);
    await watching("one", 7);
    await state("a first watch", ["one"]);
    comment(7, "IC_new", "Please rename this.");
    failCheck(7, "test");
    await thread("two");
    await watch("two", 7);
    await told("one", 1);
    await watching("two", 7);
    await state("a comment and a failed check", ["one", "two"]);
    await thread("pair");
    await watch("pair", 7);
    await watching("pair", 7);
    await watch("pair", 8);
    await watching("pair", 8);
    await state("one thread watching two", ["pair"]);
  });

  comment(7, "IC_late", "Still open while the server was off.");
  comment(8, "IC_late_8", "And this one.");
  seen = github.log.length;

  await phase(async ({ dispatch, thread, watch, watching, told, until, idle, links, state }) => {
    await told("pair", 1);
    await state("news found after a restart", ["one", "two", "pair"]);

    await idle("two");
    await dispatch("settle two", {
      type: "thread.settle",
      commandId: "settle-two",
      threadId: "two",
    });
    Object.assign(pull(7), { mergeable: "CONFLICTING", updatedAt: new Date().toISOString() });
    await thread("three");
    await watch("three", 7);
    await watching("three", 7);
    await state("a conflict, with a thread settled", ["one", "two", "three"]);

    const at = new Date().toISOString();
    Object.assign(pull(7), {
      state: "MERGED",
      mergeable: "UNKNOWN",
      mergedAt: at,
      closedAt: at,
      updatedAt: at,
      mergeCommit: { oid: "c".repeat(40) },
    });
    await thread("four");
    await watch("four", 7);
    await until(async () =>
      (await links("four")).some((link) => link.number === 7 && link.watch === undefined),
    );
    await state("a merge", ["one", "three", "pair", "four"]);

    // Each new watch reads it once more, up to the limit.
    const failing = Array.from({ length: 8 }, (_, index) => `missing${index}`);
    for (const threadId of failing) {
      await thread(threadId);
      await watch(threadId, 999);
      await sleep(700);
    }
    await told(failing[0]!, 1);
    await state("one that cannot be read", [failing[0]!, failing[7]!]);
  });

  results[kind] = collected;
  for (const hole of [...github.lacking, ...github.unexpected]) holes.add(`${kind}: ${hole}`);
}

finish("Pull request watching", results.node, results.rust, {
  known: [
    [
      /^git .*(checkpoints|commit-tree|write-tree|add -A|rev-parse|diff --numstat)/,
      "the turns a wake starts are checkpointed with other Git commands; compare-turns covers them",
    ],
    [
      /^gh (\t|.*GH_DEBUG=\w|[^\t]*(config|auth)[^\t]*(config|auth))/,
      "two stand-in calls wrote their log lines at once",
    ],
    [
      /^request .*"operationName":"PullRequest(SummaryWithStacks|WatchFingerprint)"/,
      "which reads share a request depends on when each is asked for; the steps compare them per pull request",
    ],
  ],
});
for (const hole of holes) console.log(`FAIL the fake GitHub lacks ${hole}`);
if (holes.size > 0) process.exitCode = 1;
console.log(`Statuses read: node=${statusReads.node} rust=${statusReads.rust}.`);
if (statusReads.rust > statusReads.node) {
  console.log("FAIL Rust read statuses more often than Node");
  process.exitCode = 1;
}
