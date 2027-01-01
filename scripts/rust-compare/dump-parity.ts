#!/usr/bin/env node
// Writes Node's ACP, Antigravity and OpenCode adapter events for the exact
// comparisons, from a test home of its own.
//
//   node scripts/rust-compare/dump-parity.ts --out <folder> [--suite acp|antigravity|opencode|all]
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();
await import("../../apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts");
