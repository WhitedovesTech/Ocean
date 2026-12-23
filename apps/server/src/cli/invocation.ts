import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Option from "effect/Option";
import * as Path from "effect/Path";

import type { ServerInstallation } from "@ocean/contracts";
import * as HostProcess from "@ocean/shared/HostProcess";
import { resolveCommandPath } from "@ocean/shared/shell";

import {
  findPosixLauncher,
  readPosixLauncherTarget,
  resolveLauncherPath,
} from "../cloud/pinnedRuntime.ts";

const PINNED_RUNTIME_ENTRY = /^(.*)\/runtime\/versions\/[^/]+\/ocean$/;
const MAX_SYMLINK_HOPS = 40;

/** Follows a chain of links to the one that points into a runtime/versions dir, like the kernel would. */
const followLauncherSymlinks = Effect.fn("invocation.followLauncherSymlinks")(function* (
  launchedAs: string,
) {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  let current = launchedAs;
  for (let hop = 0; hop < MAX_SYMLINK_HOPS; hop++) {
    const link = yield* fs.readLink(current).pipe(Effect.option);
    if (Option.isNone(link)) return undefined;
    // A relative target resolves from the link's real directory, not the spelling that reached it.
    const realDir = yield* fs.realPath(path.dirname(current)).pipe(Effect.option);
    if (Option.isNone(realDir)) return undefined;
    const target = path.resolve(realDir.value, link.value);
    if (PINNED_RUNTIME_ENTRY.test(target)) {
      return { launcher: path.join(realDir.value, path.basename(current)), target };
    }
    current = target;
  }
  return undefined;
});

/** A launcher script execs the runtime itself, so look for the script that runs it. */
const findLauncherScript = Effect.fn("invocation.findLauncherScript")(function* (
  launchedAs: string,
  versionsDir: string,
) {
  const launcher = yield* findPosixLauncher({ launchedAs, versionsDir });
  // None for a runtime started directly, as SSH launches do, or through a copy.
  if (launcher === undefined) return undefined;
  const target = yield* readPosixLauncherTarget(launcher);
  return target === undefined ? undefined : { launcher, target };
});

/** The downloaded executable, or the script a source checkout or the desktop app runs. */
export const resolveEntryPath = Effect.gen(function* () {
  if (yield* HostProcess.IsExecutable) return yield* HostProcess.ExecutablePath;
  return (yield* HostProcess.Arguments)[1] ?? "";
});

/** Only a launcher around a downloaded runtime can update itself. */
export const resolveServerInstallation = Effect.gen(function* () {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  const entry = yield* fs.realPath(yield* resolveEntryPath);
  const runtime = PINNED_RUNTIME_ENTRY.exec(entry);
  if (!runtime) return null;
  const launchedAs = yield* resolveLauncherPath;
  if (launchedAs === undefined) return null;
  const isLink = yield* fs.readLink(launchedAs).pipe(Effect.isSuccess);
  const found = isLink
    ? yield* followLauncherSymlinks(launchedAs)
    : yield* findLauncherScript(launchedAs, path.join(runtime[1] || "/", "runtime/versions"));
  if (found === undefined) return null;
  const { launcher, target } = found;
  // Keep the home as the launcher spells it; `ocean update` only repoints launchers into that spelling.
  const linked = PINNED_RUNTIME_ENTRY.exec(target);
  if (!linked || (yield* fs.realPath(linked[1] || "/")) !== (runtime[1] || "/")) return null;
  return {
    kind: "ocean-launcher",
    launcher,
    baseDir: linked[1] || "/",
  } satisfies ServerInstallation;
}).pipe(Effect.orElseSucceed(() => null));

const shellWord = (value: string) =>
  /^[\w@%+=:,./-]+$/.test(value) ? value : `'${value.replaceAll("'", `'"'"'`)}'`;

/** PowerShell also treats typographic quotes as delimiters; escape them and suppress expansion. */
const powershellWord = (value: string) =>
  `"${value
    .replaceAll("`", "``")
    .replaceAll("$", "`$")
    .replace(/["\u201C\u201D\u201E]/g, "$&$&")}"`;

export const hostShellWord = (platform: NodeJS.Platform, value: string) =>
  platform === "win32" ? powershellWord(value) : shellWord(value);

/** Script installs have no single launcher; desktop shims and standalone binaries do. */
const resolveInstallLauncher = Effect.gen(function* () {
  const fs = yield* FileSystem.FileSystem;
  const shim = (yield* HostProcess.Environment).OCEAN_CLI_PATH?.trim();
  if (shim && (yield* fs.exists(shim).pipe(Effect.orElseSucceed(() => false)))) {
    return Option.some(shim);
  }
  return (yield* HostProcess.IsExecutable)
    ? Option.some(yield* HostProcess.ExecutablePath)
    : Option.none<string>();
});

/**
 * Uses this install's `ocean` on PATH or its absolute launcher path.
 * Arguments are quoted for POSIX shells or PowerShell on Windows.
 */
export const resolveHostCliCommand = Effect.fn("invocation.resolveHostCliCommand")(function* (
  subcommand: string,
  args: ReadonlyArray<string> = [],
  systemPathOnly = false,
) {
  const platform = yield* HostProcess.Platform;
  const withArgs = (prefix: string) =>
    // An empty subcommand names the root `ocean` command.
    [prefix.trimEnd(), ...args.map((arg) => hostShellWord(platform, arg))].join(" ");
  const command = `ocean ${subcommand}`;
  const onPath = yield* resolveCommandPath("ocean");
  if (onPath !== null) {
    const path = yield* Path.Path;
    const shim = (yield* HostProcess.Environment).OCEAN_CLI_PATH?.trim();
    const fs = yield* FileSystem.FileSystem;
    const real = (file: string) => fs.realPath(file).pipe(Effect.orElseSucceed(() => null));
    // Windows `ocean.cmd` shims are text files that never realpath to the executable they run.
    const own = shim
      ? yield* real(shim)
      : platform !== "win32" && (yield* HostProcess.IsExecutable)
        ? yield* resolveEntryPath.pipe(
            Effect.flatMap((entry) =>
              real(entry).pipe(Effect.map((resolved) => resolved ?? entry)),
            ),
          )
        : null;
    const realOnPath = own === null ? null : yield* real(onPath);
    const launcherTarget =
      own === null || realOnPath === null || realOnPath === own || platform === "win32"
        ? undefined
        : yield* readPosixLauncherTarget(realOnPath);
    const matchesLauncher =
      launcherTarget !== undefined &&
      path.isAbsolute(launcherTarget) &&
      (yield* real(launcherTarget)) === own;
    if (own === null || realOnPath === own || matchesLauncher) {
      const searchPath = (yield* HostProcess.Environment).PATH ?? "";
      // With an empty or relative PATH entry, plain `ocean` depends on the directory it runs from.
      const cwdDependent =
        platform !== "win32" &&
        searchPath.length > 0 &&
        searchPath.split(":").some((entry) => !path.isAbsolute(entry));
      const outsideSystemPath =
        systemPathOnly && !ROOT_PATH_DIRECTORIES.includes(path.dirname(onPath));
      if (!cwdDependent && !outsideSystemPath)
        return { command: withArgs(command), launcher: false };
      const quoted = hostShellWord(platform, path.resolve(onPath));
      return { command: withArgs(`${quoted} ${subcommand}`), launcher: false };
    }
  }
  const launcher = yield* resolveInstallLauncher;
  if (Option.isNone(launcher)) return { command: withArgs(command), launcher: false };
  // PowerShell runs a quoted path only through the call operator.
  const quoted = hostShellWord(platform, launcher.value);
  const call = platform === "win32" ? `& ${quoted}` : quoted;
  return { command: withArgs(`${call} ${subcommand}`), launcher: true };
});

/** A hint's command, run against the caller's `--base-dir` when one was given. */
export const resolveHostCliHint = (
  subcommand: string,
  baseDir: Option.Option<string>,
  args: ReadonlyArray<string> = [],
) =>
  resolveHostCliCommand(subcommand, [
    ...Option.match(baseDir, { onNone: () => [], onSome: (dir) => ["--base-dir", dir] }),
    ...args,
  ]).pipe(Effect.map(({ command }) => command));

/**
 * `sudo` resets PATH on most distributions, which drops a user-installed `ocean` or
 * Node, so the command carries PATH through unless Node is on root's PATH too. An
 * absolute launcher needs neither.
 */
export const resolveRootCliCommand = Effect.fn("invocation.resolveRootCliCommand")(function* (
  subcommand: string,
  args: ReadonlyArray<string> = [],
) {
  const executablePath = yield* HostProcess.ExecutablePath;
  const systemNode = ROOT_PATH_DIRECTORIES.some((directory) =>
    executablePath.startsWith(`${directory}/`),
  );
  const { command, launcher } = yield* resolveHostCliCommand(subcommand, args, systemNode);
  return launcher || systemNode ? `sudo ${command}` : `sudo env "PATH=$PATH" ${command}`;
});

const ROOT_PATH_DIRECTORIES = [
  "/usr/local/sbin",
  "/usr/local/bin",
  "/usr/sbin",
  "/usr/bin",
  "/sbin",
  "/bin",
];
