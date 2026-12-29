// Makes a database as an older Ocean left it, with Node's own migrations.
//
//   node scripts/rust-compare/make-database.ts <new statev2.sqlite> <last migration>
// oxlint-disable effecttsgo/unsafe-effect-type-assertion -- Standalone CLI comparison harness.
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as NodeSqliteClient from "@ocean/shared/nodeSqliteClient";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import { runMigrations } from "../../apps/server/src/persistence/Migrations.ts";

const [filename, upTo] = process.argv.slice(2);
if (!filename || !upTo) throw new Error("Pass <database> <last migration>");

await Effect.runPromise(
  runMigrations({ toMigrationInclusive: Number(upTo) }).pipe(
    Effect.provide(Layer.provideMerge(NodeSqliteClient.layer({ filename }), NodeServices.layer)),
  ) as Effect.Effect<unknown>,
);
