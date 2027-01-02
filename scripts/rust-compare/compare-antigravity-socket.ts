#!/usr/bin/env node
// Runs whole Antigravity chats on the Node server and the Rust server, each
// with the same stand-in `agy` (fake-agy.ts), and compares what the chats show
// and what the agent was told: a plain turn, attachments, approvals answered
// during a turn, Stop, a long turn, and Ocean's MCP tools.
//
//   node scripts/rust-compare/compare-antigravity-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <new folder> [--show]
//
// The Rust server's provider request limit is set below the long turn's length,
// which a turn must outlast as on Node.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, project, start, connect, sleep } = openWorkspace(
  // Short, since `agy`'s database paths are long and Windows stops at 260.
  "agy",
);

const program = NodePath.join(run, "agy.cmd");
NodeFS.writeFileSync(
  program,
  `@echo off\r\n"${process.execPath}" "${NodePath.join(import.meta.dirname, "fake-agy.ts")}" %*\r\n`,
);
const logFile = (name: string) => NodePath.join(run, `${name}.log`);

const png = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==",
  "base64",
);

interface Run {
  readonly ordinal: number;
  readonly status: string;
  readonly id: string;
}
interface Projection {
  readonly runs: ReadonlyArray<Run>;
  readonly messages: ReadonlyArray<Json>;
  readonly turnItems: ReadonlyArray<Json>;
  readonly runtimeRequests: ReadonlyArray<Json & { id: string; status: string }>;
  readonly providerTurns: ReadonlyArray<Json>;
  readonly providerSessions: ReadonlyArray<Json>;
}

const VOLATILE = /^(id|sequence|.*Id|.*Ids|.*At|.*Ref)$/;

/** Ids and times differ between any two runs. */
const strip = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(strip);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value)
      .filter(([key]) => !VOLATILE.test(key))
      .map(([key, part]) => [key, strip(part)]),
  );
};

async function see(kind: Kind) {
  const state = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
  );
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  const agent = (name: string, extra: Record<string, string>) => ({
    driver: "antigravity",
    enabled: true,
    environment: Object.entries({
      FAKE_AGY_LOG: logFile(name),
      FAKE_AGY_SLOW_MS: "7000",
      ...extra,
    }).map(([key, value]) => ({ name: key, value })),
    config: { binaryPath: program },
  });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      textGenerationModelSelection: { instanceId: "writer", model: "gemini-test-high" },
      providerInstances: {
        codex: { driver: "codex", enabled: false },
        claudeAgent: { driver: "claudeAgent", enabled: false },
        chat: agent(`${kind}-chat`, {}),
        web: agent(`${kind}-web`, { FAKE_AGY_MCP_HTTP: "1" }),
        writer: agent(`${kind}-writer`, {}),
        old: agent(`${kind}-old`, { FAKE_AGY_VERSION: "1.4.0" }),
        profile: agent(`${kind}-profile`, { FAKE_AGY_PROFILE_MCP: "1" }),
        levels: agent(`${kind}-levels`, { FAKE_AGY_THINKING: "1" }),
      },
    }),
  );
  const boot = () => start(kind, 0, [], { OCEAN_DEV_PROVIDER_REQUEST_MS: "4000" });
  let server = await boot();
  const ports = [server.port];

  /** Paths, ports and tokens of this run, however they are spelled. */
  const settle = (value: unknown): unknown => {
    let text = JSON.stringify(value ?? null);
    const spellings = (path: string) => [
      NodeURL.pathToFileURL(path).href,
      JSON.stringify(path).slice(1, -1),
      path.replaceAll("\\", "/"),
    ];
    for (const [path, name] of [
      [state, "<state>"],
      [project, "<project>"],
      [NodePath.join(run, "home"), "<home>"],
    ] as const) {
      for (const spelled of spellings(path)) text = text.replaceAll(spelled, name);
    }
    for (const port of ports) text = text.replaceAll(`:${port}`, ":<port>");
    return JSON.parse(
      text
        .replace(/Bearer [\w.-]+/g, "Bearer <token>")
        // The temporary folder a title is written in has a random name.
        .replace(/ocean-antigravity-text-[\w-]+/g, "ocean-antigravity-text-<name>")
        .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "<uuid>"),
    );
  };

  /** How a server names itself to a program it starts: its own binary and entry. */
  const asSelf = (server: Json): Json => {
    const given = (server.args ?? []) as string[];
    const bridge = given.indexOf("acp-mcp-bridge");
    return bridge === -1 ? server : { ...server, command: "<self>", args: given.slice(bridge) };
  };

  const seen = new Map<string, number>();
  /** What the agent of `instance` was told since the last look. */
  const told = (instance: string) => {
    const file = logFile(`${kind}-${instance}`);
    const lines = NodeFS.existsSync(file)
      ? NodeFS.readFileSync(file, "utf8").split("\n").filter(Boolean)
      : [];
    const fresh = lines.slice(seen.get(instance) ?? 0).map((line) => JSON.parse(line) as Json);
    seen.set(instance, lines.length);
    return fresh.map((message) => {
      // Ids, and the tracing fields Node's RPC layer adds, differ on every run.
      const {
        id: _id,
        jsonrpc: _jsonrpc,
        traceId: _traceId,
        spanId: _spanId,
        sampled: _sampled,
        ...rest
      } = message;
      const params = (rest.params ?? {}) as Json;
      if (params.clientInfo) (params.clientInfo as Json).version = "<version>";
      if (params.info) (params.info as Json).version = "<version>";
      if (params.mcpServers) params.mcpServers = (params.mcpServers as Json[]).map(asSelf);
      return rest;
    });
  };

  const steps: Array<[string, unknown]> = [];
  const note = (name: string, value: unknown) => void steps.push([name, settle(value)]);

  try {
    let socket = await connect(server);
    const call = async (tag: string, payload: Json) => {
      const reply = (await socket.call(tag, payload)) as {
        exit: { _tag: string; value?: unknown };
      };
      if (reply.exit._tag !== "Success") {
        throw new Error(`${tag}: ${JSON.stringify(reply.exit).slice(0, 600)}`);
      }
      return reply.exit.value;
    };
    const dispatch = (command: Json) => call("orchestration.dispatchCommand", command);
    const projection = async (threadId: string) =>
      (await call("orchestration.getThreadProjection", { threadId })) as Projection;
    let serial = 0;
    const next = (name: string) => `${name}-${(serial += 1)}`;
    const waitFor = async (what: string, done: () => Promise<boolean>) => {
      for (const deadline = Date.now() + 45_000; !(await done()); await sleep(100)) {
        if (Date.now() > deadline) throw new Error(`no ${what}`);
      }
    };
    const create = (
      threadId: string,
      runtimeMode = "full-access",
      instanceId = "chat",
      title = "made up",
    ) =>
      dispatch({
        type: "thread.create",
        commandId: next("create"),
        threadId,
        projectId: "p1",
        title,
        modelSelection: { instanceId, model: "gemini-test-low" },
        runtimeMode,
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        createdBy: "user",
        creationSource: "web",
      });
    const send = (threadId: string, text: string, attachments: Json[] = [], extra: Json = {}) =>
      dispatch({
        type: "message.dispatch",
        commandId: next("send"),
        threadId,
        messageId: next("message"),
        text,
        attachments,
        dispatchMode: { type: "start_immediately" },
        ...extra,
        createdBy: "user",
        creationSource: "web",
      });
    const ended = (threadId: string, ordinal: number) =>
      waitFor(`end of turn ${ordinal}`, async () => {
        const status = (await projection(threadId)).runs.find((r) => r.ordinal === ordinal)?.status;
        return ["completed", "failed", "interrupted", "cancelled"].includes(status ?? "");
      });
    const pending = async (threadId: string) => {
      let id: string | undefined;
      await waitFor("request", async () => {
        id = (await projection(threadId)).runtimeRequests.find((r) => r.status === "pending")?.id;
        return id !== undefined;
      });
      return id!;
    };
    const chat = async (threadId: string) => {
      const thread = await projection(threadId);
      const ordered = [...thread.turnItems].sort(
        (a, b) => (a.ordinal as number) - (b.ordinal as number),
      );
      return {
        runs: thread.runs.map((r) => ({ ordinal: r.ordinal, status: r.status })),
        messages: thread.messages.map((m) => strip(m)),
        items: ordered.map((item) => strip(item)),
        requests: thread.runtimeRequests.map((r) => strip(r)),
        turns: thread.providerTurns.map((turn) => ({
          status: turn.status,
          usage: turn.turnTokenUsage ?? null,
        })),
        sessions: thread.providerSessions.map((session) => ({
          capabilities: strip(session.capabilities),
          status: session.status,
          // Left out, either makes the client reject the whole thread.
          model: session.model,
          lastError: session.lastError,
        })),
      };
    };
    /** One chat's steps, each shown apart so a difference is readable. */
    const scenario = async (
      name: string,
      threadId: string,
      body: () => Promise<void>,
      instance = "chat",
    ) => {
      try {
        await body();
      } catch (error) {
        note(`${name}: stopped`, error instanceof Error ? error.message : String(error));
      }
      await sleep(1_000);
      const shown = await chat(threadId).catch(() => null);
      for (const [part, value] of Object.entries(shown ?? {})) note(`${name}: ${part}`, value);
      note(`${name}: told the agent`, told(instance));
    };

    await call("projects.mutate", {
      type: "project.create",
      commandId: "p",
      projectId: "p1",
      title: "p1",
      workspaceRoot: project,
    });
    await call("server.refreshProviders", { instanceId: "chat" });
    await call("server.refreshProviders", { instanceId: "web" });
    await call("server.refreshProviders", { instanceId: "writer" });
    await call("server.refreshProviders", { instanceId: "old" });
    told("chat");
    told("web");
    told("writer");

    await scenario("a plain turn", "plain", async () => {
      await create("plain");
      await send("plain", "hello");
      await ended("plain", 1);
    });
    {
      const config = (await call("server.getConfig", {})) as { providers: ReadonlyArray<Json> };
      const row = config.providers.find((one) => one.instanceId === "chat") ?? {};
      note("the provider after a chat", {
        status: row.status,
        auth: (row.auth as Json | undefined)?.status,
        models: (row.models as ReadonlyArray<Json>).map((model) => model.slug),
        commands: row.slashCommands,
        modes: row.supportedRuntimeModes,
        folders: ((row.workspaceSnapshots ?? []) as ReadonlyArray<Json>).map(
          (folder) => folder.slashCommands,
        ),
      });
    }
    await scenario("a second turn", "plain", async () => {
      await send("plain", "again");
      await ended("plain", 2);
    });

    await scenario("attachments", "files", async () => {
      await create("files");
      const upload = async (type: string, name: string, mimeType: string, bytes: Buffer) => {
        const link = (await call("attachments.createUploadUrl", {
          type,
          name,
          mimeType,
          sizeBytes: bytes.length,
        })) as { relativeUrl: string; attachmentId: string };
        const response = await fetch(`http://127.0.0.1:${server.port}${link.relativeUrl}`, {
          method: "POST",
          body: new Uint8Array(bytes),
        });
        if (!response.ok) throw new Error(`upload ${name}: ${response.status}`);
        return { type, id: link.attachmentId, name, mimeType, sizeBytes: bytes.length };
      };
      await send("files", "[read] look at these", [
        await upload("image", "shot.png", "image/png", png),
        await upload(
          "file",
          "notes.txt",
          "text/plain",
          Buffer.from("made-up notes\r\nsecond line\r\n"),
        ),
        await upload("file", "paper.pdf", "application/pdf", Buffer.from("%PDF-1.4 made up")),
        await upload("file", "data.bin", "application/octet-stream", Buffer.from([0, 1, 2])),
      ]);
      await ended("files", 1);
    });

    await scenario("a read agy marks failed", "repair", async () => {
      NodeFS.writeFileSync(NodePath.join(project, "read-me.txt"), "a line\n");
      await create("repair");
      await send("repair", "[repair] look");
      await ended("repair", 1);
    });

    for (const [name, decision] of [
      ["approval given during the turn", "accept"],
      ["approval refused during the turn", "decline"],
    ] as const) {
      const threadId = `ask-${decision}`;
      await scenario(name, threadId, async () => {
        await create(threadId, "approval-required");
        await send(threadId, "[permission] run it");
        const requestId = await pending(threadId);
        await dispatch({
          type: "runtime-request.respond",
          commandId: next("respond"),
          threadId,
          requestId,
          decision,
        });
        await ended(threadId, 1);
      });
    }

    await scenario("what an approval card shows", "cards", async () => {
      await create("cards", "approval-required");
      await send("cards", "[cards] ask me");
      for (let index = 0; index < 8; index += 1) {
        const requestId = await pending("cards");
        await dispatch({
          type: "runtime-request.respond",
          commandId: next("respond"),
          threadId: "cards",
          requestId,
          decision: "accept",
        });
        await waitFor("the answer", async () =>
          (await projection("cards")).turnItems.every(
            (item) =>
              item.type !== "approval_request" ||
              item.requestId !== requestId ||
              item.status !== "waiting",
          ),
        );
      }
      await ended("cards", 1);
    });

    await scenario("Stop during a turn", "stop", async () => {
      await create("stop");
      await send("stop", "[hang] run for ever");
      await waitFor("the command", async () =>
        (await projection("stop")).turnItems.some((item) => item.type === "command_execution"),
      );
      await dispatch({ type: "thread.stop", commandId: next("stop"), threadId: "stop" });
      await ended("stop", 1);
    });
    await scenario("the turn after Stop", "stop", async () => {
      await send("stop", "after stop");
      await ended("stop", 2);
    });

    await scenario("a message sent during a turn", "steer", async () => {
      await create("steer");
      await send("steer", "[steer] start");
      await waitFor("the command", async () =>
        (await projection("steer")).turnItems.some((item) => item.type === "command_execution"),
      );
      const running = (await projection("steer")).runs[0]!.id;
      await send("steer", "and also this", [], {
        dispatchMode: { type: "steer_active", targetRunId: running },
      });
      await ended("steer", 1);
    });

    await scenario("a command that outlives the reply", "background", async () => {
      await create("background");
      await send("background", "[background] build it");
      await waitFor("the last reply", async () =>
        (await projection("background")).messages.some((m) => String(m.text).includes("finished")),
      );
      await ended("background", 1);
    });

    await scenario("a reply after the turn ended", "timer", async () => {
      await create("timer");
      await send("timer", "[timer] remind me");
      await ended("timer", 1);
      await ended("timer", 2);
    });

    await scenario("a permission asked after the turn ended", "wake", async () => {
      await create("wake", "approval-required");
      await send("wake", "[wake-ask] later");
      await ended("wake", 1);
      const requestId = await pending("wake");
      await dispatch({
        type: "runtime-request.respond",
        commandId: next("respond"),
        threadId: "wake",
        requestId,
        decision: "accept",
      });
      await ended("wake", 2);
    });

    await scenario("a subagent", "sub", async () => {
      await create("sub");
      await send("sub", "[subagent] find the marker");
      await ended("sub", 1);
      // The transcript is drained once more after the subagent ends.
      await sleep(4_000);
      const item = (await projection("sub")).turnItems.find((one) => one.type === "subagent");
      const child = item?.childThreadId as string | undefined;
      if (!child) throw new Error("no subagent row");
      const thread = await chat(child);
      note("the subagent's chat: messages", thread.messages);
      note("the subagent's chat: items", thread.items);
    });

    await scenario("a subagent outliving its launch", "outlive", async () => {
      await create("outlive");
      await send("outlive", "[detached] look into it");
      // The prompt has ended; the run stays open while the records say the subagent works.
      await sleep(2_000);
      const rows = async () => {
        const thread = await projection("outlive");
        return {
          runs: thread.runs.map((run) => run.status),
          subagent: thread.turnItems.find((item) => item.type === "subagent")?.status,
        };
      };
      note("while it works", await rows());
      await ended("outlive", 1);
      note("after its report", await rows());
    });

    for (const [name, prompt] of [
      ["a refused prompt", "[refuse]"],
      ["an agent that crashed", "[crash]"],
      ["an agent out of disk", "[full-disk]"],
    ] as const) {
      const thread = name.replaceAll(" ", "-");
      await scenario(name, thread, async () => {
        await create(thread);
        await send(thread, prompt);
        await ended(thread, 1);
        note(
          "why",
          (await projection(thread)).turnItems
            .filter((item) => item.type === "error")
            .map((item) => item.failure),
        );
      });
    }

    await scenario("a prompt never answered", "unsettled", async () => {
      await create("unsettled");
      await send("unsettled", "[unsettled] do it");
      await ended("unsettled", 1);
      // The next message goes to a new process.
      // Node releases the session a moment after the run; a message sent before that is queued.
      await sleep(2_000);
      await send("unsettled", "one more");
      await ended("unsettled", 2);
    });

    await scenario(
      "an agy too old to serve Ocean",
      "old",
      async () => {
        await create("old", "full-access", "old");
        await send("old", "hello");
        await ended("old", 1);
        note(
          "why it was refused",
          (await projection("old")).turnItems
            .filter((item) => item.type === "error")
            .map((item) => item.failure),
        );
      },
      "old",
    );

    await scenario(
      "a profile with its own MCP server",
      "mcp",
      async () => {
        await create("mcp", "full-access", "profile");
        await send("mcp", "hello");
        await ended("mcp", 1);
      },
      "profile",
    );

    await scenario(
      "models and thinking levels",
      "levels",
      async () => {
        await create("levels", "full-access", "levels");
        const picked = (model: string, level?: string) => ({
          modelSelection: {
            instanceId: "levels",
            model,
            ...(level ? { options: [{ id: "thought_level", value: level }] } : {}),
          },
        });
        const turns = [
          picked("gemini-test-low", "low"),
          picked("gemini-test-low"),
          picked("gemini-test-high"),
          picked("antigravity-default"),
        ];
        for (const [index, turn] of turns.entries()) {
          await send("levels", `turn ${index + 1}`, [], turn);
          await ended("levels", index + 1);
          await sleep(500);
        }
      },
      "levels",
    );

    await scenario("rewind", "rewind", async () => {
      await create("rewind");
      await send("rewind", "one");
      await ended("rewind", 1);
      await send("rewind", "two");
      await ended("rewind", 2);
      const thread = (await projection("rewind")) as Projection & {
        checkpoints: ReadonlyArray<{ id: string; scopeId: string; appRunOrdinal: number | null }>;
      };
      const first = thread.checkpoints.find((checkpoint) => checkpoint.appRunOrdinal === 1);
      await dispatch({
        type: "checkpoint.rollback",
        commandId: next("rewind"),
        threadId: "rewind",
        scopeId: first?.scopeId,
        checkpointId: first?.id,
        restoreFiles: false,
      });
      await waitFor("the rewind", async () =>
        (await projection("rewind")).runs.some((r) => r.status === "rolled_back"),
      );
      await send("rewind", "three");
      await ended("rewind", 3);
    });
    // The summary the rewound session was told goes with the turn that carried it.
    await scenario("rewind again", "rewind", async () => {
      const thread = (await projection("rewind")) as Projection & {
        checkpoints: ReadonlyArray<{ id: string; scopeId: string; appRunOrdinal: number | null }>;
      };
      const first = thread.checkpoints.find((checkpoint) => checkpoint.appRunOrdinal === 1);
      await dispatch({
        type: "checkpoint.rollback",
        commandId: next("rewind"),
        threadId: "rewind",
        scopeId: first?.scopeId,
        checkpointId: first?.id,
        restoreFiles: false,
      });
      await waitFor("the second rewind", async () =>
        (await projection("rewind")).runs.some(
          (r) => r.ordinal === 3 && r.status === "rolled_back",
        ),
      );
      await send("rewind", "four");
      await waitFor("the reply", async () =>
        (await projection("rewind")).runs.some((r) => r.ordinal > 2 && r.status === "completed"),
      );
    });

    await scenario("a turn longer than one request", "slow", async () => {
      await create("slow");
      await send("slow", "[slow] take a while");
      await ended("slow", 1);
    });

    await scenario(
      "an agent that takes MCP over HTTP",
      "http",
      async () => {
        await create("http", "full-access", "web");
        await send("http", "hello");
        await ended("http", 1);
      },
      "web",
    );

    await scenario("a title written by Antigravity", "titled", async () => {
      await create("titled", "full-access", "chat", "New thread");
      // The web sends the first message as the thread's working title.
      await send("titled", "name this chat", [], { titleSeed: "name this chat" });
      await ended("titled", 1);
      let title: string | undefined;
      await waitFor("the title", async () => {
        const thread = (await projection("titled")) as Projection & { thread: { title: string } };
        title = thread.thread.title;
        return title !== "New thread" && title !== "name this chat";
      });
      note("the title", title);
      note("what the title writer was told", told("writer"));
    });

    // What each agent was offered must answer: list the tools through it.
    for (const instance of ["chat", "web"]) {
      const lines = NodeFS.readFileSync(logFile(`${kind}-${instance}`), "utf8").split("\n");
      const session = lines
        .filter(Boolean)
        .map((line) => JSON.parse(line) as { method?: string; params?: Json })
        .find((message) => message.method === "session/new");
      const offered = ((session?.params?.mcpServers ?? []) as Json[]).find(
        (server) => server.name === "ocean",
      );
      note(`${instance}: tools of the offered server`, await tools(offered));
    }

    await scenario("a queued message promoted into the turn", "promoted", async () => {
      await create("promoted");
      await send("promoted", "[steer] start");
      await waitFor("the command", async () =>
        (await projection("promoted")).turnItems.some((item) => item.type === "command_execution"),
      );
      const running = (await projection("promoted")).runs[0]!.id;
      await send("promoted", "and then this", [], {
        dispatchMode: { type: "queue_after_active" },
      });
      const queued = (await projection("promoted")).runs.find((run) => run.status === "queued")!;
      await dispatch({
        type: "queued-message.promote-to-steer",
        commandId: next("promote"),
        threadId: "promoted",
        queuedRunId: queued.id,
        targetRunId: running,
      });
      await ended("promoted", 1);
    });

    await scenario("a server restart in mid-turn", "restart", async () => {
      await create("restart");
      await send("restart", "[hang] work through it");
      await waitFor("the command", async () =>
        (await projection("restart")).turnItems.some((item) => item.type === "command_execution"),
      );
      socket.close();
      await server.stop();
      server = await boot();
      ports.push(server.port);
      socket = await connect(server);
      await ended("restart", 2);
    });
    socket.close();
  } catch (error) {
    note("stopped", error instanceof Error ? error.message : String(error));
  } finally {
    if (process.env.DEBUG_NODE || process.env.DEBUG_RUST) {
      console.log(
        server
          .output()
          .split("\n")
          .filter((line) => /antigravity|acp|error|cause/i.test(line))
          .slice(-40)
          .join("\n"),
      );
    }
    await server.stop();
  }
  return steps;
}

/** The tool names an offered MCP server answers with, asked as an agent would. */
async function tools(offered: Json | undefined): Promise<unknown> {
  if (!offered) return "no ocean server offered";
  const initialize = {
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "made-up", version: "1" },
    },
  };
  const ready = { jsonrpc: "2.0", method: "notifications/initialized" };
  const list = { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} };
  const names = (reply: { result?: { tools?: Array<{ name: string }> } } | undefined) =>
    reply?.result?.tools?.map((tool) => tool.name).toSorted() ?? reply ?? "no answer";
  if (offered.type === "http") {
    const headers: Record<string, string> = {
      "content-type": "application/json",
      accept: "application/json, text/event-stream",
    };
    for (const header of offered.headers as Array<{ name: string; value: string }>) {
      headers[header.name] = header.value;
    }
    const post = async (body: Json) => {
      const response = await fetch(String(offered.url), {
        method: "POST",
        headers,
        body: JSON.stringify(body),
      });
      const session = response.headers.get("mcp-session-id");
      if (session) headers["mcp-session-id"] = session;
      const text = await response.text();
      const data = text.startsWith("{") ? text : /^data: (.*)$/m.exec(text)?.[1];
      return data ? JSON.parse(data) : undefined;
    };
    await post(initialize);
    await post(ready);
    return names(await post(list));
  }
  const env = { ...process.env } as Record<string, string>;
  for (const entry of offered.env as Array<{ name: string; value: string }>) {
    env[entry.name] = entry.value;
  }
  const child = NodeChildProcess.spawn(String(offered.command), offered.args as string[], {
    env,
    stdio: ["pipe", "pipe", "ignore"],
  });
  try {
    let output = "";
    child.stdout!.on("data", (chunk) => (output += String(chunk)));
    const answer = async (id: number) => {
      for (const deadline = Date.now() + 30_000; Date.now() < deadline;) {
        // The last piece is a line still being written.
        for (const line of output.split("\n").slice(0, -1)) {
          if (!line.trim().startsWith("{")) continue;
          const message = JSON.parse(line) as { id?: number };
          if (message.id === id) return message;
        }
        if (child.exitCode !== null) return undefined;
        await new Promise((resolve) => setTimeout(resolve, 20));
      }
      return undefined;
    };
    const say = (message: Json) => child.stdin!.write(`${JSON.stringify(message)}\n`);
    say(initialize);
    await answer(1);
    say(ready);
    say(list);
    return names((await answer(2)) as Parameters<typeof names>[0]);
  } finally {
    child.stdin!.end();
    child.kill();
  }
}

const node = await see("node");
const rust = await see("rust");
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("Antigravity chat", node, rust, args.includes("--show")) ? 1 : 0;
