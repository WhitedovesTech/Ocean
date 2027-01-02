// Starts the Node server and the Rust server on loopback with an isolated home,
// and talks to them over their real sockets. Used by the socket comparisons.
//
// Needs apps/server/dist/bin.mjs (`pnpm --filter @ocean/server build:bundle`).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch, effecttsgo/global-timers, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import {
  assertStandIns,
  checkProviderSettings,
  guardEnvironment,
  runInTestHome,
} from "./fake-agents.ts";
import { checkChunk, checkExit, watchServer } from "./schema-check.ts";

export type Kind = "node" | "rust";
export type Json = Record<string, unknown>;

/** A scratch folder for one comparison and the two servers started in it. */
export function openWorkspace(name: string) {
  const args = process.argv.slice(2);
  const flag = (name: string) => {
    const index = args.indexOf(name);
    return index === -1 ? undefined : args[index + 1];
  };
  const rustBin = flag("--rust-bin");
  const workDir = flag("--work-dir");
  if (!rustBin || !NodeFS.existsSync(rustBin))
    throw new Error("Pass --rust-bin <ocean-server.exe>");
  if (!workDir) throw new Error("Pass --work-dir <new folder>");
  runInTestHome();
  const nodeBundle = NodePath.resolve("apps", "server", "dist", "bin.mjs");
  if (!NodeFS.existsSync(nodeBundle)) throw new Error(`Missing ${nodeBundle}`);

  const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

  const run = NodePath.resolve(workDir, `${name}-${process.pid}-${Date.now()}`);
  const project = NodePath.join(run, "project");
  const webDir = NodePath.join(run, "web");
  const home = NodePath.join(run, "home");
  for (const dir of [project, webDir, home]) NodeFS.mkdirSync(dir, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(webDir, "index.html"), "<!doctype html>");

  const serverEnv = {
    ...process.env,
    HOME: home,
    USERPROFILE: home,
    APPDATA: NodePath.join(home, "AppData", "Roaming"),
    LOCALAPPDATA: NodePath.join(home, "AppData", "Local"),
    CODEX_HOME: NodePath.join(home, ".codex"),
    OCEAN_HOME: NodePath.join(run, "node"),
    OCEAN_AUTO_BOOTSTRAP_PROJECT_FROM_CWD: "false",
  };

  interface Server {
    readonly kind: Kind;
    readonly port: number;
    readonly cookie: string;
    /** Everything the server has printed. */
    output(): string;
    stop(): Promise<void>;
  }

  /**
   * A port nothing listens on. The scripts' own numbers clashed when two
   * worktrees compared at once, which failed a run without a result.
   */
  const freePort = () =>
    new Promise<number>((resolve, reject) => {
      const probe = NodeNet.createServer().once("error", reject);
      probe.listen(0, "127.0.0.1", () => {
        const { port } = probe.address() as NodeNet.AddressInfo;
        probe.close(() => resolve(port));
      });
    });

  async function start(
    kind: Kind,
    _label: number,
    extra: string[] = [],
    env: Record<string, string> = {},
    /** What both servers are told to listen on. Harness requests stay on loopback. */
    host = "127.0.0.1",
    preparedPath = false,
  ): Promise<Server> {
    const port = await freePort();
    const argv =
      kind === "rust"
        ? [
            "--web-dir",
            webDir,
            "--state-dir",
            NodePath.join(run, "rust-state"),
            "--host",
            host,
            "--port",
            String(port),
            ...extra,
          ]
        : [
            nodeBundle,
            "--mode",
            "web",
            "--base-dir",
            NodePath.join(run, "node"),
            "--host",
            host,
            "--port",
            String(port),
            "--no-browser",
          ];
    // The last flag wins, as in both servers.
    const flagged = (name: string) => argv[argv.lastIndexOf(name) + 1]!;
    checkProviderSettings(
      kind === "rust" ? flagged("--state-dir") : NodePath.join(flagged("--base-dir"), "userdata"),
      [run, import.meta.dirname],
    );
    // Windows names are not case sensitive, so an override of Path replaces PATH.
    const merged: NodeJS.ProcessEnv = { ...serverEnv };
    for (const [name, value] of Object.entries(env)) {
      for (const key of Object.keys(merged)) {
        if (key.toUpperCase() === name.toUpperCase()) delete merged[key];
      }
      merged[name] = value;
    }
    if (kind === "node" && preparedPath) merged.OCEAN_BOOTSTRAP_FD = "0";
    const environment = guardEnvironment(run, merged);
    assertStandIns(run, environment);
    const child = NodeChildProcess.spawn(kind === "rust" ? rustBin! : process.execPath, argv, {
      cwd: project,
      env: environment,
      stdio: [kind === "node" && preparedPath ? "pipe" : "ignore", "pipe", "pipe"],
    });
    if (kind === "node" && preparedPath) {
      child.stdin!.end(
        `${JSON.stringify({
          mode: "desktop",
          noBrowser: true,
          port,
          host,
          desktopBootstrapToken: "fixture",
          shellEnvironmentPrepared: true,
          tailscaleServeEnabled: false,
          tailscaleServePort: 1,
        })}\n`,
      );
    }
    let output = "";
    child.stdout!.on("data", (chunk) => (output += String(chunk)));
    child.stderr!.on("data", (chunk) => (output += String(chunk)));
    if (process.env.DEBUG_RUST && kind === "rust") child.stderr!.pipe(process.stderr);
    // A first start migrates its database, which takes minutes on a busy PC.
    const deadline = Date.now() + 180_000;
    let token: string | undefined;
    while (!token) {
      token = /pair#token=([A-Za-z0-9_-]+)/.exec(output)?.[1];
      if (child.exitCode !== null || Date.now() > deadline) {
        throw new Error(`${kind} did not start:\n${output.slice(-3000)}`);
      }
      await sleep(50);
    }
    let cookie: string | undefined;
    while (!cookie) {
      try {
        cookie = await signIn(port, token);
      } catch (error) {
        if (Date.now() > deadline) throw error;
        await sleep(100);
      }
    }
    watchServer(kind, port);
    const server: Server = {
      kind,
      port,
      cookie,
      output: () => output,
      stop: async () => {
        if (child.exitCode === null) {
          await readEverything(server).catch((error: unknown) => {
            console.log(`${kind} could not be read back for the schema check: ${String(error)}`);
          });
        }
        // Only the process started here.
        child.kill();
        await new Promise<void>((resolve) => {
          if (child.exitCode !== null) resolve();
          else child.once("exit", () => resolve());
        });
      },
    };
    return server;
  }

  /**
   * Reads what a server holds through every read the web client has, so what a
   * comparison never asked for is checked against the client's schemas too.
   */
  async function readEverything(server: Server) {
    const get = async (path: string) => {
      const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
        headers: { cookie: server.cookie, "x-ocean-orchestration-protocol": "2" },
        signal: AbortSignal.timeout(10_000),
      });
      return response.status === 200 ? ((await response.json()) as Json) : undefined;
    };
    // What the web client adds to a thread's requests: the compact forms.
    const compact =
      "compactTurnItems=1&dedupeBodies=1&compactIds=1&compactItemBodies=1" +
      "&pruneOffWindowMessages=1&deferWork=1&deferTurns=1";
    const accepts = {
      requestCompletionMarker: true,
      acceptBoundedSnapshot: true,
      acceptDeferredWork: true,
      acceptDeferredTurns: true,
      acceptCompactTurnItems: true,
      acceptCompactIds: true,
      acceptPrunedOffWindowMessages: true,
      acceptDedupedBodies: true,
      acceptTextDeltas: true,
      acceptCompactItemBodies: true,
    };
    const socket = await connect(server);
    try {
      const ask = async (tag: string, payload: Json, wait = 0) => {
        const id = socket.send(tag, payload);
        await socket.until(id, (queue) => queue.length > 0, tag, 10_000);
        if (wait) await sleep(wait);
        socket.interrupt(id);
      };
      await ask("server.getConfig", {});
      await ask("server.getSettings", {});
      await ask("orchestration.subscribeShell", {});
      await ask("orchestration.getArchivedShellSnapshot", {});
      await get("/api/projects");
      const shell = await get("/api/orchestration/shell");
      const threads = (shell?.threads ?? []) as ReadonlyArray<{ readonly id: string }>;
      for (const { id: threadId } of threads.slice(0, 40)) {
        const path = `/api/orchestration/threads/${encodeURIComponent(threadId)}`;
        await get(`${path}/transcript`);
        for (const gap of ["", "&historyGap=1"]) {
          const bounded = await get(`${path}/bounded?${compact}${gap}`);
          // Every older page, as scrolling back loads them.
          let cursor = (bounded?.historyCursor ?? undefined) as string | undefined;
          for (let pages = 0; cursor && pages < 30; pages++) {
            const older = await get(
              `${path}/history?cursor=${encodeURIComponent(cursor)}&${compact}`,
            );
            cursor = (older?.nextCursor ?? undefined) as string | undefined;
          }
        }
        // The client never asks for the unbounded snapshot, which Rust lacks.
        await ask("orchestration.getThreadProjection", { threadId });
        await ask("orchestration.subscribeThread", { threadId, ...accepts }, 300);
        await ask(
          "orchestration.subscribeThread",
          { threadId, ...accepts, acceptHistoryGap: true },
          300,
        );
        // A client that kept the chat resumes and is sent the stored events.
        await ask(
          "orchestration.subscribeThread",
          { threadId, afterSequence: 0, ...accepts },
          1_000,
        );
      }
    } finally {
      socket.close();
    }
  }

  async function signIn(port: number, credential: string): Promise<string> {
    const response = await fetch(`http://127.0.0.1:${port}/api/auth/browser-session`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ credential }),
    });
    const cookie = response.headers.getSetCookie()[0]?.split(";")[0];
    if (!response.ok || !cookie) throw new Error(`sign-in failed: ${response.status}`);
    return cookie;
  }

  async function restrictedCookie(server: Server, scopes: string[]): Promise<string> {
    const response = await fetch(`http://127.0.0.1:${server.port}/api/auth/pairing-token`, {
      method: "POST",
      headers: { "content-type": "application/json", cookie: server.cookie },
      body: JSON.stringify({ scopes }),
    });
    const body = (await response.json()) as { credential: string };
    return signIn(server.port, body.credential);
  }

  /** One socket with every message it received, per request. */
  async function connect(
    // A server another script started, such as the desktop app's, is the Rust one.
    server: Omit<Server, "kind"> & { readonly kind?: Kind },
    cookie = server.cookie,
    query = "",
  ) {
    const kind = server.kind ?? "rust";
    const socket = new WebSocket(
      `ws://127.0.0.1:${server.port}/ws?orchestrationProtocol=2&ackWindow=4${query}`,
      { headers: { Cookie: cookie } } as never,
    );
    const inbox = new Map<number, Json[]>();
    const tags = new Map<number, string>();
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(String(event.data)) as Json;
      const id = message.requestId as number | undefined;
      if (id === undefined) return;
      let queue = inbox.get(id);
      if (!queue) inbox.set(id, (queue = []));
      const tag = tags.get(id) ?? "";
      if (message._tag === "Chunk") {
        for (const value of message.values as Json[]) {
          checkChunk(kind, tag, value);
          queue.push(value);
        }
        socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
      } else {
        checkExit(kind, tag, message.exit);
        queue.push({ exit: message.exit });
      }
    });
    await new Promise<void>((resolve, reject) => {
      socket.addEventListener("open", () => resolve());
      socket.addEventListener("error", () => reject(new Error("socket failed")));
    });
    let nextId = 0;
    const send = (tag: string, payload: Json) => {
      const id = ++nextId;
      tags.set(id, tag);
      socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
      return id;
    };
    const until = async (
      id: number,
      done: (queue: Json[]) => boolean,
      what: string,
      wait = 30_000,
    ) => {
      const deadline = Date.now() + wait;
      while (!done(inbox.get(id) ?? [])) {
        if (Date.now() > deadline) {
          throw new Error(`timed out waiting for ${what}: ${JSON.stringify(inbox.get(id))}`);
        }
        await sleep(20);
      }
      return inbox.get(id) ?? [];
    };
    return {
      send,
      interrupt: (id: number) => socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id })),
      until,
      events: (id: number) => inbox.get(id) ?? [],
      call: async (tag: string, payload: Json) => {
        const id = send(tag, payload);
        const [reply] = await until(id, (queue) => queue.length > 0, tag);
        return reply!;
      },
      close: () => socket.close(),
    };
  }

  /** The reply to a unary request: its value, or the error it failed with. */
  const outcomeOf = (reply: Json, normalise: (value: unknown) => unknown): unknown => {
    const exit = reply.exit as
      | { _tag: string; value?: unknown; cause?: Array<{ _tag: string; error?: unknown }> }
      | undefined;
    if (!exit) return normalise(reply);
    if (exit._tag === "Success") return { success: normalise(exit.value ?? null) };
    const cause = exit.cause?.[0];
    return { failure: cause?._tag, error: normalise(cause?.error ?? null) };
  };

  return {
    args,
    run,
    project,
    sleep,
    start,
    signIn,
    restrictedCookie,
    connect,
    outcomeOf,
  };
}
