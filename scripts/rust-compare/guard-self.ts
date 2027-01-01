// Importing this keeps a comparison that runs Node's code in its own process,
// and every program it starts, away from real agent programs and from CLIs
// that act with a person's sign-in.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import { guardEnvironment } from "./fake-agents.ts";

const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocean-guard-"));
Object.assign(process.env, guardEnvironment(root, process.env));
process.once("exit", () => NodeFS.rmSync(root, { recursive: true, force: true }));
