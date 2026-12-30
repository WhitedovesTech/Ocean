#!/usr/bin/env node
// Writes the commands and default bindings the Rust server knows, taken from
// the ones the Node server uses.
//
//   node scripts/rust-contracts/export-keybindings.ts
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone code generator.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { STATIC_KEYBINDING_COMMANDS } from "../../packages/contracts/src/keybindings.ts";
import {
  DEFAULT_KEYBINDINGS,
  KEYBINDINGS_DEFAULTS_DIGEST,
} from "../../packages/shared/src/keybindings.ts";

NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/keybindings.json"),
  `${JSON.stringify(
    {
      digest: KEYBINDINGS_DEFAULTS_DIGEST,
      commands: STATIC_KEYBINDING_COMMANDS,
      defaults: DEFAULT_KEYBINDINGS,
    },
    null,
    2,
  )}\n`,
);
