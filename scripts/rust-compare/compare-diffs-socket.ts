#!/usr/bin/env node
// Runs the same turns on the Node server and the Rust server, one after the
// other in a rebuilt copy of the same repository, with a stand-in agent that
// changes files during each turn, and compares the turn and thread diffs.
//
//   node scripts/rust-compare/compare-diffs-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf } = openWorkspace("diffs");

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

// What the stand-in agent does to the folder while its next turn runs.
const edits = NodePath.join(run, "edits.mjs");
NodeFS.writeFileSync(
  NodePath.join(run, "codex.mjs"),
  `import * as fs from "node:fs";
if (!process.argv.includes("exec") && !process.argv.includes("mcp")) {
  process.stdin.on("data", (chunk) => {
    if (!String(chunk).includes('"turn/start"') || !fs.existsSync(${JSON.stringify(edits)})) return;
    const source = fs.readFileSync(${JSON.stringify(edits)}, "utf8");
    fs.rmSync(${JSON.stringify(edits)});
    new Function("fs", "require", source)(fs, process.getBuiltinModule);
  });
}
await import(${JSON.stringify(`file:///${NodePath.join(import.meta.dirname, "fake-codex.mjs").replaceAll("\\", "/")}`)});
`,
);
const fake = NodePath.join(run, "codex.cmd");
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
function write(file: string, content: string | Buffer) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
}
const at = (...parts: string[]) => NodePath.join(work, ...parts);
const inRepo = (name: string) => JSON.stringify(at("repo", name));

const lines = (prefix: string, count: number) =>
  Array.from({ length: count }, (_, index) => `${prefix} ${index}`).join("\n") + "\n";

function seed() {
  const source = at("source");
  write(NodePath.join(source, "a.txt"), "one\ntwo\nthree\n");
  write(NodePath.join(source, "b.txt"), "doomed\n");
  write(NodePath.join(source, "moved.txt"), lines("move", 20));
  write(NodePath.join(source, "spaced.txt"), "indent\n");
  git(source, "init");
  git(source, "add", "-A");
  git(source, "commit", "-m", "one");
  git(work, "clone", "--bare", source, at("origin.git"));
  git(work, "clone", at("origin.git"), at("repo"));
  git(at("repo"), "config", "user.name", "Compare");
  git(at("repo"), "config", "user.email", "compare@example.invalid");
  // The remote moves on; a later turn pulls it.
  write(NodePath.join(source, "remote.txt"), "from elsewhere\n");
  git(source, "add", "-A");
  git(source, "commit", "-m", "elsewhere");
  git(source, "push", at("origin.git"), "main");
}

async function scenario(kind: Kind) {
  NodeFS.mkdirSync(work, { recursive: true });
  commitSecond = 1_700_000_000;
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
  const record = (name: string, value: unknown) =>
    steps.push([
      name,
      JSON.parse(
        JSON.stringify(value ?? null, (_key, part: unknown) =>
          part !== null && typeof part === "object" && !Array.isArray(part)
            ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)))
            : part,
        ),
      ),
    ]);
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const result = outcomeOf(await socket.call(tag, payload), (value) => value) as Json & {
        error?: Json;
      };
      if (result.error) delete result.error.cause;
      record(name, result.failure === "Die" ? { failure: "Die" } : result);
      return result;
    };
    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "c-repo",
      projectId: "repo",
      title: "repo",
      workspaceRoot: at("repo"),
    });
    const settled = async (turns: number) => {
      const deadline = Date.now() + 90_000;
      for (;;) {
        const reply = await socket.call("orchestration.getThreadProjection", {
          threadId: "thread:diffs",
        });
        const projection = (reply.exit as { value: { runs: Json[]; checkpoints: Json[] } }).value;
        const done =
          projection.runs.filter((entry) => entry.status === "completed").length === turns &&
          projection.checkpoints.filter((entry) => entry.appRunOrdinal !== null).length >= turns;
        if (done) return;
        if (Date.now() > deadline)
          throw new Error(`turn ${turns}: ${JSON.stringify(projection.runs)}`);
        await sleep(200);
      }
    };
    const turn = async (number: number, source: string) => {
      NodeFS.writeFileSync(edits, source);
      if (number === 1) {
        await socket.call("orchestration.launchThread", {
          commandId: "c-launch",
          threadId: "thread:diffs",
          projectId: "repo",
          title: "diffs",
          modelSelection: { instanceId: "codex", model: "gpt-5.4" },
          runtimeMode: "full-access",
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
          creationSource: "web",
          initialMessage: { messageId: "message:1", text: "Go.", attachments: [] },
        });
      } else {
        await socket.call("orchestration.dispatchCommand", {
          type: "message.dispatch",
          commandId: `c-turn-${number}`,
          threadId: "thread:diffs",
          messageId: `message:${number}`,
          text: "Go.",
          attachments: [],
          modelSelection: { instanceId: "codex", model: "gpt-5.4" },
          dispatchMode: { type: "start_immediately" },
          createdBy: "user",
          creationSource: "web",
        });
      }
      await settled(number);
    };
    const diffs = async (label: string, from: number, to: number, more: Json = {}) =>
      call(`${label} ${from}-${to}`, "orchestration.getTurnDiff", {
        threadId: "thread:diffs",
        fromTurnCount: from,
        toTurnCount: to,
        ...more,
      });

    await turn(
      1,
      `fs.writeFileSync(${inRepo("a.txt")}, "one\\nTWO\\nthree\\nfour\\n");
fs.rmSync(${inRepo("b.txt")});
fs.renameSync(${inRepo("moved.txt")}, ${inRepo("renamed.txt")});
fs.writeFileSync(${inRepo("image.png")}, "looks like text\\n");
fs.writeFileSync(${inRepo("spaced.txt")}, "    indent\\n");
fs.writeFileSync(${inRepo("new dir-é.txt")}, "new\\n");`,
    );
    await diffs("first turn", 0, 1);
    await diffs("first turn with whitespace", 0, 1, { ignoreWhitespace: false });
    // A turn that pulls: what arrived is not its work.
    await turn(
      2,
      `const cp = require("node:child_process");
cp.execFileSync("git", ["stash", "-u"], { cwd: ${JSON.stringify(at("repo"))} });
cp.execFileSync("git", ["pull", "--quiet", "--ff-only"], { cwd: ${JSON.stringify(at("repo"))} });
cp.execFileSync("git", ["stash", "pop", "--quiet"], { cwd: ${JSON.stringify(at("repo"))} });
fs.writeFileSync(${inRepo("own.txt")}, "mine\\n");`,
    );
    await diffs("pulling turn", 1, 2);
    await diffs("both turns", 0, 2);
    await turn(
      3,
      `fs.writeFileSync(${inRepo("huge.txt")}, "x".repeat(99) .concat("\\n").repeat(120000));`,
    );
    const huge = await socket.call("orchestration.getTurnDiff", {
      threadId: "thread:diffs",
      fromTurnCount: 2,
      toTurnCount: 3,
    });
    const hugeDiff = ((huge.exit as { value?: { diff: string } }).value?.diff ?? "") as string;
    record("huge diff", [hugeDiff.length, hugeDiff.slice(0, 200), hugeDiff.slice(-200)]);
    await diffs("same turn", 2, 2);
    await diffs("past the end", 1, 9);
    await diffs("from a later turn", 2, 1);
    await call("unknown thread", "orchestration.getTurnDiff", {
      threadId: "thread:none",
      fromTurnCount: 0,
      toTurnCount: 1,
    });
    await call("whole thread", "orchestration.getFullThreadDiff", {
      threadId: "thread:diffs",
      toTurnCount: 2,
    });
    await call("whole thread at zero", "orchestration.getFullThreadDiff", {
      threadId: "thread:diffs",
      toTurnCount: 0,
    });
    await call("whole thread past the end", "orchestration.getFullThreadDiff", {
      threadId: "thread:diffs",
      toTurnCount: 8,
    });
    socket.close();
  } finally {
    await server.stop();
  }
  for (let attempt = 0; ; attempt++) {
    try {
      NodeFS.renameSync(work, `${work}-${kind}`);
      break;
    } catch (error) {
      // A program the server started can outlive it for a moment.
      if (attempt === 100) throw error;
      await sleep(200);
    }
  }
  return steps;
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
console.log(`\nDiff comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
