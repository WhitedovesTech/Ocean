#!/usr/bin/env node
// Writes the schema a fresh Node server creates, with the rows its migrations
// leave, so the Rust server can start a new data folder the same way.
//
//   node scripts/rust-schema/export.ts --work-dir <new folder>
//
// Needs apps/server/dist/bin.mjs. Run it again whenever a migration is added.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Build-time exporter.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { openWorkspace } from "../rust-compare/socket-servers.ts";

const { start, run, args } = openWorkspace("schema");
const out = NodePath.resolve("rust", "ocean-server", "src", "schema.sql");

const server = await start("node", 4995, []);
await server.stop();
const db = new NodeSqlite.DatabaseSync(NodePath.join(run, "node", "userdata", "statev2.sqlite"));

interface Entry {
  readonly type: string;
  readonly name: string;
  readonly sql: string | null;
}
const entries = db
  .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL")
  .all() as unknown as Entry[];
const virtual = entries.filter((entry) => /^CREATE VIRTUAL TABLE/i.test(entry.sql!));
/** Tables a virtual table makes for itself, and SQLite's own. */
const internal = (name: string) =>
  name.startsWith("sqlite_") || virtual.some((entry) => name.startsWith(`${entry.name}_`));
const kinds = ["table", "index", "view", "trigger"];
const statements = entries
  .filter((entry) => !internal(entry.name))
  .toSorted((a, b) => kinds.indexOf(a.type) - kinds.indexOf(b.type))
  .map((entry) => `${entry.sql};`);

const literal = (value: unknown) =>
  value === null
    ? "NULL"
    : typeof value === "number" || typeof value === "bigint"
      ? String(value)
      : value instanceof Uint8Array
        ? `X'${Buffer.from(value).toString("hex")}'`
        : `'${String(value).replaceAll("'", "''")}'`;
const rows: string[] = [];
for (const entry of entries) {
  // Sign-ins made while starting are the server's own run, not schema.
  if (entry.type !== "table" || internal(entry.name) || entry.name.startsWith("auth_")) continue;
  if (virtual.some((table) => table.name === entry.name)) continue;
  for (const row of db.prepare(`SELECT * FROM "${entry.name}"`).all() as Record<
    string,
    unknown
  >[]) {
    const columns = Object.keys(row);
    rows.push(
      `INSERT INTO "${entry.name}" (${columns.map((c) => `"${c}"`).join(", ")}) VALUES (${columns
        .map((c) => literal(row[c]))
        .join(", ")});`,
    );
  }
}
db.close();
NodeFS.writeFileSync(out, `${[...statements, ...rows].join("\n")}\n`);
console.log(`${statements.length} statements, ${rows.length} rows -> ${out}`);
if (!args.includes("--keep")) {
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
}
