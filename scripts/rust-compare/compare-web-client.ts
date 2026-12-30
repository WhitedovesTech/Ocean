#!/usr/bin/env node
// Asks the Node server and the Rust server for the built web client, the Rust
// server once from the folder and once from inside an archive as a packaged
// desktop app keeps it, and compares status, headers and bytes. Paths are sent
// as written, traversal attempts included.
//
//   vp run build:desktop   (or the server build, for apps/server/dist/client)
//   node scripts/rust-compare/compare-web-client.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";

import { fakeAgentSettings } from "./decoy.ts";
import { type DesktopServer, type Kind, startDesktop, testProfile } from "./desktop-server.ts";
import { openWorkspace } from "./socket-servers.ts";

const { args, run } = openWorkspace("web-client");
const rustBin = args[args.indexOf("--rust-bin") + 1]!;
const client = NodePath.resolve("apps", "server", "dist", "client");
if (!NodeFS.existsSync(NodePath.join(client, "index.html"))) throw new Error(`Missing ${client}`);

// The same files inside an archive, where a packaged app has them.
const packed = NodePath.join(run, "packed");
NodeFS.cpSync(client, NodePath.join(packed, "apps", "server", "dist", "client"), {
  recursive: true,
});
const archive = NodePath.join(run, "server.asar");
const asar = NodeModule.createRequire(NodePath.resolve("scripts", "package.json"))(
  "@electron/asar",
) as { createPackage(from: string, to: string): Promise<void> };
await asar.createPackage(packed, archive);

const manifest = JSON.parse(
  NodeFS.readFileSync(NodePath.join(client, ".vite", "manifest.json"), "utf8"),
) as Record<string, { file: string }>;
const script = Object.values(manifest).find((entry) => entry.file.endsWith(".js"))!.file;
const listed = new Set(Object.values(manifest).map((entry) => entry.file));
const assets = NodeFS.readdirSync(NodePath.join(client, "assets"));
const unlisted = `assets/${assets.find((name) => !listed.has(`assets/${name}`) && name.endsWith(".map"))}`;
const font = `assets/${assets.find((name) => name.endsWith(".woff2"))}`;
const wasm = `assets/${assets.find((name) => name.endsWith(".wasm"))}`;

const PATHS = [
  "/",
  "/index.html",
  "/?from=a-link",
  "/settings/providers",
  "/thread/abc.def",
  `/${script}`,
  `/${unlisted}`,
  `/${font}`,
  `/${wasm}`,
  "/assets/not-there.js",
  "/assets",
  "/assets/",
  "//assets//x",
  "/apple-touch-icon.png",
  "/manifest.webmanifest",
  "/favicon.ico",
  "/.vite/manifest.json",
  "/../bin.mjs",
  "/assets/../../bin.mjs",
  "/%2e%2e/%2e%2e/bin.mjs",
  "/assets/%2E%2E/index.html",
  "/..%2f..%2fbin.mjs",
  "/..%5c..%5cbin.mjs",
  "/assets\\..\\..\\bin.mjs",
  "/C:/Windows/win.ini",
  "/..hidden",
  "/api/nothing-here",
];

function request(port: number, path: string, method = "GET", headers: Record<string, string> = {}) {
  return new Promise<{
    status: number;
    headers: Record<string, string | undefined>;
    body: string;
  }>((resolve, reject) => {
    NodeHttp.request(
      {
        host: "127.0.0.1",
        port,
        path,
        method,
        headers: { "accept-encoding": "identity", ...headers },
      },
      (response) => {
        const hash = NodeCrypto.createHash("sha256");
        let bytes = 0;
        response.on("data", (chunk: Buffer) => {
          hash.update(chunk);
          bytes += chunk.length;
        });
        response.on("end", () => {
          const header = (name: string) => response.headers[name]?.toString();
          resolve({
            status: response.statusCode!,
            headers: Object.fromEntries(
              [
                "content-type",
                "cache-control",
                "etag",
                "last-modified",
                "content-security-policy",
                "x-frame-options",
              ].map((name) => [name, header(name)]),
            ),
            body: `${bytes}:${hash.digest("hex").slice(0, 16)}`,
          });
        });
      },
    )
      .on("error", reject)
      .end();
  });
}

async function answers(server: DesktopServer) {
  const results: Array<[string, Awaited<ReturnType<typeof request>>]> = [];
  for (const path of PATHS) results.push([path, await request(server.port, path)]);
  const first = await request(server.port, `/${script}`);
  const { etag = "", "last-modified": modified = "" } = first.headers;
  for (const [name, path, method, headers] of [
    ["head page", "/", "HEAD", {}],
    ["head script", `/${script}`, "HEAD", {}],
    ["same tag", `/${script}`, "GET", { "if-none-match": etag }],
    ["a strong spelling", `/${script}`, "GET", { "if-none-match": etag.slice(2) }],
    ["another tag", `/${script}`, "GET", { "if-none-match": 'W/"0-0"' }],
    ["any tag", `/${script}`, "GET", { "if-none-match": "*" }],
    ["not changed since", `/${script}`, "GET", { "if-modified-since": modified }],
    [
      "changed since",
      `/${script}`,
      "GET",
      { "if-modified-since": "Mon, 01 Jan 2001 00:00:00 GMT" },
    ],
    ["a page asked by tag", "/", "GET", { "if-none-match": "*" }],
  ] as const) {
    results.push([name, await request(server.port, path, method, headers)]);
  }
  return results;
}

async function scenario(kind: Kind, webDir: string, name: string) {
  const root = NodePath.join(run, name);
  const { env } = testProfile(root);
  const home = NodePath.join(root, "ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), fakeAgentSettings(root));
  const server = await startDesktop({ kind, rustBin, webDir, home, env });
  try {
    return await answers(server);
  } finally {
    await server.stop();
  }
}

const node = await scenario("node", client, "node");
const folder = await scenario("rust", client, "folder");
const archived = await scenario(
  "rust",
  NodePath.join(archive, "apps", "server", "dist", "client"),
  "archive",
);

let same = 0;
const different: string[] = [];
function compare(
  label: string,
  rust: typeof node,
  shape: (value: (typeof node)[number][1]) => unknown,
) {
  for (const [index, [name, expected]] of node.entries()) {
    const a = JSON.stringify(shape(expected));
    const b = JSON.stringify(shape(rust[index]![1]));
    if (a === b) same++;
    else different.push(`${label}: ${name}\n  node ${a}\n  rust ${b}`);
  }
}
compare("folder", folder, (value) => value);
// Electron makes up one time for all of an archive, so only its presence and form are compared.
compare("archive", archived, (value) => ({
  ...value,
  headers: {
    ...value.headers,
    etag: value.headers.etag?.replace(/-[0-9a-f]+"$/, '-<time>"'),
    "last-modified": value.headers["last-modified"] && "<time>",
  },
}));

console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
for (const difference of different.slice(0, 20)) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
