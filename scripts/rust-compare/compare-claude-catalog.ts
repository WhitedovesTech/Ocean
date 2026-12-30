#!/usr/bin/env node
// Compiles every Claude model name with every option combination in Node and in
// Rust's catalog (`provider_probe catalog`), and prompts with the Ultrathink
// prefix, and prints the differences.
//
//   node scripts/rust-compare/compare-claude-catalog.ts --probe <provider_probe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeUtil from "node:util";

import { ProviderInstanceId, type ModelSelection } from "@ocean/contracts";
import { applyClaudePromptEffortPrefix } from "@ocean/shared/model";

import { compileClaudeModelSelection } from "../../apps/server/src/claudeModelOptions.ts";
import {
  BUNDLED_CLAUDE_MODEL_CATALOG,
  resolveClaudeCatalogContextWindowTokens,
  scopeClaudeModelCatalog,
  withClaudeCodeModelRoutes,
} from "../../apps/server/src/provider/ClaudeModelCatalog.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const probe = process.argv[process.argv.indexOf("--probe") + 1];
if (!probe) throw new Error("--probe <provider_probe> is required");

const effortChoices = (ids: ReadonlyArray<string>) => ({
  id: "effort",
  label: "Reasoning",
  type: "select" as const,
  options: ids.map((id) => ({ id, label: id })),
});
const setups = [
  { name: "plain", customModels: [], reportedModels: [] },
  {
    name: "custom",
    customModels: [
      "no-capabilities",
      { slug: "opus", capabilities: { optionDescriptors: [effortChoices(["low", "ultracode"])] } },
      {
        slug: "mine",
        name: "Mine",
        capabilities: {
          optionDescriptors: [{ id: "thinking", label: "T", type: "boolean" as const }],
        },
      },
    ],
    reportedModels: [],
  },
  {
    name: "routed",
    customModels: [],
    reportedModels: [
      { value: "default", resolvedModel: "claude-opus-5-6" },
      { value: "opus", resolvedModel: "us.anthropic.claude-opus-5-6-v1:0" },
      { value: "claude-sonnet-4-6@20260101[1m]" },
    ],
  },
];

const names = [
  ...BUNDLED_CLAUDE_MODEL_CATALOG.models.flatMap((entry) => [
    entry.model.slug,
    ...(entry.model.aliases ?? []),
  ]),
  "mine",
  "no-capabilities",
  "unknown-model",
  "SONNET",
];
const efforts = [
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultracode",
  "ultrathink",
  "bogus",
  " high ",
];
const optionSets: Array<Array<{ id: string; value: string | boolean }>> = [
  [],
  ...efforts.map((value) => [{ id: "effort", value }]),
  ...[true, false].flatMap((value) => [
    [{ id: "fastMode", value }],
    [{ id: "thinking", value }],
    [{ id: "ultracode", value }],
    [
      { id: "effort", value: "ultracode" },
      { id: "ultracode", value },
    ],
  ]),
  ...["200k", "1m", "nope"].map((value) => [{ id: "contextWindow", value }]),
];
const prompts = [
  "hello",
  "  hello  ",
  "\n\n  indented\n    more\n",
  "/compact",
  "  /compact now\nand this",
  "/not/a/command\ntext",
  "Ultrathink: already",
  "   ",
];

const selections: Array<ModelSelection> = names.flatMap((model) =>
  optionSets.map((options) => ({
    instanceId: ProviderInstanceId.make("claudeAgent"),
    model,
    options,
  })),
);

let differences = 0;
const directory = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "claude-catalog-"));
for (const setup of setups) {
  const catalog = withClaudeCodeModelRoutes(
    scopeClaudeModelCatalog(BUNDLED_CLAUDE_MODEL_CATALOG, setup.customModels),
    setup.reportedModels,
  );
  const node = {
    compiled: selections.map((selection) => {
      const compiled = compileClaudeModelSelection(selection, catalog);
      return {
        apiModelId: compiled.apiModelId,
        effort: compiled.effort ?? null,
        promptEffort: compiled.promptEffort ?? null,
        settings: { ...compiled.settings },
        pinnedAlias: compiled.pinnedAlias ?? null,
        contextWindow: resolveClaudeCatalogContextWindowTokens(catalog, selection) ?? null,
      };
    }),
    prompts: prompts.map((prompt) => applyClaudePromptEffortPrefix(prompt, "ultrathink")),
  };
  const file = NodePath.join(directory, `${setup.name}.json`);
  NodeFS.writeFileSync(file, JSON.stringify({ ...setup, selections, prompts }));
  const rust = JSON.parse(
    NodeChildProcess.execFileSync(probe, ["catalog", file], {
      encoding: "utf8",
      maxBuffer: 64 * 1024 * 1024,
    }),
  ) as typeof node;
  let found = 0;
  const report = (what: unknown, ours: unknown, theirs: unknown) => {
    if (NodeUtil.isDeepStrictEqual(ours, theirs)) return;
    found++;
    if (found <= 5) console.log("DIFF", setup.name, JSON.stringify({ what, ours, theirs }));
  };
  selections.forEach((selection, index) =>
    report(selection, rust.compiled[index], node.compiled[index]),
  );
  prompts.forEach((prompt, index) => report(prompt, rust.prompts[index], node.prompts[index]));
  console.log(`${setup.name}: ${selections.length + prompts.length} cases, ${found} differ`);
  differences += found;
}
NodeFS.rmSync(directory, { recursive: true, force: true });
process.exit(differences === 0 ? 0 : 1);
