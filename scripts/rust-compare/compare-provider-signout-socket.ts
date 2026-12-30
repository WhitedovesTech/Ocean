#!/usr/bin/env node
// Signs a provider out, and in, while chats on it are running, on both servers,
// and compares what became of each chat. Two instances share one saved sign-in
// and a third keeps its own, so its chat has to keep running. The agent is the
// scripted stand-in: no account and no network.
//
//   node scripts/rust-compare/compare-provider-signout-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { run, start, connect, outcomeOf, sleep, project } = openWorkspace("provider-signout");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const instance = (config: Json = {}) => ({
  driver: "codex",
  config: { binaryPath: fake, ...config },
});
const settings = JSON.stringify({
  enableProviderUpdateChecks: false,
  providers: { claudeAgent: { enabled: false } },
  providerInstances: {
    codex: instance(),
    sameSignIn: instance(),
    ownSignIn: instance({ homePath: NodePath.join(run, "own-codex-home") }),
  },
});

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

async function see(kind: Kind): Promise<Record<string, unknown>> {
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), settings);
  const server = await start(kind, 0);
  const seen: Record<string, unknown> = {};
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json) => {
      const reply = outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
      seen[name] = "success" in reply ? "accepted" : reply;
    };
    await call("project", "projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });

    interface Projection {
      readonly runs: ReadonlyArray<Json>;
      readonly turnItems: ReadonlyArray<Json>;
      readonly providerSessions: ReadonlyArray<Json>;
      readonly providerThreads: ReadonlyArray<Json>;
      readonly runtimeRequests?: ReadonlyArray<Json>;
    }
    const projection = async (threadId: string) =>
      (
        outcomeOf(
          await socket.call("orchestration.getThreadProjection", { threadId }),
          (value) => value,
        ) as { success?: Projection }
      ).success;
    const launch = async (threadId: string, instanceId: string, attempt: string) => {
      await call(`${threadId}: launch`, "orchestration.launchThread", {
        commandId: `launch-${threadId}`,
        threadId,
        projectId: "p1",
        title: "Chat",
        modelSelection: { instanceId, model: "gpt-6-luna" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: {
          messageId: `message-${attempt}`,
          text: "keep this turn open",
          attachments: [],
        },
      });
      for (let tries = 0; tries < 150; tries += 1) {
        const found = await projection(threadId);
        // The stand-in's text arrives last; a chat read before it would differ.
        const answered = found?.turnItems.some((item) => item.type === "assistant_message");
        if (found?.runs[0]?.status === "running" && answered) return;
        await sleep(200);
      }
    };
    /** What a chat holds, without ids, times or the program's own numbers. */
    const held = async (threadId: string) => {
      const found = await projection(threadId);
      if (found === undefined) return "missing";
      const pick = (rows: ReadonlyArray<Json> | undefined, ...keys: string[]) =>
        (rows ?? []).map((row) =>
          Object.fromEntries(
            keys.flatMap((key) => (row[key] === undefined ? [] : [[key, row[key]]])),
          ),
        );
      return {
        runs: pick(found.runs, "status", "failure"),
        items: pick(found.turnItems, "type", "status", "title", "text", "message", "failure"),
        sessions: pick(found.providerSessions, "providerInstanceId", "status", "lastError"),
        threads: pick(found.providerThreads, "providerInstanceId", "status"),
        requests: pick(found.runtimeRequests, "kind", "status"),
      };
    };
    /** Node ends the turns some seconds after it answers. */
    const ended = async (threadId: string) => {
      for (let tries = 0; tries < 150; tries += 1) {
        const found = await projection(threadId);
        if (found?.runs[0]?.status !== "running") break;
        await sleep(200);
      }
      await sleep(2_000);
    };
    const look = async (when: string, threads: ReadonlyArray<string>) => {
      for (const threadId of threads) seen[`${when}: ${threadId}`] = await held(threadId);
    };

    const threads = ["on-codex", "on-same-sign-in", "on-own-sign-in"];
    await launch("on-codex", "codex", "1");
    await launch("on-same-sign-in", "sameSignIn", "2");
    await launch("on-own-sign-in", "ownSignIn", "3");
    await look("running", threads);

    await call("sign out", "provider.auth.logout", { instanceId: "codex" });
    await ended("on-codex");
    await ended("on-same-sign-in");
    await look("after signing out", threads);

    // The stand-in cannot finish a sign-in, but sessions end before it is tried.
    await launch("again", "sameSignIn", "4");
    await call("sign in", "provider.auth.start", { instanceId: "codex", methodId: "apiKey" });
    await ended("again");
    await look("after signing in", ["again", "on-own-sign-in"]);
    socket.close();
    return seen;
  } finally {
    await server.stop();
  }
}

const node = await see("node");
const rust = await see("rust");
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failed += 1;
    console.log(
      `DIFFER  ${name}\n  node=${JSON.stringify(node[name])?.slice(0, 900)}\n  rust=${JSON.stringify(rust[name])?.slice(0, 900)}`,
    );
  }
}
console.log(`Provider sign-out socket comparison: ${passed} passed, ${failed} failed.`);
process.exitCode = failed === 0 ? 0 : 1;
