#!/usr/bin/env node
// Effects that settled long ago are removed from the outbox by a running
// server; failed, recent and unfinished ones stay. Same on both servers.
//
//   node scripts/rust-compare/compare-outbox-prune-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, run, start, sleep } = openWorkspace("outbox-prune");

const ago = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString();

const EFFECTS: ReadonlyArray<readonly [string, string, number | null, string, string]> = [
  ["old-succeeded", "succeeded", 8, "provider-turn.start", "{}"],
  ["old-cancelled", "cancelled", 30, "provider-turn.interrupt", "{}"],
  ["old-failed", "failed", 30, "provider-turn.start", "{}"],
  ["recent-succeeded", "succeeded", 6, "provider-turn.start", "{}"],
  // A run still continuing from the restart keeps the intent that began it.
  ["old-continued", "succeeded", 30, "provider-runtime.continue", '{"sourceRunId":"run:cut"}'],
  ["old-continue-done", "succeeded", 30, "provider-runtime.continue", '{"sourceRunId":"run:x"}'],
];

async function see(kind: Kind) {
  const database = NodePath.join(
    run,
    kind === "node" ? NodePath.join("node", "userdata") : "rust-state",
    "statev2.sqlite",
  );
  // The first start makes the database.
  await (await start(kind, 0)).stop();
  const seed = new NodeSqlite.DatabaseSync(database);
  const effect = seed.prepare(
    `INSERT INTO orchestration_v2_effect_outbox
       (effect_id, command_id, thread_id, effect_type, payload_json, status, available_at,
        created_at, updated_at, completed_at)
     VALUES (?, 'c', 't', ?, ?, ?, ?, ?, ?, ?)`,
  );
  for (const [id, status, days, type, payload] of EFFECTS) {
    const at = days === null ? null : ago(days);
    effect.run(id, type, payload, status, ago(40), ago(40), ago(40), at);
  }
  seed
    .prepare(
      `INSERT INTO orchestration_v2_projection_runs
         (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
       VALUES ('run:next', 't', 2, 'codex', 'queued', ?, ?)`,
    )
    .run(ago(30), '{"restartContinuationOfRunId":"run:cut"}');
  seed.close();
  const server = await start(kind, 0);
  await sleep(4_000);
  await server.stop();
  const read = new NodeSqlite.DatabaseSync(database, { readOnly: true });
  const left = read
    .prepare(
      "SELECT effect_id FROM orchestration_v2_effect_outbox WHERE command_id = 'c' ORDER BY 1",
    )
    .all()
    .map((row) => row["effect_id"]);
  read.close();
  return [["left in the outbox", left]] as Array<[string, unknown]>;
}

const node = await see("node");
const rust = await see("rust");
if (args.includes("--show")) console.log(JSON.stringify(node, null, 1));
process.exitCode = compareSteps("outbox prune", node, rust, args.includes("--show")) ? 1 : 0;
