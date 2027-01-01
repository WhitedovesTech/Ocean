// oxlint-disable effecttsgo/node-builtin-import -- Effect's realPath keeps the requested letter case.
import * as NodeFSP from "node:fs/promises";

import * as Effect from "effect/Effect";
import * as Path from "effect/Path";

import * as ServerConfig from "../config.ts";
import { isWithinRoot } from "../workspace/KnownWorkspaces.ts";

/** Builds a check for the server's own state files, which client file reads do not serve. */
export const makeIsServerInternalPath = Effect.gen(function* () {
  const config = yield* ServerConfig.ServerConfig;
  const path = yield* Path.Path;
  // Native realpath returns the on-disk letter case.
  const realPath = (value: string) =>
    Effect.promise(() => NodeFSP.realpath(value).catch(() => path.resolve(value)));
  return Effect.fn("ServerInternalPaths.isServerInternalPath")(function* (filePath: string) {
    const [file, stateDir, secretsDir] = yield* Effect.all(
      [realPath(filePath), realPath(config.stateDir), realPath(config.secretsDir)],
      { concurrency: "unbounded" },
    );
    return (
      isWithinRoot(path, file, secretsDir) ||
      (path.dirname(file) === stateDir && path.basename(file).includes(".sqlite")) ||
      // macOS does not resolve `/dev/fd/N` to the open file's path.
      isWithinRoot(path, file, "/dev/fd")
    );
  });
});

/**
 * Whether an open file is one of the server's own, whatever name opened it: anything under
 * `secrets`, or a database beside it. A hard link, or a link swapped after the path check, leads
 * here under another name. Other hard links stay readable.
 */
export const makeIsServerInternalFile = Effect.gen(function* () {
  const config = yield* ServerConfig.ServerConfig;
  const path = yield* Path.Path;
  return (opened: { readonly dev: bigint; readonly ino: bigint }) =>
    Effect.promise(async () => {
      const entries = (folder: string) =>
        NodeFSP.readdir(folder, { withFileTypes: true }).catch(() => []);
      const same = async (file: string) => {
        const own = await NodeFSP.stat(file, { bigint: true }).catch(() => null);
        return own !== null && own.dev === opened.dev && own.ino === opened.ino;
      };
      for (const entry of await entries(config.stateDir)) {
        if (
          entry.name.includes(".sqlite") &&
          (await same(path.join(config.stateDir, entry.name)))
        ) {
          return true;
        }
      }
      const folders = [config.secretsDir];
      for (let folder = folders.pop(); folder !== undefined; folder = folders.pop()) {
        for (const entry of await entries(folder)) {
          const child = path.join(folder, entry.name);
          if (entry.isDirectory()) folders.push(child);
          else if (await same(child)) return true;
        }
      }
      return false;
    });
});
