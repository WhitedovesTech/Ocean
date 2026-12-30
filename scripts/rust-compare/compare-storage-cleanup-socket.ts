#!/usr/bin/env node
// Lets the Node server and the Rust server delete old files and reports, over
// their real sockets, from the same files in a temporary home of each, and
// compares the reports and what is left. A step fails when the two differ, and
// also when either deleted something it had to keep. The one difference meant
// is named: Rust keeps the snapshots of deleted chats.
//
//   node scripts/rust-compare/compare-storage-cleanup-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, sleep, run, args, outcomeOf, restrictedCookie } =
  openWorkspace("storage-cleanup");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});

const work = NodePath.join(run, "work");
const git = (cwd: string, ...gitArgs: string[]) =>
  NodeChildProcess.execFileSync(
    "git",
    ["-c", "user.name=Compare", "-c", "user.email=compare@example.invalid", ...gitArgs],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  );
function write(file: string, content = "x".repeat(20_000)) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content);
}
const twoDaysAgo = new Date(Date.now() - 2 * 86_400_000);
/** A file the rules of one day call old. */
function old(file: string) {
  write(file);
  NodeFS.utimesSync(file, twoDaysAgo, twoDaysAgo);
}

interface Check {
  readonly name: string;
  readonly value: unknown;
  /** What the value is when nothing that had to stay was deleted. */
  readonly safe?: unknown;
}

async function side(kind: Kind) {
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  const repo = NodePath.join(work, kind, "repo");
  const outside = NodePath.join(work, kind, "outside");
  write(NodePath.join(repo, "a.txt"), "one\n");
  git(repo, "init", "-q");
  git(repo, "add", "-A");
  git(repo, "commit", "-q", "-m", "one");
  if (kind === "node") {
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0)).stop();
    NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  }
  const checks: Check[] = [];
  const check = (name: string, value: unknown, safe?: unknown) =>
    checks.push(safe === undefined ? { name, value } : { name, value, safe });
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    /** Times differ by side, and key order says nothing. */
    const plain = (key: string, part: unknown) => {
      if (key === "cause") return undefined;
      if (key.endsWith("At")) return typeof part;
      if (part === null || typeof part !== "object" || Array.isArray(part)) return part;
      return Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => a.localeCompare(b)));
    };
    const tidy = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, plain)
          .replaceAll(JSON.stringify(state).slice(1, -1), "<state>")
          .replaceAll(state.replaceAll("\\", "/"), "<state>"),
      );
    const reply = async (tag: string, payload: Json) =>
      outcomeOf(await socket.call(tag, payload), (value) => value) as Json;

    // Every report the stream sends, the empty one before the first pass included.
    const stream = socket.send("server.getStorageCleanupReport", {});
    const passes = () =>
      socket.events(stream).filter((event) => event !== null && "trigger" in event);
    const nextPass = async (seen: number, wait = 60_000) => {
      for (const deadline = Date.now() + wait; passes().length <= seen; await sleep(100)) {
        if (Date.now() > deadline) return null;
      }
      // One change can be noticed twice; let a second pass finish too.
      await sleep(2_000);
      return passes()[seen]!;
    };
    check("the pass at the start, with every rule off", tidy(await nextPass(0)));

    await socket.call("projects.mutate", {
      type: "project.create",
      commandId: "c-project",
      projectId: "repo",
      title: "repo",
      workspaceRoot: repo,
    });
    const projection = async (threadId: string) => {
      const found = await socket.call("orchestration.getThreadProjection", { threadId });
      return (found.exit as { value?: { runs: Json[] } }).value;
    };
    const chat = async (threadId: string) => {
      await socket.call("orchestration.launchThread", {
        commandId: `c-${threadId}`,
        threadId,
        projectId: "repo",
        title: threadId,
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        creationSource: "web",
        initialMessage: { messageId: `m-${threadId}`, text: "Go.", attachments: [] },
      });
      for (const deadline = Date.now() + 90_000; ; await sleep(200)) {
        const found = await projection(threadId);
        if (found?.runs.some((entry) => entry.status === "completed")) return;
        if (Date.now() > deadline) throw new Error(`${threadId} never finished`);
      }
    };
    await chat("thread:gone");
    await chat("thread:kept");
    await sleep(3_000);
    const snapshots = () =>
      git(repo, "for-each-ref", "--format=%(refname)", "refs/ocean").split("\n").filter(Boolean)
        .length;
    const before = snapshots();
    check("both chats have snapshots", before > 0, true);
    await reply("orchestration.dispatchCommand", {
      type: "thread.delete",
      commandId: "c-delete",
      threadId: "thread:gone",
    });
    await sleep(3_000);

    const artifacts = NodePath.join(state, "browser-artifacts");
    const logs = NodePath.join(state, "logs");
    write(NodePath.join(outside, "precious.txt"));
    NodeFS.utimesSync(NodePath.join(outside, "precious.txt"), twoDaysAgo, twoDaysAgo);
    old(NodePath.join(outside, "linked.bin"));
    /** Path below the state folder, and whether the rules let it go. */
    const files: Array<[name: string, goes: boolean, age: "old" | "new"]> = [
      ["browser-artifacts/old.png", true, "old"],
      ["browser-artifacts/new.png", false, "new"],
      // Artifacts are not looked for in folders.
      ["browser-artifacts/folder/old.png", false, "old"],
      ["logs/plain.log", false, "old"],
      ["logs/rotated.log.1", true, "old"],
      ["logs/trace.ndjson.2", true, "old"],
      ["logs/young.log.1", false, "new"],
      ["logs/not-a-log.txt.1", false, "old"],
      ["logs/deep/inner.log.3", true, "old"],
      ["logs/provider/events.thread-gone.log", true, "old"],
      ["logs/provider/events.thread-kept.log", false, "old"],
      ["logs/provider/events.thread-never.log", false, "old"],
    ];
    const seed = () => {
      for (const [name, , age] of files) {
        const file = NodePath.join(state, name);
        if (age === "old") old(file);
        else write(file);
      }
    };
    const left = () =>
      Object.fromEntries(
        files.map(([name]) => [name, NodeFS.existsSync(NodePath.join(state, name))]),
      );
    const expected = Object.fromEntries(files.map(([name, goes]) => [name, !goes]));
    seed();
    // A second name for the same bytes: removing one gives nothing back.
    NodeFS.linkSync(NodePath.join(outside, "linked.bin"), NodePath.join(artifacts, "linked.bin"));
    for (const folder of [artifacts, logs]) {
      NodeFS.symlinkSync(outside, NodePath.join(folder, "junction"), "junction");
    }
    const outsideKept = () => NodeFS.readdirSync(outside).toSorted((a, b) => a.localeCompare(b));
    const outsideBefore = outsideKept();

    let seen = passes().length;
    await reply("server.updateSettings", {
      patch: { storageCleanup: { browserArtifactsAfterDays: 1, logsAfterDays: 1 } },
    });
    check("the pass after the rules were turned on", tidy(await nextPass(seen)));
    check("what it left", left(), expected);
    check("what a junction points at is untouched", outsideKept(), outsideBefore);

    seed();
    check("run now", tidy(await reply("server.runStorageCleanup", {})));
    check("what running it left", left(), expected);
    check("run now with nothing old", tidy(await reply("server.runStorageCleanup", {})));

    // A file that may not be deleted: reported, and nothing else is stopped.
    const stuck = NodePath.join(artifacts, "old.png");
    for (const name of NodeFS.readdirSync(artifacts)) {
      if (name !== "folder") NodeFS.rmSync(NodePath.join(artifacts, name), { recursive: true });
    }
    old(stuck);
    old(NodePath.join(logs, "rotated.log.1"));
    const user = process.env.USERNAME!;
    const acl = (...values: string[]) =>
      NodeChildProcess.execFileSync("icacls", values, { stdio: "ignore" });
    acl(stuck, "/deny", `${user}:(D)`);
    acl(artifacts, "/deny", `${user}:(DC)`);
    try {
      check(
        "run with a file that cannot be deleted",
        tidy(await reply("server.runStorageCleanup", {})),
      );
      check("it stays", NodeFS.existsSync(stuck), true);
    } finally {
      acl(artifacts, "/remove:d", user);
      acl(stuck, "/remove:d", user);
    }

    const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    check(
      "running it without the permission",
      tidy(outcomeOf(await reader.call("server.runStorageCleanup", {}), (value) => value)),
    );
    reader.close();

    check("snapshots of the deleted chat", snapshots() < before ? "deleted" : "kept");
    socket.close();
  } finally {
    if (args.includes("--log")) console.log(server.output().slice(-4000));
    await server.stop();
  }
  return checks;
}

const node = await side("node");
const rust = await side("rust");
/** Meant to differ: what each side answers. */
const differs: Record<string, [node: string, rust: string]> = {
  "snapshots of the deleted chat": ["deleted", "kept"],
};
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const expected = node[index] ?? { name: "missing", value: null };
  const actual = rust[index]?.value ?? null;
  const json = (value: unknown) => JSON.stringify(value);
  const lost = (value: unknown) => "safe" in expected && json(value) !== json(expected.safe);
  const meant = differs[expected.name];
  const same = meant
    ? expected.value === meant[0] && actual === meant[1]
    : json(expected.value) === json(actual) && !lost(actual);
  if (same) {
    console.log(
      meant
        ? `KNOWN DIFFERENCE ${expected.name}: the owner keeps every snapshot, Node deletes them`
        : `PASS ${expected.name}${args.includes("--show") ? ` ${json(actual)}` : ""}`,
    );
  } else {
    failed++;
    console.log(
      `FAIL ${expected.name}\n  node=${json(expected.value)}${lost(expected.value) ? " (deleted what had to stay)" : ""}\n  rust=${json(actual)}${lost(actual) ? " (deleted what had to stay)" : ""}`,
    );
  }
}
console.log(`\nStorage cleanup comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
