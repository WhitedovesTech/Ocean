#!/usr/bin/env node
// `pull_request_create` in a repository with a push hook, for a chat below full
// access: the question the person is asked, and that the hook runs only once
// they approve it. Asked the same way on the Node server and the Rust server.
// The hook records that it ran and fails, so no pull request host is needed.
//
//   node scripts/rust-compare/compare-mcp-push-hooks-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { openAgent } from "./mcp-agent.ts";
import { compareSteps } from "./steps.ts";

const workspace = openGithubWorkspace("mcp-push-hooks");
const { run, args, git, repository, ghRules, serverEnv, sleep } = workspace;

const folder = NodePath.join(run, "repos", "hooked");
const remote = NodePath.join(run, "repos", "hooked.git");
const ran = NodePath.join(run, "repos", "hook-ran");

/** The same repository for each server, so the hooks' digest is the same. */
function prepare() {
  for (const path of [folder, remote, ran]) {
    NodeFS.rmSync(path, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
  }
  NodeFS.mkdirSync(remote, { recursive: true });
  git(remote, "init", "--bare");
  repository("hooked", { origin: "https://github.com/acme/hooked.git" });
  git(folder, "remote", "set-url", "--push", "origin", remote);
  git(folder, "checkout", "-b", "feature");
  NodeFS.writeFileSync(NodePath.join(folder, "change.txt"), "change\n");
  git(folder, "add", "-A");
  git(folder, "commit", "-m", "change");
  hook("first");
}

function hook(words: string) {
  NodeFS.writeFileSync(
    NodePath.join(folder, ".git", "hooks", "pre-push"),
    `#!/bin/sh\necho ${words} >> '${ran.replaceAll("\\", "/")}'\nexit 1\n`,
    { mode: 0o755 },
  );
}

/** What the hook wrote since the last look, and whether anything was pushed. */
function effects() {
  const lines = NodeFS.existsSync(ran) ? NodeFS.readFileSync(ran, "utf8").trim() : "";
  NodeFS.rmSync(ran, { force: true });
  return { hookRan: lines, pushed: git(remote, "branch", "--list").trim() };
}

const TOOL = "pull_request_create";
const ARGUMENTS = { title: "Change", body: "A change." };

async function ask(kind: Kind) {
  prepare();
  ghRules([
    [0, "auth token --hostname github.com", "gh-active-token"],
    [0, "config get user --host github.com", "octocat"],
  ]);
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["trusted"],
    held: ["asker", "trusted"],
    project: folder,
    env: serverEnv(kind),
  });
  // The pushes here name no repository GitHub knows, and Node words that
  // refusal at more length. What matters is that the push had happened.
  const step = (name: string, value: unknown) =>
    void steps.push([
      name,
      JSON.parse(
        JSON.stringify(agent.normalise(workspace.normalise(value))).replace(
          /(failed in listChangeRequests: )(?:\\.|[^"\\])*/g,
          "$1<what GitHub said>",
        ),
      ),
    ]);
  try {
    await agent.chat("asker", {
      runtimeMode: "approval-required",
      initialMessage: {
        messageId: "m-asker",
        text: "keep this turn open, ask when told",
        attachments: [],
      },
    });
    const token = agent.tokenOf("asker");

    /** A call of a client without a session, which says `capabilities` of itself. */
    const sessionless = async (name: string, capabilities: Json, extra: Json = {}) => {
      const answer = await agent.request({
        token,
        protocol: "2026-07-28",
        headers: { "mcp-method": "tools/call", "mcp-name": TOOL },
        body: {
          jsonrpc: "2.0",
          id: 7,
          method: "tools/call",
          params: {
            name: TOOL,
            arguments: ARGUMENTS,
            _meta: {
              "io.modelcontextprotocol/protocolVersion": "2026-07-28",
              "io.modelcontextprotocol/clientCapabilities": capabilities,
            },
            ...extra,
          },
        },
      });
      step(name, { status: answer.status, body: answer.body });
      step(`${name}: effects`, effects());
      return (answer.body as { result?: Json }).result ?? {};
    };
    const forms = { elicitation: {} };
    const reply = (action: string, asked: Json) => ({
      inputResponses: { "push-hooks": { action, content: {} } },
      requestState: asked.requestState,
    });

    const first = await sessionless("asked", forms);
    await sessionless("declined", forms, reply("decline", first));
    const second = await sessionless("asked again", forms);
    // The client says yes, and nobody approved it in Ocean.
    await sessionless("accepted by the client alone", forms, reply("accept", second));

    /** The person answers the card Ocean shows for the question. */
    const approve = async (question: string, name: string) => {
      NodeFS.writeFileSync(NodePath.join(run, `${kind}-agent.jsonl.ask`), question);
      const limit = Date.now() + 30_000;
      for (;;) {
        const projection = (await agent.call("orchestration.getThreadProjection", {
          threadId: "asker",
        })) as {
          success?: {
            runtimeRequests: Array<{ id: string; status: string; kind: string }>;
            turnItems: Array<Record<string, unknown>>;
          };
        };
        const pending = projection.success?.runtimeRequests.find((one) => one.status === "pending");
        if (pending) {
          const card = projection.success?.turnItems.find((item) => item.requestId === pending.id);
          step(`${name}: the card`, {
            kind: pending.kind,
            prompt: card?.prompt ?? null,
            pushHooks: card?.pushHooks ?? null,
          });
          await agent.call("orchestration.dispatchCommand", {
            type: "runtime-request.respond",
            commandId: `answer-${name}`,
            threadId: "asker",
            requestId: pending.id,
            decision: "accept",
            createdBy: "user",
            creationSource: "web",
          });
          await sleep(500);
          return;
        }
        if (Date.now() > limit) {
          step(`${name}: the card`, "none appeared");
          return;
        }
        await sleep(100);
      }
    };
    const questionOf = (asked: Json) =>
      (asked.inputRequests as Record<string, { params: { message: string } }> | undefined)?.[
        "push-hooks"
      ]?.params.message ?? "";

    const third = await sessionless("asked a third time", forms);
    await approve(questionOf(third), "approved");
    await sessionless("approved in the app", forms, reply("accept", third));

    // Edited while the person reads: the approval is for other contents.
    const fourth = await sessionless("asked before an edit", forms);
    await approve(questionOf(fourth), "approved before an edit");
    hook("second");
    const fifth = await sessionless("approved, then edited", forms, reply("accept", fourth));
    await approve(questionOf(fifth), "approved after an edit");
    await sessionless("approved as edited", forms, reply("accept", fifth));

    /** A client with a session is asked over the call's own reply. */
    const overSession = async (name: string, answer: (question: string) => Promise<string>) => {
      const session = await agent.open(token, { elicitation: {} });
      const response = await fetch(agent.url, {
        method: "POST",
        headers: {
          authorization: `Bearer ${token}`,
          "mcp-session-id": session.session,
          "mcp-protocol-version": "2025-06-18",
          accept: "application/json, text/event-stream",
          "content-type": "application/json",
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 50,
          method: "tools/call",
          params: { name: TOOL, arguments: ARGUMENTS },
        }),
        signal: AbortSignal.timeout(60_000),
      });
      const reader = response.body!.pipeThrough(new TextDecoderStream()).getReader();
      let held = "";
      for (;;) {
        const { done, value } = await reader.read();
        held += value ?? "";
        const lines = held.split("\n");
        held = done ? "" : lines.pop()!;
        for (const line of lines.filter((one) => one.startsWith("data: "))) {
          const message = JSON.parse(line.slice(6)) as {
            id?: unknown;
            method?: string;
            params?: { message?: string };
          };
          if (message.method === "elicitation/create") {
            step(`${name}: asked`, message.params);
            const action = await answer(message.params?.message ?? "");
            await agent.request({
              token,
              session: session.session,
              protocol: "2025-06-18",
              body: { jsonrpc: "2.0", id: message.id, result: { action, content: {} } },
            });
          } else if (message.id === 50) {
            step(name, message);
          }
        }
        if (done) break;
      }
      step(`${name}: effects`, effects());
    };
    await overSession("session declines", async () => "decline");
    await overSession("session accepts alone", async () => "accept");
    await overSession("session approves in the app", async (question) => {
      await approve(question, "session approval");
      return "accept";
    });

    // A client that cannot ask anybody pushes without the hook.
    await sessionless("a client that asks nobody", {});

    const trusted = await agent.open(agent.tokenOf("trusted"));
    git(folder, "commit", "--allow-empty", "-m", "more");
    const full = await trusted.tool(TOOL, ARGUMENTS);
    step("full access", { status: full.status, body: full.body });
    step("full access: effects", effects());
  } finally {
    await agent.close();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exit(compareSteps("MCP push hooks", node, rust, args.includes("--show")) ? 1 : 0);
