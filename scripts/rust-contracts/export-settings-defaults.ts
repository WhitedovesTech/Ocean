#!/usr/bin/env node
// Writes the default server settings as the Node server writes them, which the
// Rust server merges patches onto and leaves out of the file.
//
//   node scripts/rust-contracts/export-settings-defaults.ts
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone code generator.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as Schema from "effect/Schema";

import { DEFAULT_SERVER_SETTINGS, ServerSettings } from "../../packages/contracts/src/settings.ts";

// Without the idle compaction mode, which the file keeps even at its default.
NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/settings_defaults.json"),
  `${JSON.stringify(Schema.encodeSync(ServerSettings)(DEFAULT_SERVER_SETTINGS), null, 2)}\n`,
);
