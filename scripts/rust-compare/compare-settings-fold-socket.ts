#!/usr/bin/env node
// Seeds the old per-project database columns and settings maps into each
// server's own database, starts it, and compares what each moved into
// `projectSettingsOverrides`, on disk and on the wire, and that it happens once.
//
//   node scripts/rust-compare/compare-settings-fold-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, args, outcomeOf } = openWorkspace("settings-fold");

const script = (id: string, more: Json = {}) => ({
  id,
  name: `Script ${id}`,
  command: `echo ${id}`,
  icon: "play",
  runOnWorktreeCreate: false,
  ...more,
});
const model = { instanceId: "codex", model: "gpt-5.4" };

// project, model column, thread mode column, auto pull, scripts column, deleted
const projects: Array<[string, string | null, string | null, number, string, boolean]> = [
  ["plain", null, null, 0, "[]", false],
  ["model", JSON.stringify(model), "worktree", 1, "[]", false],
  [
    "old-model",
    JSON.stringify({
      provider: "claudeAgent",
      model: " opus ",
      options: { effort: "high", on: true, n: 1 },
    }),
    "local",
    0,
    JSON.stringify([
      script("a"),
      script("b", { runOnWorktreeCreate: true, previewUrl: "http://x" }),
    ]),
    false,
  ],
  ["bad-values", "not json", "sometimes", 0, JSON.stringify([script("a"), { id: "z" }]), false],
  ["bad-model", JSON.stringify({ instanceId: "codex" }), null, 0, "not json", false],
  ["kept", JSON.stringify(model), "local", 1, JSON.stringify([script("column")]), false],
  ["reset", null, null, 0, JSON.stringify([script("column")]), false],
  ["map-scripts", null, null, 0, JSON.stringify([script("column")]), false],
  ["gone", JSON.stringify(model), "worktree", 1, "[]", true],
];

const legacy = {
  projectAgentBrowserAccessOverrides: { plain: false },
  projectAutoPullOverrides: { plain: true, kept: false },
  projectScriptOverrides: { reset: null, "map-scripts": [script("map")] },
  projectSettingsOverrides: { kept: { defaultThreadEnvMode: "worktree" } },
};

const interesting = [
  "projectSettingsOverrides",
  "projectSettingsFolded",
  "projectAgentBrowserAccessOverrides",
  "projectAutoPullOverrides",
  "projectScriptOverrides",
];
const sorted = (value: unknown): unknown =>
  Array.isArray(value)
    ? value.map(sorted)
    : value !== null && typeof value === "object"
      ? Object.fromEntries(
          Object.entries(value)
            .map(([name, item]) => [name, sorted(item)] as const)
            .toSorted(([a], [b]) => a.localeCompare(b)),
        )
      : value;
const pick = (settings: Json) =>
  sorted(Object.fromEntries(interesting.map((key) => [key, settings[key] ?? null])));

const stateDir = (kind: Kind) =>
  kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");

async function scenario(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  // Makes the database.
  await (await start(kind, 0)).stop();
  const database = NodeFS.readdirSync(stateDir(kind)).find((name) => name === "statev2.sqlite");
  if (database === undefined) throw new Error(`${kind} has no database`);
  const db = new NodeSqlite.DatabaseSync(NodePath.join(stateDir(kind), database));
  const insert = db.prepare(
    `INSERT INTO projection_projects
       (project_id, title, workspace_root, default_model_selection_json, default_thread_env_mode,
        auto_pull, scripts_json, created_at, updated_at, deleted_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
  );
  const at = "2026-01-01T00:00:00.000Z";
  for (const [id, selection, mode, pull, scripts, deleted] of projects) {
    const root = NodePath.join(run, "folders", id);
    NodeFS.mkdirSync(root, { recursive: true });
    insert.run(id, id, root, selection, mode, pull, scripts, at, at, deleted ? at : null);
  }
  db.close();
  const file = NodePath.join(stateDir(kind), "settings.json");
  const stored = () =>
    NodeFS.existsSync(file) ? JSON.parse(NodeFS.readFileSync(file, "utf8")) : {};
  NodeFS.writeFileSync(
    file,
    JSON.stringify({ ...stored(), projectSettingsFolded: false, ...legacy }),
  );

  const read = async (name: string, change?: Json) => {
    const server = await start(kind, 0);
    try {
      const socket = await connect(server);
      const reply = outcomeOf(await socket.call("server.getSettings", {}), (value) => value) as {
        success: Json;
      };
      steps.push([`${name}: wire`, pick(reply.success)]);
      steps.push([`${name}: file`, pick(stored())]);
      if (change) await socket.call("server.updateSettings", { patch: change });
      socket.close();
    } finally {
      await server.stop();
    }
  };
  // A person then clears a project's choices, which a restart must not undo.
  await read("first start", { projectSettingsOverrides: { model: null } });
  await read("second start");
  return steps;
}

const node = await scenario("node");
const rust = await scenario("rust");
let failed = 0;
for (let index = 0; index < Math.max(node.length, rust.length); index++) {
  const [name, expected] = node[index] ?? ["missing", null];
  const actual = rust[index]?.[1] ?? null;
  if (JSON.stringify(expected) === JSON.stringify(actual)) {
    console.log(
      args.includes("--show") ? `PASS ${name} ${JSON.stringify(actual)}` : `PASS ${name}`,
    );
  } else {
    failed++;
    console.log(
      `FAIL ${name}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
    );
  }
}
console.log(`\nSettings fold comparison: ${node.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
