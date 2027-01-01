#!/usr/bin/env node
// The browser tools and preview tabs, asked the same things on the Node server
// and the Rust server, by stand-in agents, over one page served by this script.
//
//   node scripts/rust-compare/compare-browser-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// A headless Chrome already on this computer (Playwright's, or the folder named
// by OCEAN_COMPARE_CHROME) is linked into both servers' tools folder; without
// one the version Ocean pins is downloaded once for both.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("browser");
const { run, args, sleep } = workspace;
const repository = NodePath.resolve(import.meta.dirname, "../..");

const PAGE = `<!doctype html>
<html><head><title>Probe page</title><meta charset="utf-8"></head>
<body style="font: 16px sans-serif; margin: 20px">
<h1>Probe</h1>
<p id="count">0</p>
<button id="add" onclick="count.textContent = Number(count.textContent) + 1; console.log('added', count.textContent)">Add one</button>
<label>Name <input id="name" placeholder="your name"></label>
<label>Colour <select id="colour"><option>red</option><option>green</option></select></label>
<div id="hover" onmouseenter="this.textContent='hovered'">hover me</div>
<button id="ask" onclick="document.title = String(confirm('Sure?'))">Ask</button>
<a href="/second">Second page</a>
<input type="file" id="file" onchange="document.title = this.files[0].name">
<a id="get" href="/file" download="notes.txt">Get the notes</a>
<div style="height: 2000px"></div>
<p id="far">far down</p>
</body></html>`;

const SECOND = `<!doctype html><html><head><title>Second</title></head><body><h2>Second page</h2></body></html>`;

const site = NodeHttp.createServer((request, response) => {
  if (request.url === "/favicon.ico") return void response.writeHead(404).end();
  if (request.url === "/file") {
    response.writeHead(200, {
      "content-type": "text/plain",
      "content-disposition": 'attachment; filename="notes.txt"',
    });
    return void response.end("the notes\n");
  }
  response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
  response.end(request.url === "/second" ? SECOND : PAGE);
});
await new Promise<void>((resolve) => site.listen(0, "127.0.0.1", resolve));
const origin = `http://127.0.0.1:${(site.address() as { port: number }).port}`;

const version = /export const VERSION = "([^"]+)"/.exec(
  NodeFS.readFileSync(
    NodePath.join(repository, "apps/server/src/preview/PreviewBrowser.ts"),
    "utf8",
  ),
)![1]!;

/** A folder holding `chrome-headless-shell.exe`. */
async function headlessShell() {
  const cache = NodePath.join(process.env.LOCALAPPDATA ?? "", "ms-playwright");
  const local =
    process.env.OCEAN_COMPARE_CHROME ??
    (NodeFS.existsSync(cache) ? NodeFS.readdirSync(cache) : [])
      .filter((name) => name.startsWith("chromium_headless_shell-"))
      .toSorted()
      .map((name) => NodePath.join(cache, name, "chrome-headless-shell-win64"))
      .findLast((folder) => NodeFS.existsSync(folder));
  if (local) return local;
  const name = "chrome-headless-shell-win64";
  const response = await fetch(
    `https://storage.googleapis.com/chrome-for-testing-public/${version}/win64/${name}.zip`,
  );
  if (!response.ok) throw new Error(`No headless Chrome: ${response.status}`);
  const archive = NodePath.join(run, `${name}.zip`);
  NodeFS.writeFileSync(archive, Buffer.from(await response.arrayBuffer()));
  // Windows' own tar reads zips; the one in Git's tools does not.
  const tar = NodePath.join(process.env.SystemRoot ?? "C:/Windows", "System32", "tar.exe");
  NodeChildProcess.execFileSync(tar, ["-xf", archive, "-C", run]);
  return NodePath.join(run, name);
}

const shell = await headlessShell();

/** Puts it where a server looks for the browser it downloads. */
function linkBrowser(baseDir: string) {
  const installed = NodePath.join(baseDir, "tools", "chrome-headless-shell", "win64", version);
  NodeFS.mkdirSync(NodePath.dirname(installed), { recursive: true });
  NodeFS.symlinkSync(shell, installed, "junction");
}

/** Ids, times and each server's own folders differ between any two runs. */
function settle(value: unknown, places: ReadonlyArray<string>): unknown {
  let text = JSON.stringify(value ?? null);
  for (const place of places) {
    for (const form of [place, place.replaceAll("\\", "/")]) {
      // Escaped once in a value and twice in the text block beside it.
      const once = JSON.stringify(form).slice(1, -1);
      text = text.replaceAll(JSON.stringify(once).slice(1, -1), "<folder>");
      text = text.replaceAll(once, "<folder>").replaceAll(form, "<folder>");
    }
  }
  // Each browser process names its element refs with its own random prefix, and
  // each server a shown page with its thread and a new id.
  return JSON.parse(
    text
      .replace(/\bocean-[0-9a-f]{8}-/g, "ocean-<page>-")
      .replace(/held-<id \d+>-html/g, "held-<page>-html"),
  );
}

/**
 * A video's size depends on when the frames arrived. What can be held to is that
 * the file is there, is an MP4 and has the size that was reported.
 */
function recorded(body: unknown) {
  const video = (body as { result?: { structuredContent?: Record<string, unknown> } } | null)
    ?.result?.structuredContent;
  if (typeof video?.path !== "string") return null;
  const bytes = NodeFS.readFileSync(video.path);
  return {
    sizeMatches: bytes.length === video.sizeBytes,
    mp4: bytes.subarray(4, 8).toString("latin1") === "ftyp",
  };
}

/** A request that asks to become a socket, and what a refusal answers. */
function refusedUpgrade(port: number, path: string, headers: Record<string, string>) {
  return new Promise<unknown>((resolve) => {
    const request = NodeHttp.request({
      port,
      host: "127.0.0.1",
      path,
      headers: {
        connection: "Upgrade",
        upgrade: "websocket",
        "sec-websocket-version": "13",
        "sec-websocket-key": "dGhlIHNhbXBsZSBub25jZQ==",
        ...headers,
      },
    });
    request.on("response", (response) => {
      let body = "";
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => resolve({ status: response.statusCode, body: errorBody(body) }));
    });
    request.on("upgrade", (_response, socket) => {
      socket.destroy();
      resolve({ upgraded: true });
    });
    // Node resets a refused upgrade's connection once it has answered.
    request.on("error", (error) => resolve({ error: (error as NodeJS.ErrnoException).code }));
    request.end();
  });
}

/** An error answer without the id that names one request. */
function errorBody(body: string): unknown {
  try {
    const { traceId: _, ...error } = JSON.parse(body) as Record<string, unknown>;
    return error;
  } catch {
    return body;
  }
}

/** A viewer of one tab: every message, with each picture answered. */
async function view(port: number, cookie: string, query: string) {
  const socket = new WebSocket(`ws://127.0.0.1:${port}/api/preview-stream/ws?${query}`, {
    headers: { Cookie: cookie },
  } as never);
  socket.binaryType = "arraybuffer";
  const messages: Array<Record<string, unknown>> = [];
  let pictures = 0;
  let jpeg = true;
  let closed: { code: number; reason: string } | undefined;
  socket.addEventListener("message", (event) => {
    if (typeof event.data === "string") {
      messages.push(JSON.parse(event.data) as Record<string, unknown>);
      return;
    }
    const bytes = new Uint8Array(event.data as ArrayBuffer);
    if (bytes.length > 0) {
      pictures += 1;
      jpeg &&= bytes[0] === 0xff && bytes[1] === 0xd8;
    }
    socket.send(JSON.stringify({ type: "ack" }));
  });
  socket.addEventListener("close", (event) => {
    closed = { code: event.code, reason: event.reason };
  });
  const until = async (what: string, done: () => boolean) => {
    for (let waited = 0; !done() && !closed; waited += 50) {
      if (waited > 20_000) throw new Error(`the stream never sent ${what}`);
      await sleep(50);
    }
  };
  await new Promise<void>((resolve) => {
    socket.addEventListener("open", () => resolve());
    socket.addEventListener("close", () => resolve());
  });
  const last = (type: string) => messages.findLast((message) => message.type === type);
  return {
    messages,
    last,
    send: (message: object) => socket.send(JSON.stringify(message)),
    until,
    closed: () => closed,
    pictures: () => ({ some: pictures > 0, jpeg }),
    close: () => socket.close(),
  };
}

async function stream(
  agent: Agent,
  steps: Array<[string, unknown]>,
  evaluate: (expression: string) => Promise<unknown>,
  refusedToAgent: () => Promise<unknown>,
  tabId: string,
  places: ReadonlyArray<string>,
) {
  const { port, cookie } = agent.server;
  const step = (name: string, value: unknown) =>
    steps.push([`stream: ${name}`, settle(agent.normalise(value), places)]);
  const tab = `threadId=held&tabId=${tabId}`;
  const http = async (path: string, init: RequestInit & { cookie?: string | null } = {}) => {
    const signed = init.cookie === null ? {} : { cookie: init.cookie ?? cookie };
    const response = await fetch(`http://127.0.0.1:${port}/api/preview-stream${path}`, {
      ...init,
      headers: signed,
    }).catch((error: { cause?: NodeJS.ErrnoException }) => error);
    // A server that answers without reading the body closes the connection under it.
    if (!(response instanceof Response)) return { failed: response.cause?.code };
    return {
      status: response.status,
      type: response.headers.get("content-type"),
      disposition: response.headers.get("content-disposition"),
      nosniff: response.headers.get("x-content-type-options"),
      body: errorBody(await response.text()),
    };
  };
  step("a socket path without an upgrade", await http(`/ws?${tab}`));
  step("another path", await http("/nothing"));
  step("reading the upload path", await http("/upload"));
  step("posting to the download path", await http("/download", { method: "POST" }));
  step("download without signing in", await http("/download", { cookie: null }));
  step("upload without signing in", await http("/upload", { method: "POST", cookie: null }));
  step("an unknown download", await http(`/download?${tab}&id=none`));
  const form = () => {
    const body = new FormData();
    body.append("files", new Blob(["picked"], { type: "text/plain" }), "picked.txt");
    return body;
  };
  step(
    "an upload nobody asked for",
    await http(`/upload?${tab}&chooser=none`, {
      method: "POST",
      body: form(),
    }),
  );
  step(
    "a viewer without signing in",
    await refusedUpgrade(port, `/api/preview-stream/ws?${tab}`, {}),
  );
  // KNOWN DIFFERENCE: Node drops the connection of an upgrade that names no tab,
  // and the Rust server answers 404. No client asks without one.
  const noTab = await refusedUpgrade(port, "/api/preview-stream/ws?threadId=held", { cookie });
  step("a viewer of no tab is not let in", !(noTab as { upgraded?: boolean }).upgraded);
  const unknown = await view(port, cookie, "threadId=held&tabId=tab_nope");
  await unknown.until("its close", () => unknown.closed() !== undefined);
  step("an unknown tab", unknown.closed());

  const reader = await workspace.restrictedCookie(agent.server, ["orchestration:read"]);
  const watching = await view(port, reader, tab);
  await watching.until("who has control", () => watching.last("control") !== undefined);
  step("a read-only viewer's control", watching.last("control"));
  watching.close();
  step(
    "upload with read access only",
    await http("/upload", { method: "POST", cookie: reader, body: form() }),
  );

  const viewer = await view(port, cookie, `${tab}&maxWidth=640&maxHeight=480`);
  await viewer.until("a picture", () => viewer.pictures().some);
  await viewer.until("who has control", () => viewer.last("control") !== undefined);
  step("first message", viewer.messages[0]);
  step("pictures", viewer.pictures());
  step("control", viewer.last("control"));
  // Read before the viewer takes control: the agent is refused while it holds it.
  const places_ = (await evaluate(
    `["#add", "#file", "#get"].map((selector) => { const r = document.querySelector(selector).getBoundingClientRect(); return [r.x + 5, r.y + r.height / 2]; })`,
  )) as Array<[number, number]>;
  const [add, file, get] = places_;
  viewer.send({ type: "takeControl" });
  await viewer.until("control taken", () => viewer.last("control")?.controller === "you");
  step("control taken", viewer.last("control"));
  step("the agent while a viewer has control", await refusedToAgent());
  const press = async ([x, y]: [number, number]) => {
    for (const action of ["move", "down", "up"]) {
      viewer.send({
        type: "mouse",
        action,
        x,
        y,
        button: action === "move" ? "none" : "left",
        buttons: action === "down" ? 1 : 0,
        clickCount: action === "move" ? 0 : 1,
        modifiers: 0,
      });
    }
    await sleep(500);
  };
  await press(add!);
  await press(file!);
  await viewer.until("the file picker", () => viewer.last("fileChooser") !== undefined);
  const chooser = viewer.last("fileChooser")!;
  step("the file picker", { ...chooser, id: "<chooser>" });
  step(
    "upload",
    await http(`/upload?${tab}&chooser=${String(chooser.id)}`, { method: "POST", body: form() }),
  );
  await sleep(500);
  await press(get!);
  await viewer.until("the download", () => viewer.last("download") !== undefined);
  await sleep(500);
  const download = viewer.last("download")!;
  step("the download", { ...download, id: "<download>" });
  step("its file", await http(`/download?${tab}&id=${String(download.id)}`));
  viewer.send({ type: "releaseControl" });
  await sleep(500);
  step("control released", viewer.last("control"));
  step("what the viewer did to the page", await evaluate("[count.textContent, document.title]"));
  step("message types", [...new Set(viewer.messages.map((message) => message.type))].toSorted());
  viewer.close();
}

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const baseDir = kind === "node" ? NodePath.join(run, "node") : NodePath.join(run, "rust-state");
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
    env: {
      OCEAN_SPEECH_WORKER: NodePath.join(repository, "apps/server/dist/bin.mjs"),
      OCEAN_SPEECH_NODE: process.execPath,
    },
  });
  // Once the server has made its folder: the browser is first needed by a tool.
  linkBrowser(baseDir);
  try {
    // Node keeps its state one folder further down than the Rust server's.
    const state = kind === "node" ? [NodePath.join(baseDir, "userdata")] : [];
    await tools(agent, steps, [...state, baseDir, run]);
  } finally {
    await agent.close();
  }
  return steps;
}

const CHART = `<!doctype html><html><head><style>body{margin:0;font:16px sans-serif;background:var(--background);color:var(--foreground)}div{height:90px;width:200px;background:var(--primary)}</style></head><body><h1>Chart</h1><div></div></body></html>`;

/** The agent's own pages: previewed for itself, then shown to the reader. */
async function pages(
  agent: Agent,
  call: (name: string, tool: string, input: object) => Promise<unknown>,
  steps: Array<[string, unknown]>,
) {
  const listing = await (await agent.open(agent.tokenOf("held"))).send("tools/list", {});
  const { tools } = (listing.body as { result: { tools: Array<{ name: string }> } }).result;
  steps.push(["the page tools as listed", tools.filter((tool) => tool.name.startsWith("html_"))]);
  const image = NodePath.join(run, "dot.png");
  NodeFS.writeFileSync(
    image,
    Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      "base64",
    ),
  );
  const file = NodePath.join(run, "page.html");
  NodeFS.writeFileSync(
    file,
    `<!doctype html><html><body><p>From a file</p><img src="${image.replaceAll("\\", "/")}"></body></html>`,
  );
  await call("preview a page", "html_preview", { html: CHART });
  await call("preview it narrow and light", "html_preview", {
    html: CHART,
    width: 320,
    appearance: "light",
  });
  const theme = agent.socket.send("subscribeHtmlPreviewTheme", {
    threadId: "held",
    theme: { appearance: "dark", colors: { "--primary": "#ff0000", "--background": "#001122" } },
  });
  await sleep(500);
  await call("preview in the viewer's colours", "html_preview", { html: CHART });
  agent.socket.interrupt(theme);
  await sleep(500);
  await call("preview once the viewer left", "html_preview", { html: CHART });
  await call("preview a file with a local image", "html_preview", { path: file });
  await call("preview both html and path", "html_preview", { html: CHART, path: file });
  await call("preview neither", "html_preview", {});
  await call("preview a missing file", "html_preview", { path: NodePath.join(run, "none.html") });
  await call("preview a missing image", "html_preview", {
    html: `<img src="${NodePath.join(run, "none.png").replaceAll("\\", "/")}">`,
  });
  await call("show a page", "html_render", { html: CHART, title: "Chart", height: 200 });
  await call("show a page from a file", "html_render", { path: file, title: "File", height: 100 });
  await call("show a page sized by the viewport", "html_render", {
    html: "<div style='height: 100vh'>tall</div>",
    title: "Tall",
    height: 100,
  });
  await call("show without a title", "html_render", { html: CHART, height: 100 });
}

async function tools(agent: Agent, steps: Array<[string, unknown]>, places: Array<string>) {
  const idle = await agent.open();
  const live = await agent.open(agent.tokenOf("held"));
  const call = async (name: string, tool: string, input: object, session = live) => {
    const answer = await session.tool(tool, input as never);
    const body = (answer.body as { result?: unknown; error?: unknown } | undefined) ?? null;
    let shown = settle(agent.normalise({ status: answer.status, body }), places);
    const file = tool === "preview_recording_stop" ? recorded(body) : null;
    if (file) {
      shown = JSON.parse(
        JSON.stringify(shown).replace(/(\\*"sizeBytes\\*":)\d+/g, "$10"),
      ) as unknown;
      steps.push([`${name}, the file`, file]);
    }
    steps.push([name, shown]);
    return body as { result?: { structuredContent?: Record<string, unknown> } } | null;
  };

  const listing = await live.send("tools/list", {});
  const { tools } = (listing.body as { result: { tools: Array<{ name: string }> } }).result;
  steps.push([
    "the browser tools as listed",
    tools.filter((tool) => /^(ocean_)?preview_/.test(tool.name)),
  ]);
  await call("status before a tab", "preview_status", {});
  await call("list before a tab", "ocean_preview_list", {});
  await call("open, no turn under way", "preview_open", { url: origin }, idle);
  await call("status from a finished chat", "preview_status", {}, idle);
  await call("open with another argument", "preview_open", { url: origin, bogus: 1 });
  await call("open", "preview_open", { url: origin });
  await sleep(1_000);
  await call("status", "preview_status", {});
  await call("snapshot", "preview_snapshot", {});
  await call("list", "ocean_preview_list", {});
  await call("click", "preview_act", { action: "click", locator: "role=button[name='Add one']" });
  await call("type", "preview_act", { action: "type", locator: "#name", text: "Ada" });
  await call("press", "preview_act", { action: "press", key: "Tab" });
  await call("select", "preview_act", { action: "select", locator: "#colour", values: ["green"] });
  await call("hover", "preview_act", { action: "hover", locator: "#hover" });
  await call("scroll", "preview_act", { action: "scroll", deltaY: 400 });
  await call("evaluate", "preview_evaluate", {
    expression:
      "({count: count.textContent, name: document.getElementById('name').value, colour: colour.value, hover: hover.textContent, y: scrollY})",
  });
  await call("wait for text", "preview_wait_for", { text: "far down" });
  await call("wait for nothing", "preview_wait_for", { text: "not there", timeoutMs: 500 });
  await call("click a missing element", "preview_act", {
    action: "click",
    locator: "#missing",
    timeoutMs: 500,
  });
  await call("act with modifiers it does not take", "preview_act", {
    action: "click",
    locator: "#add",
    modifiers: ["Shift"],
  });
  await call("act without its own argument", "preview_act", { action: "type", locator: "#name" });
  await call("ask", "preview_act", { action: "click", locator: "#ask" });
  await call("status with a dialog", "preview_status", {});
  await call("answer the dialog", "preview_dialog", { accept: true });
  await call("dialog with none", "preview_dialog", { accept: true });
  await call("evaluate the answer", "preview_evaluate", { expression: "document.title" });
  await call("evaluate an error", "preview_evaluate", { expression: "missing.thing" });
  await call("resize", "preview_resize", { mode: "freeform", width: 400, height: 500 });
  await call("appearance", "preview_set_appearance", { colorScheme: "dark" });
  await call("dark", "preview_evaluate", {
    expression: "[innerWidth, innerHeight, matchMedia('(prefers-color-scheme: dark)').matches]",
  });
  await call("snapshot without pixels", "preview_snapshot", { includeImage: false });
  await call("navigate", "preview_navigate", { url: `${origin}/second` });
  await call("navigate nowhere", "preview_navigate", { url: "http://127.0.0.1:1/" });
  await call("recording start", "preview_recording_start", {});
  await sleep(1_000);
  await call("recording stop", "preview_recording_stop", {});
  const status = await call("status at the end", "preview_status", {});
  const tabId = status?.result?.structuredContent?.tabId;
  await call("back to the page", "preview_navigate", { url: origin });
  await call("fill again", "preview_resize", { mode: "fill" });
  const evaluate = async (expression: string) => {
    const answer = await live.tool("preview_evaluate", { expression } as never);
    return (answer.body as { result: { structuredContent: { value: unknown } } }).result
      .structuredContent.value;
  };
  const refused = async () =>
    (await live.tool("preview_evaluate", { expression: "1" } as never)).body;
  await stream(agent, steps, evaluate, refused, String(tabId), places);
  const socketList = await agent.call("preview.list", { threadId: "held" });
  steps.push(["preview.list on the socket", settle(agent.normalise(socketList), places)]);
  await call("close an unknown tab", "ocean_preview_close", { tabId: "tab_nope" });
  await call("close", "ocean_preview_close", { tabId: tabId ?? "none" });
  await call("list after closing", "ocean_preview_list", {});
  await pages(agent, call, steps);
}

try {
  const node = await ask("node");
  const rust = await ask("rust");
  const failed = compareSteps("browser", node, rust, args.includes("--show-node"));
  process.exitCode = failed === 0 ? 0 : 1;
} finally {
  site.close();
}
