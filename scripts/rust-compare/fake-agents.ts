// Keeps every test away from real agent programs and from CLIs that act with a
// person's sign-in: stand-ins that only fail come before them on PATH, a test
// home must say its agents are off or fake before a server starts on it, and
// nothing of the running person's or agent's environment is handed on.
//
// The servers add the registry's folders to PATH behind what they are given, so
// being first is what keeps the real programs out of reach.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

const PROGRAMS = [
  "agent",
  "agy",
  "claude",
  "codex",
  "cursor-agent",
  "fx",
  "gh",
  "grok",
  "kiro-cli",
  "muse",
  "op",
  "opencode",
  "pi",
  "tailscale",
];

const under = (folder: string, path: string) =>
  `${NodePath.resolve(path)}\\`
    .toLowerCase()
    .startsWith(`${NodePath.resolve(folder)}\\`.toLowerCase());

/** Writes the stand-ins into `folder`. A program search by name only finds an `.exe`. */
function writeStubs(folder: string): void {
  NodeFS.mkdirSync(folder, { recursive: true });
  let built: string | undefined;
  for (const name of PROGRAMS) {
    NodeFS.writeFileSync(NodePath.join(folder, `${name}.cmd`), "@echo off\r\nexit /b 1\r\n");
    const program = NodePath.join(folder, `${name}.exe`);
    if (NodeFS.existsSync(program)) continue;
    if (built === undefined) {
      NodeChildProcess.execFileSync("rustc", [
        NodePath.join(import.meta.dirname, "provider-refuse-shim.rs"),
        "-o",
        program,
      ]);
      built = program;
    } else {
      NodeFS.copyFileSync(built, program);
    }
  }
}

/** `path` with the stand-ins ahead of everything a test did not put there itself. */
export function guardPath(root: string, path: string) {
  const stubs = NodePath.join(root, "no-agents");
  writeStubs(stubs);
  const entries = path.split(";").filter((entry) => entry !== "" && entry !== stubs);
  return [
    ...entries.filter((entry) => under(root, entry)),
    stubs,
    ...entries.filter((entry) => !under(root, entry)),
  ].join(";");
}

/**
 * Refuses to start a server whose PATH would find a real program: each name has
 * to be found first in a folder the test made under `root`.
 */
export function assertStandIns(root: string, env: NodeJS.ProcessEnv): void {
  const folders = (env.PATH ?? env.Path ?? "").split(";").filter((entry) => entry !== "");
  for (const name of PROGRAMS) {
    const found = folders.find((folder) =>
      [".exe", ".cmd"].some((extension) =>
        NodeFS.existsSync(NodePath.join(folder, `${name}${extension}`)),
      ),
    );
    if (found === undefined || !under(root, found)) {
      throw new Error(
        `refusing to start a test server: '${name}' has no stand-in first on PATH (${found ?? "none"})`,
      );
    }
  }
}

/** The environment with PATH guarded, under both spellings Windows may hold. */
export function guardEnvironment<Env extends NodeJS.ProcessEnv>(root: string, env: Env): Env {
  const path = guardPath(root, env.PATH ?? env.Path ?? "");
  return { ...env, PATH: path, Path: path };
}

/** What a program needs from Windows and the toolchain; everything else stays behind. */
const KEPT =
  /^(SystemRoot|SystemDrive|windir|ComSpec|PATHEXT|PATH|NUMBER_OF_PROCESSORS|PROCESSOR_\w+|OS|ProgramData|ProgramFiles.*|ProgramW6432|CommonProgram.*|ALLUSERSPROFILE|COMPUTERNAME|DriverData|PUBLIC|RUSTUP_HOME|CARGO_HOME|DEBUG_RUST)$/i;

/**
 * A test's own folders under `root`, a guarded PATH, and none of the running
 * person's variables or tokens. `CLAUDE_CONFIG_DIR` stays unset (the home covers
 * it): setting it changes what Claude's messages say.
 */
export function testEnvironment(root: string, base: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  // Short names: a test's workspaces sit several folders below, and Windows paths run out.
  const home = NodePath.join(root, "h");
  const temp = NodePath.join(root, "t");
  const roaming = NodePath.join(home, "AppData", "Roaming");
  const local = NodePath.join(home, "AppData", "Local");
  for (const folder of [temp, roaming, local]) NodeFS.mkdirSync(folder, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(home, ".gitconfig"),
    "[core]\n\tlongpaths = true\n[init]\n\tdefaultBranch = main\n" +
      "[user]\n\tname = Test\n\temail = test@example.invalid\n",
  );
  const environment: NodeJS.ProcessEnv = {};
  for (const [name, value] of Object.entries(base)) {
    if (KEPT.test(name)) environment[name.toUpperCase() === "PATH" ? "PATH" : name] = value;
  }
  // The toolchain lives in the real home; a comparison builds its shims with it.
  const real = base.USERPROFILE ?? base.HOME;
  if (real !== undefined) {
    environment.RUSTUP_HOME ??= NodePath.join(real, ".rustup");
    environment.CARGO_HOME ??= NodePath.join(real, ".cargo");
  }
  const { root: drive } = NodePath.parse(home);
  Object.assign(environment, {
    HOME: home,
    USERPROFILE: home,
    HOMEDRIVE: drive.slice(0, 2),
    HOMEPATH: home.slice(2),
    APPDATA: roaming,
    LOCALAPPDATA: local,
    CODEX_HOME: NodePath.join(home, ".codex"),
    TEMP: temp,
    TMP: temp,
    OCEAN_TEST_ROOT: root,
  });
  return guardEnvironment(root, environment);
}

/**
 * Runs the calling script again inside a test environment, and exits with what
 * it returns. Does nothing in that second run. The test home is made under the
 * script's `--work-dir`, else the temporary folder; `OCEAN_TEST_PARENT` names
 * that folder for output that has to outlive the home.
 */
export function runInTestHome(): void {
  if (process.env.OCEAN_TEST_ROOT !== undefined) return;
  const flag = process.argv.indexOf("--work-dir");
  const parent = NodePath.resolve(flag === -1 ? NodeOS.tmpdir() : process.argv[flag + 1]!);
  NodeFS.mkdirSync(parent, { recursive: true });
  const root = NodeFS.mkdtempSync(NodePath.join(parent, "th-"));
  const { status } = NodeChildProcess.spawnSync(
    process.execPath,
    [...process.execArgv, ...process.argv.slice(1)],
    {
      env: { ...testEnvironment(root, process.env), OCEAN_TEST_PARENT: parent },
      stdio: "inherit",
    },
  );
  try {
    NodeFS.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  } catch {
    // A program that is still closing keeps its folder; the next run makes a new one.
  }
  process.exit(status ?? 1);
}

/**
 * Refuses a settings file under which a server could start a real agent: both
 * agents that are on unless said otherwise must be off or fake, and so must
 * every other one it switches on.
 */
export function assertFakeAgents(root: string, settingsFile: string) {
  const refuse = (why: string) => {
    throw new Error(`refusing to start a test server: ${why} (${settingsFile})`);
  };
  if (!NodeFS.existsSync(settingsFile)) refuse("the test home has no fake agent settings");
  interface Agent {
    readonly enabled?: boolean;
    readonly binaryPath?: string;
    readonly config?: { readonly enabled?: boolean; readonly binaryPath?: string };
  }
  const settings = JSON.parse(NodeFS.readFileSync(settingsFile, "utf8")) as {
    providers?: Record<string, Agent>;
    providerInstances?: Record<string, Agent>;
  };
  const fake = (program: string | undefined) =>
    program !== undefined &&
    (under(root, program) || /^fake[-_]/i.test(NodePath.basename(program)));
  const off = (agent: Agent) => agent.enabled === false || agent.config?.enabled === false;
  for (const name of ["codex", "claudeAgent"]) {
    const agent = settings.providerInstances?.[name] ?? settings.providers?.[name];
    if (!agent) refuse(`${name} is left on with its real program`);
  }
  for (const [name, agent] of [
    ...Object.entries(settings.providers ?? {}),
    ...Object.entries(settings.providerInstances ?? {}),
  ]) {
    if (off(agent)) continue;
    const program = agent.config?.binaryPath ?? agent.binaryPath;
    // An agent with no program named stays at its default, which is off for
    // all but the two above.
    if (program === undefined && !["codex", "claudeAgent"].includes(name)) continue;
    if (!fake(program)) refuse(`${name} would run ${program ?? "its real program"}`);
  }
}

/** Refuses a settings file that names a program from outside `folders`. */
export function checkProviderSettings(stateDir: string, folders: ReadonlyArray<string>): void {
  const file = NodePath.join(stateDir, "settings.json");
  if (!NodeFS.existsSync(file)) return;
  type Json = Record<string, unknown>;
  const record = (value: unknown): Json | undefined =>
    value !== null && typeof value === "object" && !Array.isArray(value)
      ? (value as Json)
      : undefined;
  let settings: Json | undefined;
  try {
    settings = record(JSON.parse(NodeFS.readFileSync(file, "utf8")));
  } catch {
    return;
  }
  const entries = [
    ...Object.entries(record(settings?.providers) ?? {}),
    ...Object.entries(record(settings?.providerInstances) ?? {}).map(
      ([id, entry]) => [id, record(entry)?.config] as const,
    ),
  ];
  for (const [id, value] of entries) {
    const config = record(value);
    for (const program of [config?.binaryPath, config?.commandPath]) {
      // A bare name is looked up on PATH, where the stand-ins come first.
      if (typeof program !== "string" || !/[\\/]/.test(program)) continue;
      if (!folders.some((folder) => under(folder, program))) {
        throw new Error(
          `refusing to start: provider '${id}' names a program outside ${folders.join(" and ")}`,
        );
      }
    }
  }
}
