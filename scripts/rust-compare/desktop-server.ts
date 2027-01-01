// Starts the Node server or the Rust server the way the desktop app does: the
// start settings on file number 3, its telemetry and browser pipes beside it,
// and nothing but that to choose the port, host and Ocean home.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch, effecttsgo/global-timers, effecttsgo/global-date, effecttsgo/extends-native-error -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import type * as NodeStream from "node:stream";

import { assertFakeAgents, guardEnvironment } from "./fake-agents.ts";

export type Kind = "node" | "rust";

export const nodeBundle = NodePath.resolve("apps", "server", "dist", "bin.mjs");

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

/** A user profile of made-up folders, so nothing of the real one is read. */
export function testProfile(root: string) {
  const profile = NodePath.join(root, "profile");
  const roaming = NodePath.join(profile, "AppData", "Roaming");
  const local = NodePath.join(profile, "AppData", "Local");
  for (const folder of [roaming, local]) NodeFS.mkdirSync(folder, { recursive: true });
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    HOME: profile,
    USERPROFILE: profile,
    APPDATA: roaming,
    LOCALAPPDATA: local,
    CODEX_HOME: NodePath.join(profile, ".codex"),
    CLAUDE_CONFIG_DIR: NodePath.join(profile, ".claude"),
  };
  // As the desktop app, which leaves these to the start settings.
  for (const name of Object.keys(env)) {
    if (/^(OCEAN_|VITE_)/i.test(name)) delete env[name];
  }
  return { profile, env };
}

export interface DesktopServer {
  readonly port: number;
  /** A browser session made with the app's credential. */
  readonly cookie: string;
  /** Milliseconds from starting the process to its ready line. */
  readonly readyAfter: number;
  readonly pid: number;
  output(): string;
  /** Sends a message as the app does on its telemetry pipe. */
  telemetry(message: object): void;
  /** What the server has asked of the app on the control pipe, oldest first. */
  control(): Array<Record<string, unknown>>;
  /** A bearer token made the way the app's window makes one. */
  bearer(): Promise<string>;
  /** Ends the process as the app does on Windows, with everything under it. */
  stop(): Promise<void>;
}

export interface Start {
  readonly kind: Kind;
  readonly rustBin: string;
  readonly webDir: string;
  /** The Ocean home named in the start settings. */
  readonly home: string;
  readonly env: NodeJS.ProcessEnv;
  /** A port to use again, as cookies are named after it. */
  readonly port?: number;
  /** Without it the app cannot rotate its token, as older apps did not. */
  readonly rotate?: boolean;
  readonly settings?: Record<string, unknown>;
  /** What runs the Node server and helpers: the app's own executable, or Node. */
  readonly node?: string;
  /**
   * Starts on a home that does not exist yet, to see a first start. Otherwise
   * its settings must have every agent off or fake.
   */
  readonly firstStart?: boolean;
}

export class Exited extends Error {
  readonly code: number | null;
  readonly output: string;
  constructor(code: number | null, output: string) {
    super(`the server ended with ${code}:\n${output.slice(-3000)}`);
    this.code = code;
    this.output = output;
  }
}

/** The token the app derives from its secret for the present 12 hours. */
const rotatingToken = (secret: string) =>
  NodeCrypto.createHmac("sha256", secret)
    .update(`ocean-desktop-bootstrap:${Math.floor(Date.now() / (12 * 60 * 60 * 1000))}`)
    .digest("hex");

export async function startDesktop(options: Start): Promise<DesktopServer> {
  const root = NodePath.dirname(options.home);
  const userdata = NodePath.join(options.home, "userdata");
  if (options.firstStart) {
    if (NodeFS.existsSync(userdata)) throw new Error(`not a first start: ${userdata} exists`);
  } else {
    assertFakeAgents(root, NodePath.join(userdata, "settings.json"));
  }
  const env = guardEnvironment(root, options.env);
  const port = options.port ?? (await freePort());
  const token = NodeCrypto.randomBytes(24).toString("hex");
  const secret = options.rotate === false ? undefined : NodeCrypto.randomBytes(32).toString("hex");
  const settings = {
    mode: "desktop",
    noBrowser: true,
    port,
    oceanHome: options.home,
    host: "127.0.0.1",
    desktopBootstrapToken: token,
    ...(secret === undefined ? {} : { desktopBootstrapSecret: secret }),
    shellEnvironmentPrepared: true,
    tailscaleServeEnabled: false,
    tailscaleServePort: 443,
    desktopTelemetryFd: 4,
    desktopTelemetryControlFd: 5,
    desktopBrowserFd: 6,
    desktopBrowserControlFd: 7,
    ...options.settings,
  };
  const argv = ["--bootstrap-fd", "3"];
  const node = options.node ?? process.execPath;
  const startedAt = performance.now();
  const child = NodeChildProcess.spawn(
    options.kind === "rust" ? options.rustBin : node,
    options.kind === "rust" ? [...argv, "--web-dir", options.webDir] : [nodeBundle, ...argv],
    {
      cwd: env.USERPROFILE,
      env: {
        ...env,
        ...(options.kind === "node" && options.node !== undefined
          ? { ELECTRON_RUN_AS_NODE: "1" }
          : {}),
        OCEAN_SPEECH_WORKER: nodeBundle,
        OCEAN_SPEECH_NODE: node,
      },
      stdio: ["ignore", "pipe", "pipe", "pipe", "pipe", "pipe", "pipe", "pipe"],
    },
  );
  const pipe = (number: number) => child.stdio[number] as unknown as NodeStream.Duplex;
  let output = "";
  let readyAfter: number | undefined;
  child.stdout!.on("data", (chunk) => (output += String(chunk)));
  child.stderr!.on("data", (chunk) => (output += String(chunk)));
  let control = "";
  pipe(5).on("data", (chunk) => {
    control += String(chunk);
    if (readyAfter === undefined && /"type":"serverReady"/.test(control)) {
      readyAfter = performance.now() - startedAt;
    }
  });
  pipe(7).on("data", () => {});
  for (const number of [3, 4, 5, 6, 7]) pipe(number).on("error", () => {});
  pipe(3).end(`${JSON.stringify(settings)}\n`);

  const exited = new Promise<number | null>((resolve) => child.once("exit", resolve));
  // A first start migrates its database, which takes minutes on a busy PC.
  const deadline = Date.now() + 240_000;
  while (readyAfter === undefined) {
    if (child.exitCode !== null) throw new Exited(child.exitCode, output);
    if (Date.now() > deadline) {
      child.kill();
      throw new Error(`${options.kind} was not ready:\n${output.slice(-3000)}`);
    }
    await sleep(20);
  }

  const credential = () => (secret === undefined ? token : rotatingToken(secret));
  const signIn = await fetch(`http://127.0.0.1:${port}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential: credential() }),
  });
  const cookie = signIn.headers.getSetCookie()[0]?.split(";")[0];
  if (!signIn.ok || !cookie) {
    child.kill();
    throw new Error(`${options.kind} sign-in failed: ${signIn.status} ${await signIn.text()}`);
  }

  return {
    port,
    cookie,
    readyAfter,
    pid: child.pid!,
    output: () => output,
    telemetry: (message) => void pipe(4).write(`${JSON.stringify(message)}\n`),
    control: () =>
      control
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line) as Record<string, unknown>),
    bearer: async () => {
      const response = await fetch(`http://127.0.0.1:${port}/oauth/token`, {
        method: "POST",
        headers: { "content-type": "application/x-www-form-urlencoded" },
        body: new URLSearchParams({
          grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
          subject_token: credential(),
          subject_token_type: "urn:ocean:params:oauth:token-type:environment-bootstrap",
          requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
        }),
      });
      const body = (await response.json()) as { access_token?: string };
      if (!body.access_token) throw new Error(`no access token: ${JSON.stringify(body)}`);
      return body.access_token;
    },
    stop: async () => {
      if (child.exitCode !== null) return;
      // The app runs this on Windows. Only the process started here is named.
      NodeChildProcess.spawnSync("taskkill", ["/pid", String(child.pid), "/T", "/F"]);
      await exited;
    },
  };
}
