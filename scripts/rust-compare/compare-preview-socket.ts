#!/usr/bin/env node
// Sends the same preview tab requests to the Node server and the Rust server
// and compares each reply and each event. No browser is started: the client
// renders these tabs.
//
//   node scripts/rust-compare/compare-preview-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args, restrictedCookie, outcomeOf, sleep } = openWorkspace("preview");

/** Ids, times and the per-run epoch differ between any two runs. */
const normalise = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(normalise);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => {
        if (key === "serverEpoch") return [key, "<epoch>"];
        if ((key === "updatedAt" || key === "createdAt") && typeof entry === "string")
          return [key, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(entry) ? "<time>" : entry];
        if ((key === "tabId" || key === "openerTabId") && typeof entry === "string")
          return [key, entry.replace(/_[0-9a-f-]{36}$/, "_<epoch>")];
        return [key, normalise(entry)];
      }),
  );
};

type Results = Array<readonly [name: string, value: unknown]>;
/** What needs the headless browser, printed for both servers instead of compared. */
const listed: Array<Array<readonly [string, unknown]>> = [];

const thread = "thread-1";
const urls = [
  "localhost:5173",
  "example.com",
  "  https://Example.COM:443/a b?q=1#frag  ",
  "127.0.0.2:3000/path",
  "127.0.0.2.example.com:3000",
  "app.localhost:5173",
  "0.0.0.0?debug=1",
  "[::1]:8080/x",
  "localhost:443",
  "foo.localhost.",
  "http:/example.com",
  "HTTP://LOCALHOST:80/",
  "例え.jp/道",
  "file:///etc/passwd",
  "javascript:alert(1)",
  "mailto:a@example.com",
  "ftp://example.com",
  "https://user:password@example.com:bad/path",
  "intent://open",
  "http://",
];

async function scenario(kind: Kind, port: number): Promise<Results> {
  const results: Results = [];
  const own: Results = [];
  listed.push(own);
  const server = await start(kind, port);
  try {
    const owner = await connect(server);
    const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
    const nobody = await connect(server, await restrictedCookie(server, ["access:read"]));

    const events = owner.send("subscribePreviewEvents", {});
    const theme = owner.send("subscribeHtmlPreviewTheme", {
      threadId: thread,
      theme: { appearance: "dark", colors: { "--background": "#000000", "--text": "rgb(1 2 3)" } },
    });
    await owner.until(theme, (queue) => queue.length > 0, "theme");
    results.push(["theme accepted", owner.events(theme)]);
    await sleep(200);

    const call = async (name: string, tag: string, payload: Json, socket = owner) => {
      const reply = outcomeOf(await socket.call(tag, payload), normalise);
      results.push([name, reply]);
      return reply as { success?: Json };
    };

    await call("list empty", "preview.list", { threadId: thread });
    const blank = await call("open blank", "preview.open", { threadId: ` ${thread} ` });
    const tab = String(blank.success?.tabId);
    for (const url of urls) await call(`open ${url}`, "preview.open", { threadId: "urls", url });
    await call("open everything", "preview.open", {
      threadId: thread,
      url: "localhost:3000",
      viewport: { _tag: "preset", presetId: "ipad-air", width: 820, height: 1180 },
      profileId: " work ",
      runtime: "desktop",
      colorScheme: "dark",
      zoomFactor: 1.25,
      reveal: true,
      unknownField: 1,
    });
    const bad: Array<[string, Json]> = [
      ["no thread", {}],
      ["blank thread", { threadId: "  " }],
      ["blank url", { threadId: thread, url: "  " }],
      ["long url", { threadId: thread, url: `a.com/${"a".repeat(2050)}` }],
      ["null url", { threadId: thread, url: null }],
      [
        "bad viewport",
        { threadId: thread, viewport: { _tag: "freeform", width: 10, height: 500 } },
      ],
      [
        "huge viewport",
        { threadId: thread, viewport: { _tag: "freeform", width: 3840, height: 3840 } },
      ],
      [
        "bad preset",
        { threadId: thread, viewport: { _tag: "preset", presetId: "x", width: 300, height: 500 } },
      ],
      ["bad zoom", { threadId: thread, zoomFactor: 1.2 }],
      ["bad scheme", { threadId: thread, colorScheme: "blue" }],
      ["bad runtime", { threadId: thread, runtime: "cloud" }],
      ["control profile", { threadId: thread, profileId: "a\u0001b" }],
    ];
    for (const [name, payload] of bad) await call(`open ${name}`, "preview.open", payload);

    const status = (tabId: string, navStatus: Json) => ({
      threadId: thread,
      tabId,
      navStatus,
      canGoBack: true,
      canGoForward: false,
    });
    const page = { url: "http://localhost:3000/", title: "Sample" };
    await call("report loading", "preview.reportStatus", status(tab, { _tag: "Loading", ...page }));
    await call("report success", "preview.reportStatus", status(tab, { _tag: "Success", ...page }));
    await call(
      "report failed",
      "preview.reportStatus",
      status(tab, {
        _tag: "LoadFailed",
        ...page,
        code: -102,
        description: "ERR_CONNECTION_REFUSED",
        download: { id: "d1", fileName: "a.zip" },
      }),
    );
    await call("report idle", "preview.reportStatus", status(tab, { _tag: "Idle" }));
    await call("report unknown tab", "preview.reportStatus", status("nope", { _tag: "Idle" }));
    await call(
      "report long title",
      "preview.reportStatus",
      status(tab, { _tag: "Success", url: page.url, title: "x".repeat(513) }),
    );
    await call("report missing status", "preview.reportStatus", { threadId: thread, tabId: tab });

    const viewport = { _tag: "freeform", width: 390, height: 844 };
    await call("resize", "preview.resize", { threadId: thread, tabId: tab, viewport });
    await call("resize fill", "preview.resize", {
      threadId: thread,
      tabId: tab,
      viewport: { _tag: "fill" },
    });
    await call("resize unknown", "preview.resize", { threadId: "other", tabId: tab, viewport });
    await call("resize no viewport", "preview.resize", { threadId: thread, tabId: tab });
    await call("adjust", "preview.adjust", {
      threadId: thread,
      tabId: tab,
      colorScheme: "light",
      zoomFactor: 2,
    });
    await call("adjust requests", "preview.adjust", {
      threadId: thread,
      tabId: tab,
      hardReload: true,
      clear: "cache",
    });
    await call("adjust nothing", "preview.adjust", {
      threadId: thread,
      tabId: tab,
      hardReload: false,
    });
    await call("adjust unknown", "preview.adjust", { threadId: thread, tabId: "nope" });
    await call("list", "preview.list", { threadId: thread });

    const profiles = [{ id: "default", name: "Default", kind: "persistent" }];
    await call("profiles", "preview.reportProfiles", {
      profiles,
      defaultProfileId: "default",
      recordingFrameRate: 60,
    });
    await call("profiles bad rate", "preview.reportProfiles", {
      profiles,
      defaultProfileId: "default",
      recordingFrameRate: 25,
    });
    await call("profiles missing default", "preview.reportProfiles", { profiles });

    for (const [name, socket] of [
      ["read-only", reader],
      ["no access", nobody],
    ] as const) {
      await call(`${name} list`, "preview.list", { threadId: "other" }, socket);
      await call(`${name} open`, "preview.open", { threadId: "other" }, socket);
      await call(
        `${name} resize`,
        "preview.resize",
        { threadId: thread, tabId: tab, viewport },
        socket,
      );
      await call(`${name} adjust`, "preview.adjust", { threadId: thread, tabId: tab }, socket);
      await call(`${name} close`, "preview.close", { threadId: "other" }, socket);
      await call(`${name} report`, "preview.reportStatus", status("x", { _tag: "Idle" }), socket);
      await call(
        `${name} profiles`,
        "preview.reportProfiles",
        { profiles: [], defaultProfileId: "default" },
        socket,
      );
    }
    for (const socket of [reader, nobody]) {
      for (const [stream, payload] of [
        ["subscribePreviewEvents", {}],
        [
          "subscribeHtmlPreviewTheme",
          { threadId: "other", theme: { appearance: "light", colors: {} } },
        ],
      ] as const) {
        const id = socket.send(stream, payload);
        await sleep(300);
        results.push([
          `${socket === reader ? "read-only" : "no access"} ${stream}`,
          socket.events(id).map((event) => (event.exit ? outcomeOf(event, normalise) : event)),
        ]);
      }
    }
    for (const [name, payload] of [
      ["bad appearance", { threadId: thread, theme: { appearance: "blue", colors: {} } }],
      [
        "bad color",
        { threadId: thread, theme: { appearance: "dark", colors: { "--a": "url(x)" } } },
      ],
      ["no thread", { theme: { appearance: "dark", colors: {} } }],
    ] as Array<[string, Json]>) {
      await call(`theme ${name}`, "subscribeHtmlPreviewTheme", payload);
    }

    await call("close one", "preview.close", { threadId: thread, tabId: tab });
    await call("close again", "preview.close", { threadId: thread, tabId: tab });
    await call("close thread", "preview.close", { threadId: thread });
    await call("close empty thread", "preview.close", { threadId: "nothing" });
    await call("close blank tab id", "preview.close", { threadId: thread, tabId: " " });
    await call("list after close", "preview.list", { threadId: thread });
    await sleep(500);
    results.push(["events", owner.events(events).map(normalise)]);

    // Node's headless browser takes over a server tab; the Rust server has none.
    const served = await call("open server tab", "preview.open", {
      threadId: "served",
      runtime: "server",
    });
    await call("report server tab", "preview.reportStatus", {
      ...status(String(served.success?.tabId), { _tag: "Success", ...page }),
      threadId: "served",
    });
    await sleep(500);
    const taken = outcomeOf(await owner.call("preview.list", { threadId: "served" }), normalise);
    own.push(["list server tab", taken]);
    owner.close();
    reader.close();
    nobody.close();
  } finally {
    await server.stop();
  }
  return results;
}

const short = (text: string) => (text.length > 500 ? `${text.slice(0, 500)}…` : text);
const around = (a: string, b: string) => {
  let at = 0;
  while (at < a.length && a[at] === b[at]) at++;
  const from = Math.max(0, at - 200);
  return `\n  node=${short(a.slice(from))}\n  rust=${short(b.slice(from))}`;
};

const node = await scenario("node", 4975);
const rust = new Map(await scenario("rust", 4976));
let passed = 0;
let failed = 0;
for (const [name, value] of node) {
  const expected = JSON.stringify(value) ?? "";
  const actual = JSON.stringify(rust.get(name)) ?? "";
  if (expected === actual) {
    passed++;
    if (args.includes("--show")) console.log(`PASS ${name} ${short(actual)}`);
  } else {
    failed++;
    console.log(`FAIL ${name}${around(expected, actual)}`);
  }
}
console.log("\nNeeds Node's headless browser:");
for (const [index, [name, value]] of listed[0]!.entries()) {
  console.log(
    `  ${name}\n    node=${JSON.stringify(value)}\n    rust=${JSON.stringify(listed[1]![index]![1])}`,
  );
}
console.log(`\nPreview socket comparison: ${passed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
