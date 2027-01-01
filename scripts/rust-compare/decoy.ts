// Another application's folder beside Ocean's, filled with made-up data, and
// the checks that nothing in it was opened, changed or copied. Used by the two
// proofs; Windows only.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** The settings of a test home: Codex is the stand-in, Claude is off. */
export function fakeAgentSettings(folder: string) {
  const fake = NodePath.join(folder, "fake-codex.cmd");
  NodeFS.writeFileSync(
    fake,
    `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
  );
  return JSON.stringify({
    providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
  });
}

/** Every entry under `folder` with what would differ had it been written. */
function snapshot(folder: string) {
  const entries: Record<string, unknown> = {};
  const walk = (path: string) => {
    const stat = NodeFS.lstatSync(path, { bigint: true });
    entries[NodePath.relative(folder, path) || "."] = {
      size: String(stat.size),
      modified: String(stat.mtimeNs),
      changed: String(stat.ctimeNs),
      created: String(stat.birthtimeNs),
      ...(stat.isFile()
        ? {
            sha256: NodeCrypto.createHash("sha256").update(NodeFS.readFileSync(path)).digest("hex"),
          }
        : {}),
    };
    if (stat.isDirectory()) {
      for (const child of NodeFS.readdirSync(path)) walk(NodePath.join(path, child));
    }
  };
  walk(folder);
  return entries;
}

export interface Watched {
  /** Ends the watch and says what happened to the folders since it began. */
  end(): Promise<{ files: number; opened: string[]; unchanged: boolean }>;
}

/**
 * Watches `folders` until `end`: a file another process opens for its data is
 * reported, and afterwards every entry is compared with what it was.
 */
export async function watch(scratch: string, folders: string[]): Promise<Watched> {
  const before = JSON.stringify(folders.map(snapshot));
  const watchers = folders.map((folder, index) => {
    const stop = NodePath.join(scratch, `watch-${index}.stop`);
    const report = NodePath.join(scratch, `watch-${index}.txt`);
    NodeFS.rmSync(stop, { force: true });
    NodeFS.rmSync(report, { force: true });
    const script = NodePath.join(import.meta.dirname, "watch-opens.ps1");
    const child = NodeChildProcess.spawn(
      "powershell",
      ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script, folder, stop, report],
      { stdio: ["ignore", "inherit", "inherit"] },
    );
    return { stop, report, child };
  });
  // The watcher may be writing its report while it is read.
  const read = (path: string) => {
    try {
      return NodeFS.readFileSync(path, "utf8");
    } catch {
      return "";
    }
  };
  for (const one of watchers) {
    const deadline = Date.now() + 60_000;
    while (!read(one.report).includes("armed")) {
      if (Date.now() > deadline || one.child.exitCode !== null) {
        throw new Error("the watcher did not start");
      }
      await sleep(100);
    }
  }
  return {
    end: async () => {
      let files = 0;
      const opened: string[] = [];
      for (const one of watchers) {
        NodeFS.writeFileSync(one.stop, "");
        if (one.child.exitCode === null) {
          await new Promise((resolve) => one.child.once("exit", resolve));
        }
        const report = read(one.report);
        files += Number(/armed (\d+)/.exec(report)?.[1] ?? 0);
        opened.push(...report.split(/\r?\n/).filter((line) => line.startsWith("opened ")));
      }
      return { files, opened, unchanged: JSON.stringify(folders.map(snapshot)) === before };
    },
  };
}
