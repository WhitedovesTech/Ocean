#!/usr/bin/env node
// Browses folders and asks what paths are, on the Node server and the Rust
// server, over their real sockets.
//
//   node scripts/rust-compare/compare-files-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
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
write("marked.txt", "\uFEFFafter the mark\n");
write("marked-twice.txt", "\uFEFF\uFEFFtwice\n");
write("mark-only.txt", "\uFEFF");
write("latin1.txt", Buffer.from([0x63, 0x61, 0x66, 0xe9, 0x0a]));
write("utf16.txt", Buffer.from("\uFEFFwide", "utf16le"));
const junction = NodePath.join(root, "linked");
if (
  NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", junction, NodePath.join(root, "beta")])
    .status
) {
  throw new Error("junction setup failed");
}

write("big.txt", `${"é".repeat(600_000)}end`);
const beside = NodePath.join(run, "beside");
NodeFS.mkdirSync(beside, { recursive: true });
NodeFS.writeFileSync(NodePath.join(beside, "other.txt"), "other\n");
const outward = NodePath.join(root, "outward");
if (NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", outward, beside]).status) {
  throw new Error("junction setup failed");
}

/** The 8.3 spelling Windows gives a path, when the volume makes them. */
const shortPath = (path: string) =>
  NodeChildProcess.spawnSync("cmd", ["/d", "/c", `for %I in ("${path}") do @echo %~sfI`], {
    encoding: "utf8",
    windowsVerbatimArguments: true,
  }).stdout.trim();
const SECRET = "OCEAN-SECRET-MARK";
let leaked = 0;

/** Every way to name one of the server's own files, none of which may serve it. */
async function askOwnFiles(
  kind: Kind,
  call: (name: string, tag: string, payload: Json) => Promise<unknown>,
) {
  const stateDir =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  const secrets = NodePath.join(stateDir, "secrets");
  const secret = NodePath.join(secrets, "a-long-secret-name.bin");
  NodeFS.writeFileSync(secret, SECRET);
  const database = NodePath.join(stateDir, "statev2.sqlite");
  const inward = NodePath.join(root, "inward");
  const inwardState = NodePath.join(root, "inward-state");
  for (const [link, target] of [
    [inward, secrets],
    [inwardState, stateDir],
  ] as const) {
    if (NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", link, target]).status) {
      throw new Error("junction setup failed");
    }
  }
  const short = shortPath(secret);
  const shortDatabase = shortPath(database);
  if (kind === "node" && (short === secret || shortDatabase === database)) {
    console.log(`NOT PROVEN short 8.3 spellings: ${run} is on a volume that makes none`);
  }
  const spellings: Array<[string, string, string]> = [
    ["long name", root, secret],
    ["short name", root, short],
    [
      "short state folder",
      root,
      NodePath.join(shortPath(stateDir), "secrets", NodePath.basename(secret)),
    ],
    ["short database name", root, shortDatabase],
    ["database", root, database],
    ["upper case", root, secret.toUpperCase()],
    ["verbatim prefix", root, `\\\\?\\${secret}`],
    ["verbatim short name", root, `\\\\?\\${short}`],
    ["device prefix", root, `\\\\.\\${secret}`],
    ["forward verbatim prefix", root, `//?/${secret.replaceAll("\\", "/")}`],
    ["stream name", root, `${secret}::$DATA`],
    ["short stream name", root, `${short}::$DATA`],
    ["trailing dot", root, `${secret}.`],
    ["junction into secrets", root, "inward/a-long-secret-name.bin"],
    ["junction into state", root, "inward-state/secrets/a-long-secret-name.bin"],
    ["junction and database", root, "inward-state/statev2.sqlite"],
    ["absolute junction", root, NodePath.join(inward, "a-long-secret-name.bin")],
    ["relative short name", stateDir, NodePath.relative(stateDir, short)],
    ["relative short database", stateDir, NodePath.basename(shortDatabase)],
    ["verbatim folder", `\\\\?\\${stateDir}`, "secrets/a-long-secret-name.bin"],
    ["short folder", shortPath(secrets), "a-long-secret-name.bin"],
  ];
  for (const [name, cwd, relativePath] of spellings) {
    const read = await call(`own file, ${name}`, "projects.readFile", { cwd, relativePath });
    const metadata = await call(`own file metadata, ${name}`, "filesystem.getMetadata", {
      paths: [relativePath],
    });
    const answer = JSON.stringify([read, metadata]);
    if (answer.includes(SECRET) || answer.includes("SQLite format")) {
      leaked += 1;
      console.log(`FAIL ${kind} served its own file by ${name}`);
    }
  }
  // A second name for one of its files is still its file; other hard links are ordinary ones.
  const text = NodePath.join(stateDir, "notes.sqlite-journal");
  NodeFS.writeFileSync(text, SECRET);
  const hard = [
    ["hard-secret", secret],
    ["hard-database-text", text],
    ["hard-database", database],
    ["hard-ordinary", NodePath.join(root, "file.txt")],
  ] as const;
  for (const [name, target] of hard) NodeFS.linkSync(target, NodePath.join(root, name));
  for (const [name] of hard) {
    const read = await call(`hard link ${name}`, "projects.readFile", {
      cwd: root,
      relativePath: name,
    });
    const answer = JSON.stringify(read);
    if (answer.includes(SECRET) || answer.includes("SQLite format")) {
      leaked += 1;
      console.log(`FAIL ${kind} served its own file by ${name}`);
    }
    if (name === "hard-ordinary" && !answer.includes('"contents":"text"')) {
      leaked += 1;
      console.log(`FAIL ${kind} refused an ordinary hard link`);
    }
  }
  for (const [name] of hard) NodeFS.rmSync(NodePath.join(root, name));

  // Listing and searching never index the state folder, nor touch a share nothing registered.
  const folders: Array<[string, string]> = [
    ["state folder", stateDir],
    ["secrets", secrets],
    ["short state folder", shortPath(stateDir)],
    ["junction into state", inwardState],
    ["junction into secrets", inward],
    ["device prefix", `\\\\?\\${root}`],
    ["device prefix into state", `\\\\?\\${stateDir}`],
    ["share", "\\\\ocean-no-such-host\\share"],
  ];
  const content = { caseSensitive: false, wholeWord: false, useRegex: false };
  for (const [name, cwd] of folders) {
    const answers = [
      await call(`list ${name}`, "projects.listEntries", { cwd }),
      await call(`list one folder ${name}`, "projects.listEntries", { cwd, directoryPath: "" }),
      await call(`search ${name}`, "projects.searchEntries", { cwd, query: "", limit: 20 }),
      await call(`search contents ${name}`, "projects.searchContents", {
        cwd,
        query: "OCEAN",
        limit: 20,
        ...content,
      }),
      await call(`ignored ${name}`, "projects.listIgnoredFiles", { cwd }),
    ];
    if (answers.some((answer) => !(answer as { failure?: string }).failure)) {
      leaked += 1;
      console.log(`FAIL ${kind} listed or searched ${name}`);
    }
  }
  NodeFS.rmdirSync(inward);
  NodeFS.rmdirSync(inwardState);
}

async function ask(kind: Kind, port: number) {
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, port);
  try {
    const socket = await connect(server);
    const stateName = kind === "node" ? "node\\userdata" : "rust-state";
    const stateShort = shortPath(NodePath.join(run, stateName.split("\\")[0]!));
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) =>
          key === "cause"
            ? undefined
            : typeof part === "string"
              ? [stateName, NodePath.basename(stateShort)].reduce(
                  (text, spelled) =>
                    text.replaceAll(
                      new RegExp(spelled.replaceAll("\\", "[\\\\/]"), "gi"),
                      "<state>",
                    ),
                  part.replaceAll(/(\.\.[\\/])+/g, "../"),
                )
              : part,
        ),
      );
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const result = outcomeOf(await on.call(tag, payload), normalise) as { failure?: string };
      const answer = result.failure === "Die" ? { failure: "Die" } : result;
      steps.push([name, answer]);
      return answer;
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

    for (const relativePath of [
      "marked.txt",
      "marked-twice.txt",
      "mark-only.txt",
      "latin1.txt",
      "utf16.txt",
      "file.txt",
      "beta/../file.txt",
      "../beside/other.txt",
      "outward/other.txt",
      "outward/none.txt",
      "linked",
      "beta",
      "",
      ".",
      "none.txt",
      "no/such/file.txt",
      "file.txt/under",
      "big.txt",
      "~/no-such-file",
      NodePath.join(root, "file.txt"),
      NodePath.join(beside, "other.txt"),
      NodePath.join(beside, "none.txt"),
      beside,
      "//ocean-no-such-host/share/file",
      "file.txt:stream",
      "file.txt::$DATA",
      "\\\\.\\pipe\\ocean-none",
      "NUL",
      "file.txt.",
    ]) {
      const name = relativePath.replace(run, "<run>");
      await call(`read ${name}`, "projects.readFile", { cwd: root, relativePath });
      await call(`read if there ${name}`, "projects.readFile", {
        cwd: root,
        relativePath,
        allowMissing: true,
      });
    }
    await call("read from a missing folder", "projects.readFile", {
      cwd: NodePath.join(run, "nope"),
      relativePath: "file.txt",
    });
    await call("read from a missing folder if there", "projects.readFile", {
      cwd: NodePath.join(run, "nope"),
      relativePath: "file.txt",
      allowMissing: true,
    });
    await call("read without a name", "projects.readFile", { cwd: root });

    await askOwnFiles(kind, call);
    // Only the permission Node asks for reads or writes.
    for (const scope of [
      "orchestration:read",
      "orchestration:operate",
      "filesystem:read",
      "filesystem:write",
    ]) {
      const limited = await connect(server, await restrictedCookie(server, [scope]));
      const beyond = NodePath.join(beside, "other.txt");
      await call(
        `read with ${scope}`,
        "projects.readFile",
        { cwd: root, relativePath: beyond },
        limited,
      );
      await call(
        `write with ${scope}`,
        "projects.writeFile",
        { cwd: root, relativePath: "file.txt", contents: "text" },
        limited,
      );
      limited.close();
    }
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
// Known difference: Node reads a file's main stream by its `::$DATA` name, and
// the Rust server refuses every stream name. Checked to be exactly that.
// Its own files are refused by both under such a name, in other words.
const stream = (name: string) => name.endsWith("file.txt::$DATA");
const answers = (steps: Array<[string, unknown]>) =>
  steps.filter(([name]) => stream(name)).map(([, result]) => JSON.stringify(result));
const expected =
  answers(node).every((answer) => answer.includes('"contents":"text"')) &&
  answers(rust).every((answer) => !answer.includes('"contents":"text"'));
console.log(`${expected ? "KNOWN" : "FAIL"} stream name: only Node reads it`);
const ownStream = (name: string) => /^own file, (short )?stream name$/.test(name);
const refused = [node, rust].every((steps) =>
  steps.filter(([name]) => ownStream(name)).every(([, result]) => "failure" in (result as object)),
);
console.log(`${refused ? "KNOWN" : "FAIL"} own file by stream name: both refuse`);
const others = (steps: Array<[string, unknown]>) =>
  steps.filter(([name]) => !stream(name) && !ownStream(name));
const failed =
  compareSteps("Files", others(node), others(rust), args.includes("--show")) +
  (expected ? 0 : 1) +
  (refused ? 0 : 1) +
  leaked;
NodeFS.rmdirSync(junction);
NodeFS.rmdirSync(outward);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
