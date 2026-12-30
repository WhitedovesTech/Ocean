#!/usr/bin/env node
// Gives the Node server and the Rust server the same keybindings files and
// compares the bindings and problems each sends, what saving and removing
// answer, and the files each leaves on disk.
//
//   node scripts/rust-compare/compare-keybindings-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { KEYBINDINGS_DEFAULTS_DIGEST } from "@ocean/shared/keybindings";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args, sleep, restrictedCookie, outcomeOf } =
  openWorkspace("keybindings");

const rule = (key: string, command: string, when?: string): Json =>
  when === undefined ? { key, command } : { key, command, when };

/** Each scenario starts both servers on its own copy of these files. */
const FILES: Record<string, { keybindings?: string; migrations?: string }> = {
  fresh: {},
  custom: {
    keybindings: `// hand written
[
  { "key": "meta+k", "command": "commandPalette.toggle", "when": "!terminalFocus&&!previewFocus", },
  { "key": " mod+b ", "command": "sidebar.toggle", "extra": 1 },
  { "key": "mod+shift+x", "command": "script.build.run" },
  { "key": "ctrl+tab", "command": "thread.recent.next", "when": "isDesktop" },
  { "key": "mod+alt+enter", "command": "composer.sendBackground", "when": "composerFocus && draftThreadRoute" },
  { "key": "mod+j", "command": "diff.toggle" },
  { "key": "mod+shift+3", "command": "usage.period.month", "when": "usagePageOpen" },
  { "key": "mod++", "command": "preview.zoomIn", "when": "!(previewFocus || terminalFocus)" },
  { "key": "space", "command": "usage.cost" },
]`,
  },
  invalid: {
    keybindings: JSON.stringify([
      rule("mod+k", "no.such.command"),
      rule("mod+k+j", "sidebar.toggle"),
      rule("mod+k", "sidebar.toggle", "a &&"),
      rule("mod+k", "sidebar.toggle", "a & b"),
      "text",
      42,
      null,
      [],
      { command: "sidebar.toggle" },
      { key: "mod+k" },
      { key: 3, command: "sidebar.toggle" },
      rule("", "sidebar.toggle"),
      rule("x".repeat(70), "sidebar.toggle"),
      rule("mod+k", "sidebar.toggle", ""),
      rule("mod+k", "script.Bad.run"),
      { key: "mod+k", command: "sidebar.toggle", when: null },
      { key: "mod+k", command: 3 },
      { key: "mod+k", command: "" },
      { key: "mod+k", command: null },
      { key: "mod+k", command: "sidebar.toggle", when: 3 },
      rule("mod+k", "sidebar.toggle", "a".repeat(260)),
      rule("mod+k", "sidebar.toggle", `${"(".repeat(70)}a${")".repeat(70)}`),
      { key: null, command: "sidebar.toggle" },
      { key: "  ", command: "sidebar.toggle" },
      rule("mod+i", "terminal.toggle"),
    ]),
  },
  object: { keybindings: `{ "key": "mod+k" }` },
  broken: { keybindings: `[ {` },
  empty: { keybindings: "" },
  crowded: {
    keybindings: JSON.stringify(
      Array.from({ length: 254 }, (_, index) => rule("mod+k", `script.s${index}.run`)),
    ),
  },
  settled: { keybindings: "[]", migrations: "thread.next:ctrl+tab\nunknown\n" },
};

type Step = readonly [name: string, tag: string, payload: Json];
const upsert = (name: string, payload: Json): Step => [name, "server.upsertKeybinding", payload];
const remove = (name: string, payload: Json): Step => [name, "server.removeKeybinding", payload];

const STEPS: Partial<Record<string, Step[]>> = {
  custom: [
    upsert("add", rule("mod+shift+y", "script.test.run")),
    upsert("trimmed", { key: "  mod+y ", command: "script.test.run", when: " terminalFocus " }),
    upsert(
      "same spelled differently",
      rule("cmd+k", "commandPalette.toggle", "!terminalFocus && !previewFocus"),
    ),
    upsert("replace", {
      ...rule("mod+u", "script.build.run"),
      replace: rule("mod+shift+x", "script.build.run"),
    }),
    upsert("sibling defaults", rule("mod+e", "terminal.previous", "terminalFocus")),
    upsert("sibling defaults replaced", {
      ...rule("mod+alt+n", "chat.new"),
      replace: rule("mod+n", "chat.new", "!terminalFocus"),
    }),
    upsert("unreadable key", rule("mod+a+b", "sidebar.toggle")),
    upsert("unreadable when", rule("mod+y", "sidebar.toggle", "&&")),
    upsert("excess field", { ...rule("mod+y", "navigation.back"), other: true }),
    upsert("unknown command", rule("mod+y", "no.such")),
    upsert("empty key", rule(" ", "sidebar.toggle")),
    upsert("missing key", { command: "sidebar.toggle" }),
    upsert("number key", { key: 1, command: "sidebar.toggle" }),
    upsert("bad replace", { ...rule("mod+y", "sidebar.toggle"), replace: { key: "mod+y" } }),
    upsert("null when", { key: "mod+y", command: "sidebar.toggle", when: null }),
    remove("remove", rule("mod+shift+y", "script.test.run")),
    remove(
      "remove differently spelled",
      rule("meta+k", "commandPalette.toggle", "!terminalFocus&&!previewFocus"),
    ),
    remove("remove nothing", rule("mod+9", "sidebar.toggle")),
    remove("remove bad input", { key: "mod+y" }),
  ],
  invalid: [
    upsert("keeps what it cannot read", rule("mod+g", "diff.toggle")),
    remove("keeps what it cannot read on remove", rule("mod+i", "terminal.toggle")),
  ],
  broken: [
    upsert("save over broken", rule("mod+g", "diff.toggle")),
    remove("remove from broken", rule("mod+g", "diff.toggle")),
  ],
  object: [upsert("save over object", rule("mod+g", "diff.toggle"))],
  crowded: [
    upsert("truncates", rule("mod+g", "script.new.run")),
    upsert("no room for siblings", rule("mod+g", "preview.zoomIn", "previewFocus")),
  ],
  fresh: [
    upsert("save", rule("mod+g", "diff.toggle", "!terminalFocus")),
    remove("remove default", rule("mod+b", "sidebar.toggle")),
  ],
};

const digest = KEYBINDINGS_DEFAULTS_DIGEST;
const COMPACT = { keybindingsOverridesOnly: true, keybindingsDefaultsDigest: digest };
/** Saving and removing name the same wish differently. */
const COMPACT_SAVE = { overridesOnly: true, keybindingsDefaultsDigest: digest };

async function scenario(kind: Kind, name: string) {
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  NodeFS.rmSync(NodePath.join(run, kind === "node" ? "node" : "rust-state"), {
    recursive: true,
    force: true,
    maxRetries: 10,
    retryDelay: 300,
  });
  // Rust refuses a state folder it did not protect, so it makes its own.
  if (kind === "rust") await (await start(kind, 0)).stop();
  else NodeFS.mkdirSync(state, { recursive: true });
  const files = FILES[name]!;
  const keybindingsPath = NodePath.join(state, "keybindings.json");
  const migrationsPath = NodePath.join(state, "keybindings-migrations");
  for (const path of [keybindingsPath, migrationsPath]) NodeFS.rmSync(path, { force: true });
  if (files.keybindings !== undefined) NodeFS.writeFileSync(keybindingsPath, files.keybindings);
  if (files.migrations !== undefined) NodeFS.writeFileSync(migrationsPath, files.migrations);
  const read = (path: string) =>
    NodeFS.existsSync(path) ? NodeFS.readFileSync(path, "utf8") : null;

  const results: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const config = async (payload: Json) => {
      const reply = await socket.call("server.getConfig", payload);
      const value = (reply.exit as { value?: Json }).value ?? {};
      return {
        keybindings: value.keybindings,
        overridesOnly: value.keybindingsOverridesOnly ?? null,
        issues: value.issues,
      };
    };
    const files = () => ({ file: read(keybindingsPath), migrations: read(migrationsPath) });
    results.push(["start files", files()]);
    results.push(["config", await config({})]);
    results.push(["compact config", await config(COMPACT)]);
    results.push([
      "compact config, old digest",
      await config({ keybindingsOverridesOnly: true, keybindingsDefaultsDigest: "old" }),
    ]);
    results.push(["config without bindings", await config({ omitKeybindings: true })]);

    const updates = socket.send("subscribeServerConfig", {});
    const compact = socket.send("subscribeServerConfig", COMPACT);
    const changes = (id: number) =>
      socket
        .events(id)
        .filter((event) => (event as Json).type === "keybindingsUpdated")
        .map((event) => (event as Json).payload);
    await socket.until(updates, (queue) => queue.length > 0, "snapshot");
    await socket.until(compact, (queue) => queue.length > 0, "snapshot");
    for (const [step, tag, payload] of STEPS[name] ?? []) {
      const sent = changes(updates).length;
      const reply = await socket.call(tag, payload);
      const outcome = outcomeOf(reply, (value) => value) as Json;
      results.push([step, outcome]);
      results.push([`${step}: files`, files()]);
      const compacted = await socket.call(tag, { ...payload, ...COMPACT_SAVE });
      results.push([`${step}: compact`, outcomeOf(compacted, (value) => value)]);
      if (outcome.success !== undefined) {
        await socket.until(updates, () => changes(updates).length > sent, `${step} event`);
      }
    }
    // A change made by hand arrives too.
    const sent = changes(updates).length;
    NodeFS.writeFileSync(keybindingsPath, JSON.stringify([rule("mod+1", "sidebar.toggle")]));
    await socket.until(updates, () => changes(updates).length > sent, "file event");
    await sleep(500);
    results.push(["last change", changes(updates).at(-1)]);
    results.push(["last compact change", changes(compact).at(-1)]);
    socket.close();

    if (name === "fresh") {
      const reader = await connect(server, await restrictedCookie(server, ["orchestration:read"]));
      for (const [step, tag, payload] of STEPS.fresh!) {
        const reply = await reader.call(tag, payload);
        results.push([`${step} without permission`, outcomeOf(reply, (value) => value)]);
      }
      reader.close();
    }
  } finally {
    await server.stop();
  }
  return results;
}

/** The order of an object's members means nothing to a client. */
const sorted = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => [key, sorted(entry)]),
  );
};

/** Each side has its own state folder. File contents are strings: compared exactly. */
const normalise = (value: unknown) =>
  JSON.stringify(sorted(value))
    .replaceAll(JSON.stringify(run).slice(1, -1), "<run>")
    .replaceAll("\\\\node\\\\userdata\\\\", "\\\\<state>\\\\")
    .replaceAll("\\\\rust-state\\\\", "\\\\<state>\\\\")
    .replaceAll("/node/userdata/", "/<state>/")
    .replaceAll("/rust-state/", "/<state>/");

let passed = 0;
let failed = 0;
const only = args.indexOf("--only") === -1 ? undefined : args[args.indexOf("--only") + 1];
for (const name of Object.keys(FILES)) {
  if (only !== undefined && name !== only) continue;
  const node = await scenario("node", name);
  const rust = await scenario("rust", name);
  for (let index = 0; index < Math.max(node.length, rust.length); index++) {
    const step = node[index]?.[0] ?? rust[index]![0];
    const expected = normalise(node[index]?.[1] ?? null);
    const actual = normalise(rust[index]?.[1] ?? null);
    if (args.includes("--dump")) console.log(`NODE ${name} ${step} ${expected}`);
    if (expected === actual) {
      passed++;
      console.log(`PASS ${name} ${step}${args.includes("--show") ? ` ${actual}` : ""}`);
    } else {
      failed++;
      let at = 0;
      while (expected[at] === actual[at]) at++;
      const from = Math.max(0, at - 300);
      console.log(
        `FAIL ${name} ${step}\n  node=…${expected.slice(from, at + 500)}\n  rust=…${actual.slice(from, at + 500)}`,
      );
    }
  }
}
console.log(`\nKeybindings socket comparison: ${passed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
