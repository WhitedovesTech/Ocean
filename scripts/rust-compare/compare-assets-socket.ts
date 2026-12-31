#!/usr/bin/env node
// Asks the Node server and the Rust server for the same file, picture and icon
// links over their real sockets, fetches what each link serves, and compares
// replies, errors, headers and bytes. The Rust server reads the projects and
// threads from a copy of Node's database.
//
//   node scripts/rust-compare/compare-assets-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args } = openWorkspace("assets");

const BUCKET_MS = 30 * 60 * 1000;
const files = NodePath.join(run, "files");

/** A PNG header inside an .icns: enough for both servers to pick it out. */
function icns(): Buffer {
  const png = Buffer.alloc(29);
  png.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]);
  png.write("IHDR", 12);
  png.writeUInt32BE(128, 16);
  png.writeUInt32BE(128, 20);
  png.set([8, 6, 0, 0, 0], 24);
  const entry = Buffer.alloc(8);
  entry.write("ic07", 0);
  entry.writeUInt32BE(8 + png.length, 4);
  const header = Buffer.alloc(8);
  header.write("icns", 0);
  header.writeUInt32BE(16 + png.length, 4);
  return Buffer.concat([header, entry, png]);
}

interface Project {
  readonly files: Record<string, string | Buffer>;
  readonly icon?: string;
}

/** Source files that declare icons, including ways of not declaring one. */
const html = (head: string, extra: Record<string, string> = {}): Project => ({
  files: { "index.html": `<!doctype html><head>${head}</head>`, ...extra },
});
const route = (source: string, extra: Record<string, string> = {}): Project => ({
  files: { "app/root.tsx": source, ...extra },
});
const images = (...names: string[]): Record<string, string> =>
  Object.fromEntries(names.map((name) => [name, `image ${name}`]));

const shared = NodePath.join(files, "shared", "team.apng");

const projects: Record<string, Project> = {
  external: { files: {}, icon: shared },
  wellKnown: { files: images("public/favicon.svg", "assets/logo.png") },
  order: { files: images("app/icon.ico", "src/favicon.svg", "favicon.png") },
  staleChoice: { files: images("favicon.png"), icon: "gone.png" },
  relativeChoice: { files: images("brand/icon.jfif"), icon: "brand/icon.jfif" },
  forwardChoice: { files: images("brand/icon.png"), icon: "brand\\icon.png" },
  textChoice: { files: { "private.txt": "private" }, icon: "private.txt" },
  projectFile: {
    files: {
      "ocean.json": '{ // the icon\n "iconPath": "art/mark.webp", /* last */ }',
      ...images("art/mark.webp", "favicon.ico"),
    },
  },
  projectFileMissing: {
    files: { "ocean.json": '{"iconPath": "art/none.png"}', ...images("favicon.ico") },
  },
  projectFileBroken: { files: { "ocean.json": "{", ...images("favicon.ico") } },
  commented: html(
    '<!-- <link rel=icon href=/old.png> --><link href="/a%20b.png?v=2" rel="shortcut icon">',
    images("old.png", "public/a b.png"),
  ),
  unquoted: html("<link rel=icon href=img/a.png>", images("img/a.png")),
  singleQuoted: html("<LINK REL='Icon' HREF='/x.gif#top' />", images("public/x.gif")),
  notAnIcon: html(
    '<link rel="apple-touch-icon" href="/a.png"><link rel="icons" href="/a.png">',
    images("public/a.png"),
  ),
  firstLinkSkipped: html(
    '<link rel=icon href="data:image/png;base64,AA"><link rel=icon href="https://example.invalid/a.png"><link rel=icon href="/b.png">',
    images("public/a.png", "public/b.png"),
  ),
  entity: html('<link rel="ic&#111;n" href="/a&amp;b.png">', images("public/a&b.png")),
  quotedBracket: html('<link title="a>b<c" rel="icon" href="/q.png">', images("public/q.png")),
  unclosedComment: html('<!-- <link rel=icon href="/a.png">', images("public/a.png")),
  brokenTag: html(
    '<link rel="icon" <link rel="icon" href="/second.png">',
    images("public/second.png"),
  ),
  badEncoding: html('<link rel=icon href="/100%.png">', images("public/100%.png")),
  subfolder: {
    files: { "web/index.html": '<link rel="icon" href="./img/w.png">', ...images("web/img/w.png") },
  },
  subfolderPublic: {
    files: { "src/index.html": '<link rel="icon" href="/s.png">', ...images("src/public/s.png") },
  },
  outside: html('<link rel=icon href="../../shared/team.apng">'),
  objectForm: route(
    '// { rel: "icon", href: "/old.png" }\nexport const links = () => [{ rel: "icon", href: "/route.gif" }];',
    images("old.png", "public/route.gif"),
  ),
  objectReversed: route(
    "export const links = [{ href: '/r.png', type: 'image/png', 'rel': 'shortcut icon' }];",
    images("public/r.png"),
  ),
  blockComment: route(
    '/* <link rel="icon" href="/old.png"/> */ const a = "//not a comment"; const l = { rel: "icon", href: "/n.png" };',
    images("public/old.png", "public/n.png"),
  ),
  jsx: route(
    'export default () => (<html><head>{/* <link rel="icon" href="/old.png"/> */}<link rel="icon" href="/j.png" /></head></html>);',
    images("public/old.png", "public/j.png"),
  ),
  jsxText: route(
    'const A = () => <p>see http://host {"}"} </p>;\nconst B = <link rel="icon" href="/t.png" />;',
    images("public/t.png"),
  ),
  jsxExpression: route(
    'const B = <link rel="icon" href={icon} />;\nconst C = <link rel="icon" href="/e.png" />;',
    images("public/e.png"),
  ),
  regexLiteral: route(
    'const r = /\\/\\/*[/]/g; if (a) /x/.test(b); const l = { rel: "icon", href: "/g.png" };',
    images("public/g.png"),
  ),
  template: route(
    'const t = `a ${b ? "//" : `/*`} c`;\nconst l = { rel: "icon", href: "/m.png" };',
    images("public/m.png"),
  ),
  generic: route(
    'const f = <T,>(x: T) => x; const g = a < b / 2; // { rel: "icon", href: "/old.png" }\nconst l = { rel: "icon", href: "/k.png" };',
    images("public/old.png", "public/k.png"),
  ),
  objectEscape: route(
    'const l = { rel: "icon", href: "/it\\\'s.png" };\nconst m = { rel: "icon", href: \'/it\\\'s.png\' };',
    images("public/it's.png"),
  ),
  fallback: { files: images("static/favicon.png") },
  declaredOverFallback: html(
    '<link rel=icon href="/d.png">',
    images("web/favicon.png", "public/d.png"),
  ),
  icns: { files: { "AppIcon.icns": icns() } },
  none: { files: {} },
};

NodeFS.mkdirSync(NodePath.dirname(shared), { recursive: true });
NodeFS.writeFileSync(shared, "external");
const folders = new Map<string, string>();
for (const [name, project] of Object.entries(projects)) {
  const root = NodePath.join(files, name);
  folders.set(name, root);
  NodeFS.mkdirSync(root, { recursive: true });
  for (const [path, contents] of Object.entries(project.files)) {
    const target = NodePath.join(root, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
  }
}

const drafts = NodePath.join(files, "drafts");
NodeFS.mkdirSync(NodePath.join(drafts, "sub"), { recursive: true });
NodeFS.writeFileSync(NodePath.join(drafts, "sub", "shot.png"), "shot");
const alias = NodePath.join(files, "alias");
const linked = NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", alias, drafts]);
if (linked.status !== 0) throw new Error("junction setup failed");
const draftCases: Array<[string, string, string]> = [
  ["relative", drafts, "sub/shot.png"],
  ["backslash", drafts, "sub\\shot.png"],
  ["dot", drafts, "./sub/shot.png"],
  ["case", drafts, "SUB/SHOT.PNG"],
  ["forward root", drafts.replaceAll("\\", "/"), "sub/shot.png"],
  ["absolute inside", drafts, NodePath.join(drafts, "sub", "shot.png")],
  ["alias root", alias, "sub/shot.png"],
  ["alias absolute", alias, NodePath.join(alias, "sub", "shot.png")],
  ["missing", drafts, "sub/none.png"],
  ["above the root", drafts, "../shared/team.apng"],
];

// Files and pictures the thread requests use.

const png = (width: number, height: number): Buffer => {
  const bytes = Buffer.alloc(33);
  bytes.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]);
  bytes.write("IHDR", 12);
  bytes.writeUInt32BE(width, 16);
  bytes.writeUInt32BE(height, 20);
  return bytes;
};
const gif = Buffer.concat([Buffer.from("GIF89a"), Buffer.from([7, 0, 9, 0, 0, 0, 0])]);
const webp = (() => {
  const bytes = Buffer.alloc(30);
  bytes.write("RIFF", 0);
  bytes.write("WEBP", 8);
  bytes.write("VP8X", 12);
  bytes.writeUIntLE(63, 24, 3);
  bytes.writeUIntLE(31, 27, 3);
  return bytes;
})();
/** A JPEG whose EXIF orientation turns it on its side. */
const jpeg = (() => {
  const exif = Buffer.alloc(32);
  exif.write("Exif\0\0", 0, "latin1");
  exif.write("MM", 6);
  exif.writeUInt16BE(42, 8);
  exif.writeUInt32BE(8, 10);
  exif.writeUInt16BE(1, 14);
  exif.writeUInt16BE(0x0112, 16);
  exif.writeUInt16BE(3, 18);
  exif.writeUInt32BE(1, 20);
  exif.writeUInt16BE(6, 24);
  const app1 = Buffer.from([0xff, 0xe1, 0, exif.length + 2]);
  const sof = Buffer.from([0xff, 0xc0, 0, 11, 8, 0, 20, 0, 40, 1, 1, 0x11, 0]);
  return Buffer.concat([Buffer.from([0xff, 0xd8]), app1, exif, sof, Buffer.from([0xff, 0xd9])]);
})();
const page = `<!doctype html><link rel=stylesheet href=style.css><img src=img/a.png><script src=app.js></script><p>page</p>`;
const video = Buffer.from("0123456789abcdefghij");

const write = (root: string, entries: Record<string, string | Buffer>) => {
  for (const [path, contents] of Object.entries(entries)) {
    const target = NodePath.join(root, path);
    NodeFS.mkdirSync(NodePath.dirname(target), { recursive: true });
    NodeFS.writeFileSync(target, contents);
  }
};
const media = NodePath.join(files, "media");
const outside = NodePath.join(files, "outside");
write(media, {
  "in.png": png(3, 5),
  "vector.svg": "<svg xmlns='http://www.w3.org/2000/svg'/>",
  "doc.pdf": "%PDF-1.4 media",
  "notes.txt": "plain notes",
  "sheet.docx": "docx bytes",
  "data.zip": "zip bytes",
  "my shot é#%.png": png(2, 2),
  "clip.mp4": video,
  "sound.mp3": video,
  "photo.jpg": jpeg,
  "moving.gif": gif,
  "picture.webp": webp,
  "font.woff2": "font bytes",
  "site/index.html": page,
  "site/style.css": "p { color: red }",
  "site/app.js": "console.log(1)",
  "site/module.mjs": "export {}",
  "site/img/a.png": png(1, 1),
  "site/.hidden/x.png": png(1, 1),
  "site/secret.txt": "not a dependency",
});
write(outside, {
  "shot.png": png(11, 13),
  "page.html": page,
  "name.txt": "outside text",
  "file.xyz": "unknown",
  noext: "none",
  "folder.png/inside.txt": "a folder",
});
write(run, { "home/pic.png": png(4, 4) });
const junction = (link: string, target: string) => {
  const made = NodeChildProcess.spawnSync("cmd", ["/C", "mklink", "/J", link, target]);
  if (made.status !== 0) throw new Error("junction setup failed");
};
const linkOut = NodePath.join(media, "linkout");
junction(linkOut, outside);

const attachmentId = (thread: string, hex: string, extension = "") =>
  `${thread}-00000000-0000-4000-8000-${hex.padStart(12, "0")}${extension}`;
const attachments: Record<string, string | Buffer> = {
  [`${attachmentId("t1", "1")}.png`]: png(6, 8),
  [`${attachmentId("t1", "2", "-txt")}.txt`]: "attached text",
  [`${attachmentId("t1", "3", "-pdf")}.pdf`]: "%PDF-1.4 attached",
  [`${attachmentId("t1", "4", "-html")}.html`]: "<!doctype html><p>attached</p>",
  [`${attachmentId("t1", "5", "-svg")}.svg`]: "<svg xmlns='http://www.w3.org/2000/svg'/>",
  [`${attachmentId("t1", "6", "-mp4")}.mp4`]: video,
};

const toolImage = png(21, 34).toString("base64");

/** Each server has its own copy; they must look equally old. */
const writeAttachments = (state: string) => {
  const folder = NodePath.join(state, "attachments");
  write(folder, attachments);
  const time = new Date("2026-01-02T03:04:05.000Z");
  for (const name of Object.keys(attachments)) {
    NodeFS.utimesSync(NodePath.join(folder, name), time, time);
  }
};

type Socket = Awaited<ReturnType<typeof connect>>;
type Server = Awaited<ReturnType<typeof start>>;

const HEADERS = [
  "content-type",
  "content-length",
  "content-disposition",
  "content-security-policy",
  "cache-control",
  "x-content-type-options",
  "accept-ranges",
  "content-range",
  "etag",
  "last-modified",
];
const digest = (bytes: Uint8Array) =>
  NodeCrypto.createHash("sha256").update(bytes).digest("hex").slice(0, 16);

async function get(url: string, init: RequestInit = {}) {
  const response = await fetch(url, {
    ...init,
    headers: { "accept-encoding": "identity", ...(init.headers as Record<string, string>) },
  });
  const body = Buffer.from(await response.arrayBuffer());
  return {
    status: response.status,
    headers: Object.fromEntries(
      HEADERS.flatMap((name) => {
        const value = response.headers.get(name);
        return value === null ? [] : [[name, value]];
      }),
    ),
    body: response.status === 200 || response.status === 206 ? digest(body) : body.toString(),
    etag: response.headers.get("etag"),
  };
}

interface Link {
  readonly url: string | null;
  readonly shown: unknown;
}

/** A reply without the parts each server chooses for itself. */
async function link(server: Server, socket: Socket, resource: Json): Promise<Link> {
  const reply = await socket.call("assets.createUrl", { resource });
  const exit = reply.exit as {
    _tag: string;
    value?: Record<string, unknown> & { relativeUrl: string; expiresAt: number };
    cause?: Array<{ _tag: string; error?: Record<string, unknown> }>;
  };
  if (exit._tag !== "Success" || !exit.value) {
    const cause = exit.cause?.[0];
    const { cause: _inner, ...error } = cause?.error ?? {};
    return { url: null, shown: { failure: cause?._tag, error: cause?.error ? error : undefined } };
  }
  const { relativeUrl, expiresAt, fileRevision, ...rest } = exit.value;
  const left = expiresAt - Date.now();
  return {
    url: `http://127.0.0.1:${server.port}${relativeUrl}`,
    shown: {
      ...rest,
      name: relativeUrl.split("/").at(-1),
      bucketed: expiresAt % BUCKET_MS === 0,
      hours: Math.round(left / BUCKET_MS) / 2,
      fileRevision:
        typeof fileRevision === "string"
          ? // An HTML page's revision names the process that counted it.
            fileRevision.replace(/^[0-9a-f-]{36}:\d+$/, "<page>")
          : null,
    },
  };
}

/** The reply and what its link serves. */
async function served(server: Server, socket: Socket, resource: Json, init: RequestInit = {}) {
  const { url, shown } = await link(server, socket, resource);
  if (url === null) return shown;
  const { etag: _etag, ...response } = await get(url, init);
  return { reply: shown, response };
}

async function ask(server: Server, socket: Socket, state: string) {
  const steps: Array<[string, unknown]> = [];
  const step = async (name: string, resource: Json, init?: RequestInit) => {
    steps.push([name, await served(server, socket, resource, init)]);
  };
  for (const name of Object.keys(projects)) {
    await step(`icon ${name}`, { _tag: "project-favicon", cwd: folders.get(name)! });
  }
  await step("icon other spelling", {
    _tag: "project-favicon",
    cwd: folders.get("wellKnown")!.toUpperCase().replaceAll("\\", "/"),
  });
  await step("icon with a hint", {
    _tag: "project-favicon",
    cwd: folders.get("none")!,
    path: "public/favicon.svg",
  });
  await step("icon unknown project", {
    _tag: "project-favicon",
    cwd: NodePath.join(files, "nowhere"),
  });
  for (const [name, cwd, path] of draftCases) {
    await step(`draft ${name}`, { _tag: "draft-workspace-file", cwd, path });
  }

  const mediaFile = (path: string, extra: Json = {}, threadId = "t1") => ({
    _tag: "media-file",
    threadId,
    path,
    ...extra,
  });
  const download = { disposition: "attachment" };
  const shot = NodePath.join(outside, "shot.png");
  const gitBash = `/${shot[0]!.toLowerCase()}${shot.slice(2).replaceAll("\\", "/")}`;
  const mediaCases: Array<[string, Json]> = [
    ["absolute outside", mediaFile(shot)],
    ["absolute inside", mediaFile(NodePath.join(media, "in.png"))],
    ["relative", mediaFile("in.png")],
    ["relative dotted", mediaFile("./site/../in.png")],
    ["relative outside", mediaFile("../outside/shot.png")],
    ["forward slashes", mediaFile(shot.replaceAll("\\", "/"))],
    ["git bash drive", mediaFile(gitBash)],
    ["other letter case", mediaFile(shot.toUpperCase())],
    ["home", mediaFile("~/pic.png")],
    ["spaces around", mediaFile(`  ${shot}  `)],
    ["special name", mediaFile("my shot é#%.png")],
    ["host only", mediaFile("in.png", { hostOnly: true })],
    ["gif", mediaFile("moving.gif")],
    ["webp", mediaFile("picture.webp")],
    ["turned jpeg", mediaFile("photo.jpg")],
    ["svg", mediaFile("vector.svg")],
    ["pdf", mediaFile("doc.pdf")],
    ["docx", mediaFile("sheet.docx")],
    ["zip", mediaFile("data.zip")],
    ["font", mediaFile("font.woff2")],
    ["audio", mediaFile("sound.mp3")],
    ["video", mediaFile("clip.mp4")],
    ["html outside", mediaFile(NodePath.join(outside, "page.html"))],
    ["text", mediaFile("notes.txt")],
    ["text outside", mediaFile(NodePath.join(outside, "name.txt"))],
    ["unknown type", mediaFile(NodePath.join(outside, "file.xyz"))],
    ["no extension", mediaFile(NodePath.join(outside, "noext"))],
    ["download text", mediaFile("notes.txt", download)],
    ["download unknown", mediaFile(NodePath.join(outside, "file.xyz"), download)],
    ["download special name", mediaFile("my shot é#%.png", download)],
    ["download html", mediaFile(NodePath.join(outside, "page.html"), download)],
    ["missing", mediaFile(NodePath.join(outside, "none.png"))],
    ["missing relative", mediaFile("none.png")],
    ["folder", mediaFile(NodePath.join(outside, "folder.png"))],
    ["network", mediaFile("\\\\ocean-no-such-host\\share\\a.png")],
    ["network slashes", mediaFile("//ocean-no-such-host/share/a.png")],
    ["device path", mediaFile(`\\\\?\\${shot}`)],
    ["through a junction", mediaFile("linkout/shot.png")],
    ["unknown thread", mediaFile("in.png", {}, "t-none")],
    ["unknown thread, absolute", mediaFile(shot, {}, "t-none")],
    ["server database", mediaFile(NodePath.join(state, "statev2.sqlite"), download)],
    ["server secret", mediaFile(NodePath.join(state, "secrets", SECRET), download)],
    ["empty path", mediaFile("   ")],
  ];
  for (const [name, resource] of mediaCases) await step(`media ${name}`, resource);

  const inProject = (path: string, threadId = "t1") => ({
    _tag: "workspace-file",
    threadId,
    path,
  });
  const workspaceCases: Array<[string, string]> = [
    ["png", "in.png"],
    ["svg", "vector.svg"],
    ["pdf", "doc.pdf"],
    ["docx", "sheet.docx"],
    ["zip", "data.zip"],
    ["font", "font.woff2"],
    ["special name", "my shot é#%.png"],
    ["absolute inside", NodePath.join(media, "in.png")],
    ["absolute outside", shot],
    ["text", "notes.txt"],
    ["video", "clip.mp4"],
    ["above", "../outside/shot.png"],
    ["the folder itself", "."],
    ["missing", "none.png"],
    ["linked out", "linkout/shot.png"],
    ["linked out, linked type", "linkout/file.xyz"],
    ["page", "site/index.html"],
  ];
  for (const [name, path] of workspaceCases) await step(`file ${name}`, inProject(path));
  await step("file unknown thread", inProject("in.png", "t-none"));
  await step("draft media video", {
    _tag: "draft-workspace-file",
    cwd: media,
    path: "clip.mp4",
  });
  await step("draft download", {
    _tag: "draft-workspace-file",
    cwd: media,
    path: "notes.txt",
    ...download,
  });
  await step("draft absolute outside", {
    _tag: "draft-workspace-file",
    cwd: media,
    path: shot,
  });
  await step("draft home", { _tag: "draft-workspace-file", cwd: media, path: "~/pic.png" });

  // How one link answers the requests a browser makes of it.
  const requests = async (name: string, resource: Json, extra = "") => {
    const { url } = await link(server, socket, resource);
    if (url === null) {
      steps.push([name, "no link"]);
      return;
    }
    const first = await get(url);
    const variants: Array<[string, RequestInit, string?]> = [
      ["head", { method: "HEAD" }],
      ["first bytes", { headers: { range: "bytes=0-3" } }],
      ["from", { headers: { range: "bytes=2-" } }],
      ["last", { headers: { range: "bytes=-3" } }],
      ["past the end", { headers: { range: "bytes=1000-" } }],
      ["bad range", { headers: { range: "bytes=x" } }],
      ["two ranges", { headers: { range: "bytes=0-1,3-4" } }],
      ["if range", { headers: { range: "bytes=0-3", "if-range": '"x"' } }],
      ["if none match", { headers: { "if-none-match": first.etag ?? '"x"' } }],
      ["any match", { headers: { "if-none-match": "*" } }],
      ["fullscreen", {}, "?ocean-fullscreen=1"],
      ["other name", {}, "x"],
    ];
    for (const [variant, init, suffix = ""] of variants) {
      const { etag: _etag, ...response } = await get(`${url}${suffix}${extra}`, init);
      steps.push([`${name}: ${variant}`, response]);
    }
  };
  await requests("video request", mediaFile("clip.mp4"));
  await requests("picture request", mediaFile("in.png"));
  await requests("file request", inProject("in.png"));
  await requests("page request", inProject("site/index.html"));
  await requests("page media request", mediaFile(NodePath.join(outside, "page.html")));
  await requests("download request", mediaFile("notes.txt", download));
  await requests("icon request", { _tag: "project-favicon", cwd: folders.get("wellKnown")! });
  await requests("icns request", { _tag: "project-favicon", cwd: folders.get("icns")! });

  // The files an HTML page asks for come from its own folder.
  const pageLink = await link(server, socket, inProject("site/index.html"));
  const base = pageLink.url!.slice(0, pageLink.url!.lastIndexOf("/") + 1);
  for (const dependency of [
    "style.css",
    "app.js",
    "module.mjs",
    "img/a.png",
    "img%2Fa.png",
    "img%5Ca.png",
    "none.png",
    ".hidden/x.png",
    "secret.txt",
    "%2e%2e%2fin.png",
    "..%5cin.png",
    "%zz",
  ]) {
    const { etag, ...response } = await get(`${base}${dependency}`);
    steps.push([`dependency ${dependency}`, response]);
    if (dependency === "style.css") {
      const { etag: _again, ...again } = await get(`${base}${dependency}`, {
        headers: { "if-none-match": etag ?? "" },
      });
      steps.push(["dependency not modified", again]);
    }
  }
  const revision = async () => {
    const reply = await socket.call("assets.createUrl", { resource: inProject("site/index.html") });
    return (reply.exit as { value: { fileRevision: string } }).value.fileRevision;
  };
  const before = await revision();
  const unchanged = await revision();
  const style = NodePath.join(media, "site", "style.css");
  NodeFS.writeFileSync(style, "p { color: blue }");
  const edited = await revision();
  NodeFS.writeFileSync(style, "p { color: red }");
  steps.push(["page revision", { same: before === unchanged, moved: edited !== unchanged }]);

  const attachment = (id: string, extra: Json = {}) => ({
    _tag: "attachment",
    attachmentId: id,
    ...extra,
  });
  const inline = { disposition: "inline" };
  const attachmentCases: Array<[string, Json]> = [
    ["image", attachment(attachmentId("t1", "1"))],
    ["image named", attachment(attachmentId("t1", "1"), { fileName: "a b.png" })],
    ["text", attachment(attachmentId("t1", "2", "-txt"), { fileName: 'né "q".txt' })],
    ["text typed", attachment(attachmentId("t1", "2", "-txt"), { mimeType: "text/plain" })],
    ["text claims html", attachment(attachmentId("t1", "2", "-txt"), { mimeType: "text/html" })],
    ["text claims svg", attachment(attachmentId("t1", "2", "-txt"), { mimeType: "image/svg+xml" })],
    ["pdf inline", attachment(attachmentId("t1", "3", "-pdf"), inline)],
    ["pdf", attachment(attachmentId("t1", "3", "-pdf"))],
    ["html inline", attachment(attachmentId("t1", "4", "-html"), inline)],
    ["html", attachment(attachmentId("t1", "4", "-html"))],
    ["svg inline", attachment(attachmentId("t1", "5", "-svg"), inline)],
    ["video", attachment(attachmentId("t1", "6", "-mp4"), { mimeType: "video/mp4; codecs=avc1" })],
    ["missing", attachment(attachmentId("t1", "99"))],
    ["not an id", attachment("../secrets")],
  ];
  for (const [name, resource] of attachmentCases) await step(`attachment ${name}`, resource);
  await requests("html attachment request", attachment(attachmentId("t1", "4", "-html"), inline));

  const toolOutput = (itemId: string, index: number) => ({
    _tag: "tool-output-image",
    threadId: "t1",
    itemId,
    index,
  });
  await step("tool image", toolOutput("item-image", 0));
  await step("tool image second", toolOutput("item-image", 1));
  await step("tool image past", toolOutput("item-image", 2));
  await step("tool image missing item", toolOutput("item-none", 0));
  await requests("tool image request", toolOutput("item-image", 0));
  return steps;
}

/** Adds a finished tool call that returned two pictures, as a provider run would. */
function addToolImages(database: string) {
  const db = new NodeSqlite.DatabaseSync(database);
  const now = "2026-01-01T00:00:00.000Z";
  const item = {
    id: "item-image",
    threadId: "t1",
    runId: null,
    nodeId: null,
    providerThreadId: null,
    providerTurnId: null,
    nativeItemRef: null,
    parentItemId: null,
    ordinal: 1,
    status: "completed",
    startedAt: now,
    completedAt: now,
    updatedAt: now,
    title: "Picture",
    type: "dynamic_tool",
    toolName: "screenshot",
    input: {},
    output: [
      { type: "text", text: "two pictures" },
      { type: "image", mimeType: "image/png", data: toolImage },
      { type: "image", source: { type: "base64", media_type: "image/webp", data: toolImage } },
    ],
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_turn_items
       (turn_item_id, thread_id, ordinal, type, status, updated_at, payload_json)
     VALUES (?, ?, 1, 'dynamic_tool', 'completed', ?, ?)`,
  ).run("item-image", "t1", now, JSON.stringify(item));
  db.close();
}

const SECRET = "asset-access-signing-key.bin";
const nodeState = NodePath.join(run, "node", "userdata");
const rustState = NodePath.join(run, "rust-state");
/** Each server has its own state folder; the rest of a reply must be the same. */
const sameState = (steps: Array<[string, unknown]>, state: string) =>
  steps.map(([name, value]): [string, unknown] => [
    name,
    JSON.parse(
      JSON.stringify(value ?? null).replaceAll(JSON.stringify(state).slice(1, -1), "<state>"),
    ),
  ]);

async function node(): Promise<Array<[string, unknown]>> {
  const server = await start("node" satisfies Kind, 4973);
  try {
    const socket = await connect(server);
    let command = 0;
    const send = async (tag: string, input: Json) => {
      const reply = await socket.call(tag, { commandId: `command-${++command}`, ...input });
      if ((reply.exit as Json)._tag !== "Success") {
        throw new Error(`setup failed: ${JSON.stringify(reply)}`);
      }
    };
    const create = (projectId: string, title: string, workspaceRoot: string) =>
      send("projects.mutate", { type: "project.create", projectId, title, workspaceRoot });
    for (const [name, project] of Object.entries(projects)) {
      const projectId = `project-${name}`;
      await create(projectId, name, folders.get(name)!);
      if (project.icon !== undefined) {
        await send("projects.mutate", {
          type: "project.update",
          projectId,
          faviconPath: project.icon,
        });
      }
    }
    await create("project-media", "media", media);
    await send("orchestration.dispatchCommand", {
      type: "thread.create",
      createdBy: "user",
      creationSource: "web",
      threadId: "t1",
      projectId: "project-media",
      title: "t1",
      modelSelection: { instanceId: "codex", model: "gpt-5" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
    });
    writeAttachments(nodeState);
    addToolImages(NodePath.join(nodeState, "statev2.sqlite"));
    const steps = await ask(server, socket, nodeState);
    socket.close();
    return sameState(steps, nodeState);
  } finally {
    await server.stop();
  }
}

async function rust(): Promise<Array<[string, unknown]>> {
  const database = NodePath.join(nodeState, "statev2.sqlite");
  const server = await start("rust" satisfies Kind, 4974, ["--db", database]);
  try {
    const socket = await connect(server);
    writeAttachments(rustState);
    const steps = await ask(server, socket, rustState);
    socket.close();
    return sameState(steps, rustState);
  } finally {
    await server.stop();
  }
}

/** Object key order says nothing in JSON; everything else must be the same. */
const canonical = (value: unknown) =>
  JSON.stringify(value, (_key, part: unknown) =>
    part && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => (a < b ? -1 : 1)))
      : part,
  );

const expected = await node();
const actual = await rust();
let failed = 0;
for (let index = 0; index < Math.max(expected.length, actual.length); index++) {
  const [name, value] = expected[index] ?? ["(no more)", null];
  const other = actual[index]?.[1] ?? null;
  if (canonical(value) === canonical(other)) {
    console.log(args.includes("--show") ? `PASS ${name} ${JSON.stringify(other)}` : `PASS ${name}`);
  } else {
    failed++;
    console.log(`FAIL ${name}\n  node=${JSON.stringify(value)}\n  rust=${JSON.stringify(other)}`);
  }
}
console.log(`\nAsset socket comparison: ${expected.length - failed} passed, ${failed} failed.`);
NodeFS.rmdirSync(alias);
NodeFS.rmdirSync(linkOut);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
