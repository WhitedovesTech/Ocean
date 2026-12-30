#!/usr/bin/env node
// Asks the Node server and the Rust server for local servers, to stop one and
// to clear browser profiles, and compares every reply. The web servers are
// this run's own, on loopback.
//
//   node scripts/rust-compare/compare-local-servers-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, project, restrictedCookie, outcomeOf, sleep } =
  openWorkspace("local-servers");

const pages: NodeHttp.Server[] = [];
const serve = async (
  status: number,
  headers: Record<string, string> = {},
  host = "127.0.0.1",
  port = 0,
) => {
  const server = NodeHttp.createServer((_, response) => {
    response.writeHead(status, headers);
    response.end(status === 204 || status === 205 ? undefined : "<!doctype html>");
  });
  await new Promise<void>((resolve) => server.listen(port, host, resolve));
  pages.push(server);
  return (server.address() as { port: number }).port;
};
const free = async () => {
  const port = await serve(200);
  await new Promise((resolve) => pages.pop()!.close(resolve));
  return port;
};

const html = { "content-type": "text/html; charset=utf-8" };
const ports = {
  html: await serve(200, html),
  xhtml: await serve(200, { "content-type": "Application/XHTML+xml" }),
  json: await serve(200, { "content-type": "application/json" }),
  empty: await serve(204, html),
  reset: await serve(205, html),
  moved: await serve(302, { location: "/next" }),
  nowhere: await serve(302),
  missing: await serve(404, html),
  six: await serve(200, html, "::1"),
  late: await free(),
  idle: await free(),
  closed: await free(),
  terminal: await free(),
};
const local = (port: number, path = "") => `http://localhost:${port}${path}`;
const asked = [
  local(ports.html, "/a b?q=1#frag"),
  `http://127.0.0.1:${ports.html}/other`,
  local(ports.html, "/a b?q=1#other"),
  `http://0.0.0.0:${ports.xhtml}`,
  local(ports.json),
  local(ports.empty),
  local(ports.reset),
  local(ports.moved),
  local(ports.nowhere),
  local(ports.missing),
  `http://[::1]:${ports.six}/six`,
  local(ports.late),
  local(ports.closed),
  `https://localhost:${ports.html}`,
  `http://user:pass@localhost:${ports.html}`,
  "http://example.com:80",
  "ftp://localhost/x",
  `localhost:${ports.html}`,
  "not a url",
];

const listener = NodePath.join(project, "listen.mjs");
NodeFS.writeFileSync(
  listener,
  `import { createServer } from "node:http";
createServer((_, response) => response.end("plain")).listen(${ports.terminal}, "127.0.0.1");
`,
);

/** Times and run folders differ; so does the id of a process a server started. */
const normalise = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(normalise);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => {
        if (key === "scannedAt" && typeof entry === "string")
          return [key, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(entry) ? "<time>" : entry];
        if (key === "pid" && typeof entry === "number" && entry !== process.pid)
          return [key, "<pid>"];
        if (key === "cause") return [key, "<cause>"];
        return [key, normalise(entry)];
      }),
  );
};

type Results = Array<readonly [name: string, value: unknown]>;

const profiles = (kind: Kind) =>
  NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
    "server-browser",
    "profiles",
  );

async function scenario(kind: Kind, port: number, env: Record<string, string> = {}) {
  const results: Results = [];
  const server = await start(kind, port, [], env);
  try {
    const owner = await connect(server);
    const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    const nobody = await connect(server, await restrictedCookie(server, ["access:read"]));
    const tag = "subscribeDiscoveredLocalServers";
    // Rescans run only while some client is in the foreground, as it reports.
    const activity = (changes: Json) => ({
      clientId: "compare",
      clientKind: "web",
      visible: true,
      focused: true,
      recentlyInteracted: true,
      scopes: [],
      ttlMs: 120_000,
      observedAt: new Date().toISOString(),
      ...changes,
    });
    const quiet = await connect(server);
    const idle = quiet.send(tag, { configuredUrls: [local(ports.idle)] });
    await quiet.until(idle, (queue) => queue.length > 0, "the quiet list");
    await serve(200, html, "127.0.0.1", ports.idle);
    const idlePage = pages.at(-1)!;
    /** Long enough for two rescans. */
    const listsAfterAWhile = async (name: string) => {
      await sleep(7_000);
      results.push([name, quiet.events(idle).length]);
    };
    await listsAfterAWhile("nobody reporting");
    const reported = await quiet.call(
      "server.reportClientActivity",
      activity({ focused: false, recentlyInteracted: false }),
    );
    results.push(["report", outcomeOf(reported, normalise)]);
    await listsAfterAWhile("only a background client");
    await quiet.call("server.reportClientActivity", activity({ visible: false }));
    await listsAfterAWhile("only a hidden client");
    const passing = await connect(server);
    await passing.call("server.reportClientActivity", activity({ clientId: "passing" }));
    passing.close();
    await listsAfterAWhile("the foreground client has left");
    const bad = await quiet.call("server.reportClientActivity", activity({ visible: "yes" }));
    results.push(["bad report", (bad.exit as Json | undefined)?._tag ?? null]);
    await quiet.call("server.reportClientActivity", activity({}));
    await quiet.until(idle, (queue) => queue.length > 1, "the foreground rescan");
    results.push(["with a client in front", normalise(quiet.events(idle)[1])]);
    quiet.close();
    idlePage.closeAllConnections();
    idlePage.close();
    // Node names every socket's client 0, so closing one also drops what the
    // same sign-in reported on others. The closing is let through first.
    await sleep(500);
    await owner.call("server.reportClientActivity", activity({}));

    const first = async (name: string, payload: Json, socket = owner) => {
      const id = socket.send(tag, payload);
      const [reply] = await socket.until(id, (queue) => queue.length > 0, name);
      results.push([name, reply!.exit ? outcomeOf(reply!, normalise) : normalise(reply)]);
      return id;
    };
    await first("nothing asked", {});
    await first("empty list", { configuredUrls: [] });
    const watching = await first("asked", { configuredUrls: asked });
    await first("asked reader", { configuredUrls: [local(ports.html)] }, reader);
    await first("asked nobody", { configuredUrls: [local(ports.html)] }, nobody);
    await first("asked padded", { configuredUrls: [`  ${local(ports.html)}  `] });
    await first("too many", { configuredUrls: Array(33).fill(local(ports.html)) });
    await first("blank url", { configuredUrls: ["  "] });
    await first("long url", { configuredUrls: [local(ports.html, `/${"a".repeat(2_100)}`)] });
    await first("not a list", { configuredUrls: "x" });
    await first("null list", { configuredUrls: null });

    // A server that starts later shows once the last answer is out of date.
    await serve(200, html, "127.0.0.1", ports.late);
    const later = pages.at(-1)!;
    await owner.until(watching, (queue) => queue.length > 1, "a change");
    results.push(["changed", normalise(owner.events(watching)[1])]);
    await new Promise((resolve) => {
      later.closeAllConnections();
      later.close(resolve);
    });

    // A server a terminal started is listed with nothing asked.
    const terminal = { threadId: "thread-1", terminalId: "term-1" };
    await owner.call("terminal.open", { ...terminal, cwd: project, cols: 80, rows: 24 });
    const owned = owner.send(tag, {});
    await owner.until(owned, (queue) => queue.length > 0, "before the terminal server");
    await owner.call("terminal.write", {
      ...terminal,
      data: `& "${process.execPath}" "${listener}"\r`,
    });
    const lists = (queue: Json[], some: boolean) =>
      queue.some((message) => (message.servers as Json[])?.length > 0 === some);
    await owner.until(owned, (queue) => lists(queue, true), "the terminal server");
    const shown = owner.events(owned).at(-1)!;
    results.push(["terminal server", normalise(shown)]);
    const found = (shown.servers as Json[])[0]!;
    results.push(["terminal server pid is real", typeof found.pid === "number" && found.pid > 0]);

    const stop = async (name: string, payload: unknown, socket = owner) => {
      const reply = await socket.call("preview.stopLocalServer", payload as Json);
      results.push([name, outcomeOf(reply, normalise)]);
    };
    await stop("stop listed", { pid: found.pid, port: found.port });
    await stop("stop other", { pid: process.pid, port: ports.html });
    await stop("stop reader", { pid: found.pid, port: found.port }, reader);
    await stop("stop nobody", { pid: found.pid, port: found.port }, nobody);
    await stop("stop no pid", { port: ports.html });
    await stop("stop bad port", { pid: 1, port: 70_000 });
    await stop("stop null", null);
    await sleep(500);
    results.push([
      "still listening after stop",
      await fetch(local(ports.terminal)).then((reply) => reply.text()),
    ]);
    await owner.call("terminal.close", { ...terminal, deleteHistory: true });
    await owner.until(owned, (queue) => lists(queue.slice(1), false), "the server gone");
    results.push(["terminal server gone", normalise(owner.events(owned).at(-1))]);

    const folder = profiles(kind);
    for (const name of ["default", "my%20work", "a.b", "%2E%2E", "...", "incognito", "keep"]) {
      NodeFS.mkdirSync(NodePath.join(folder, name, "Default"), { recursive: true });
      NodeFS.writeFileSync(NodePath.join(folder, name, "Default", "Cookies"), "made up");
    }
    const clear = async (name: string, payload: unknown, socket = owner) => {
      const reply = await socket.call("preview.clearProfile", payload as Json);
      results.push([name, outcomeOf(reply, normalise)]);
      results.push([`${name} leaves`, NodeFS.readdirSync(folder).toSorted()]);
    };
    await clear("clear reader", { profileId: "default" }, reader);
    await clear("clear nobody", { profileId: "default" }, nobody);
    await clear("clear default", { profileId: " default " });
    await clear("clear spaced", { profileId: "my work" });
    await clear("clear dotted", { profileId: "a.b" });
    await clear("clear dots", { profileId: ".." });
    await clear("clear three dots", { profileId: "..." });
    await clear("clear dot", { profileId: "." });
    await clear("clear incognito", { profileId: "incognito" });
    await clear("clear unknown", { profileId: "never-made" });
    await clear("clear slash", { profileId: "../keep" });
    await clear("clear blank", { profileId: " " });
    await clear("clear long", { profileId: "a".repeat(65) });
    await clear("clear control", { profileId: "a\u0001" });
    await clear("clear number", { profileId: 4 });
    await clear("clear null", null);

    owner.close();
    reader.close();
    nobody.close();
  } finally {
    await server.stop();
  }
  return results;
}

const base = 46_900 + (process.pid % 200) * 4;
const results: Record<Kind, Results> = { node: [], rust: [] };
for (const [kind, offset] of [
  ["node", 0],
  ["rust", 1],
] as const) {
  results[kind] = await scenario(kind, base + offset);
  // With listener discovery off, only the asked addresses are checked.
  const off = await start(kind, base + offset + 2, [], { OCEAN_PORT_DISCOVERY: "0" });
  try {
    const socket = await connect(off);
    const id = socket.send("subscribeDiscoveredLocalServers", { configuredUrls: asked });
    await socket.until(id, (queue) => queue.length > 0, "without discovery");
    results[kind].push(["without discovery", normalise(socket.events(id)[0])]);
    socket.close();
  } finally {
    await off.stop();
  }
}
for (const page of pages) {
  page.closeAllConnections();
  page.close();
}

const { node, rust } = results;
let same = 0;
const different: string[] = [];
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const a = JSON.stringify(node[index]);
  const b = JSON.stringify(rust[index]);
  if (a === b) same++;
  else different.push(`node ${a?.slice(0, 2500)}\nrust ${b?.slice(0, 2500)}`);
}
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
console.log(`\n${same} identical, ${different.length} different (details in ${run})`);
for (const difference of different) console.log(`\n${difference}`);
process.exitCode = different.length === 0 ? 0 : 1;
