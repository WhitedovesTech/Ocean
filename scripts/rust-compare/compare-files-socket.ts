#!/usr/bin/env node
// Browses folders and asks what paths are, on the Node server and the Rust
// server, over their real sockets.
//
//   node scripts/rust-compare/compare-files-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("files");

const root = NodePath.join(run, "tree");
const write = (path: string, contents: string | Buffer) => {
  const target = NodePath.join(root, path);
  NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
  NodeFS.writeFileSync(target, contents);
};
for (const name of [
  "Alpha",
  "beta",
  "item2",
  "item10",
  "item1",
  "_x",
  ".hidden",
  "Éclair",
  "a b",
]) {
  NodeFS.mkdirSync(NodePath.join(root, name), { recursive: true });
}
write("file.txt", "text");
write("empty", "");
write("image", Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
write("script", "#!/usr/bin/env -S python3\nprint()\n");
write("shell", "#!/bin/bash\n");
write("tool", "#!/usr/bin/env FOO=1 node\n");
write("notes", "no header");
write("doc", "%PDF-1.4");
const junction = NodePath.join(root, "linked");
if (
  NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", junction, NodePath.join(root, "beta")])
    .status
) {
  throw new Error("junction setup failed");
}

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, port);
  try {
    const socket = await connect(server);
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => (key === "cause" ? undefined : part)),
      );
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const result = outcomeOf(await on.call(tag, payload), normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };
    const browse = (name: string, payload: Json) =>
      call(`browse ${name}`, "filesystem.browse", payload);
    await browse("whole folder", { partialPath: `${root}\\` });
    await browse("forward slashes", { partialPath: `${root.replaceAll("\\", "/")}/` });
    await browse("prefix", { partialPath: NodePath.join(root, "item") });
    await browse("prefix in another case", { partialPath: NodePath.join(root, "AL") });
    await browse("hidden prefix", { partialPath: NodePath.join(root, ".h") });
    await browse("relative", { partialPath: "./", cwd: root });
    await browse("relative above", { partialPath: "../", cwd: NodePath.join(root, "beta") });
    await browse("relative without a folder", { partialPath: "./" });
    await browse("home", { partialPath: "~/" });
    await browse("missing folder", { partialPath: `${root}\\nowhere\\` });
    await browse("a file", { partialPath: `${root}\\file.txt\\` });
    await browse("blank", { partialPath: "  " });
    await browse("no path", {});

    const metadata = (name: string, paths: unknown) =>
      call(`metadata ${name}`, "filesystem.getMetadata", { paths } as Json);
    const at = (name: string) => NodePath.join(root, name);
    await metadata("kinds", [
      at("file.txt"),
      at("beta"),
      at("linked"),
      at("empty"),
      at("none"),
      "relative/path",
      "\\\\ocean-no-such-host\\share",
      "~/",
    ]);
    await metadata("headers", ["image", "script", "shell", "tool", "notes", "doc"].map(at));
    await metadata("repeated", [at("file.txt"), at("file.txt")]);
    const bash = root
      .replace(/^(.):/, (_, drive: string) => `/${drive.toLowerCase()}`)
      .replaceAll("\\", "/");
    await metadata("git bash drive", [`${bash}/file.txt`]);
    await metadata("none given", []);
    await metadata(
      "too many",
      Array.from({ length: 65 }, () => root),
    );
    await metadata("not a list", "x");

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("browse without permission", "filesystem.browse", { partialPath: root }, narrow);
    await call("metadata without permission", "filesystem.getMetadata", { paths: [root] }, narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node", 4983);
const rust = await ask("rust", 4984);
const failed = compareSteps("Files", node, rust, args.includes("--show"));
NodeFS.rmdirSync(junction);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
