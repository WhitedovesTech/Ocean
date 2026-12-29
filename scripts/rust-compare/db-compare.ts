// Compares every table of two orchestrator databases, row by row, in order.
// Object key order inside JSON columns is ignored.
import * as NodeSqlite from "node:sqlite";

export interface CompareOptions {
  /** Rewrites paths a harness invents. */
  readonly rename?: (text: string) => string;
  /** A rewrite that keeps state, made anew for each database. */
  readonly renameEach?: () => (text: string) => string;
  /** Blanks a measured field of one JSON object, leaving whether it is there. */
  readonly measured?: (object: Record<string, unknown>) => Record<string, unknown>;
  /** Tables left out. */
  readonly skip?: ReadonlySet<string>;
  /** Columns compared, for a table where only these are the orchestrator's. */
  readonly columns?: Readonly<Record<string, ReadonlyArray<string>>>;
}

function canonical(value: unknown, measured: CompareOptions["measured"]): unknown {
  if (Array.isArray(value)) return value.map((entry) => canonical(entry, measured));
  if (value !== null && typeof value === "object") {
    const object = value as Record<string, unknown>;
    return Object.fromEntries(
      Object.entries(measured?.(object) ?? object)
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .map(([key, entry]) => [key, canonical(entry, measured)]),
    );
  }
  return value;
}

function normalise(column: string, value: unknown, options: CompareOptions): unknown {
  if (value instanceof Uint8Array) return Buffer.from(value).toString("base64");
  if (typeof value === "bigint") return value.toString();
  if (typeof value !== "string") return value;
  const rename = (text: string) => options.rename?.(text) ?? text;
  if (column.endsWith("_json")) {
    try {
      // Ids are renamed in the canonical order, so that the numbers a rename
      // hands out do not depend on the key order, which is ignored.
      const ordered = JSON.stringify(canonical(JSON.parse(value), options.measured));
      return JSON.parse(rename(ordered));
    } catch {
      return rename(value);
    }
  }
  return rename(value);
}

function dump(dbPath: string, given: CompareOptions): Map<string, string[]> {
  const options = given.renameEach ? { ...given, rename: given.renameEach() } : given;
  const database = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    const tables = database
      .prepare(
        `SELECT name, sql FROM sqlite_master WHERE type = 'table'
         AND name NOT LIKE 'sqlite_%' ORDER BY name`,
      )
      .all() as Array<{ name: string; sql: string }>;
    const dumped = new Map<string, string[]>();
    for (const { name, sql } of tables) {
      // Full-text shadow tables are derived from the indexed rows.
      if (/_fts(_|$)/.test(name) || options.skip?.has(name)) continue;
      const order = /WITHOUT ROWID/i.test(sql) ? "1, 2" : "rowid";
      const columns = options.columns?.[name]?.join(", ") ?? "*";
      const query = database.prepare(`SELECT ${columns} FROM "${name}" ORDER BY ${order}`);
      // Full-text indexes hold 64-bit numbers.
      query.setReadBigInts(true);
      const rows = query.all() as Array<Record<string, unknown>>;
      dumped.set(
        name,
        rows.map((row) =>
          JSON.stringify(
            Object.fromEntries(
              Object.entries(row).map(([column, value]) => [
                column,
                normalise(column, value, options),
              ]),
            ),
          ),
        ),
      );
    }
    return dumped;
  } finally {
    database.close();
  }
}

function difference(path: string, node: unknown, rust: unknown): string | null {
  if (Object.is(node, rust)) return null;
  if (
    node === null ||
    rust === null ||
    typeof node !== "object" ||
    typeof rust !== "object" ||
    Array.isArray(node) !== Array.isArray(rust)
  ) {
    return `${path}: node=${JSON.stringify(node)} rust=${JSON.stringify(rust)}`;
  }
  const left = node as Record<string, unknown>;
  const right = rust as Record<string, unknown>;
  for (const key of new Set([...Object.keys(left), ...Object.keys(right)])) {
    if (!(key in left)) return `${path}.${key}: only rust=${JSON.stringify(right[key])}`;
    if (!(key in right)) return `${path}.${key}: only node=${JSON.stringify(left[key])}`;
    const found = difference(`${path}.${key}`, left[key], right[key]);
    if (found !== null) return found;
  }
  return null;
}

export function compareDatabases(nodeDb: string, rustDb: string, options: CompareOptions = {}) {
  const nodeTables = dump(nodeDb, options);
  const rustTables = dump(rustDb, options);
  const problems: string[] = [];
  let rows = 0;
  for (const [table, nodeRows] of nodeTables) {
    const rustRows = rustTables.get(table) ?? [];
    rows += nodeRows.length;
    const length = Math.max(nodeRows.length, rustRows.length);
    for (let i = 0; i < length; i++) {
      if (nodeRows[i] === rustRows[i]) continue;
      const found =
        nodeRows[i] === undefined || rustRows[i] === undefined
          ? `node=${nodeRows[i]?.slice(0, 400)} rust=${rustRows[i]?.slice(0, 400)}`
          : difference("", JSON.parse(nodeRows[i]!), JSON.parse(rustRows[i]!));
      problems.push(
        `${table} row ${i} (node ${nodeRows.length}, rust ${rustRows.length}): ${found}`,
      );
      break;
    }
  }
  return { problems, rows, events: nodeTables.get("orchestration_events")?.length ?? 0 };
}
