#!/usr/bin/env node
// Writes thread titles with Node's Codex and Claude text generators and with the
// Rust ones, both running the fake program, and compares what the program was
// given (arguments, folder, prompt, reply schema) and the title or error.
//
// Usage: node scripts/rust-compare/compare-titles.ts --probe <title_probe>
//        --fake <fake_provider>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/unsafe-effect-type-assertion -- Standalone CLI comparison harness.
import "./guard-self.ts";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import * as NodeServices from "@effect/platform-node/NodeServices";
import { ClaudeSettings, CodexSettings, ProviderInstanceId } from "@ocean/contracts";
import { formatThreadTitleContext } from "../../packages/provider-core/src/server/threadTitleContext.ts";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Schema from "effect/Schema";

import * as ServerConfig from "../../apps/server/src/config.ts";
import { makeClaudeTextGeneration } from "../../apps/server/src/textGeneration/ClaudeTextGeneration.ts";
import { makeCodexTextGeneration } from "../../apps/server/src/textGeneration/CodexTextGeneration.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
};
const probe = getFlag("--probe");
const fake = getFlag("--fake");
if (probe === undefined || fake === undefined) throw new Error("Missing --probe or --fake");

const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "rust-titles-"));
const project = NodePath.join(root, "project");
NodeFS.mkdirSync(project, { recursive: true });
const attachmentsDir = NodePath.join(root, "attachments");
NodeFS.mkdirSync(attachmentsDir, { recursive: true });
const image = {
  type: "image",
  id: "screenshot-1",
  name: "screen.png",
  mimeType: "image/png",
  sizeBytes: 3,
} as const;
NodeFS.writeFileSync(NodePath.join(attachmentsDir, "screenshot-1.png"), "png");
const notes = {
  type: "file",
  id: "notes-1",
  name: "notes.txt",
  mimeType: "text/plain",
  sizeBytes: 12,
} as const;

interface Case {
  readonly name: string;
  readonly driver: "codex" | "claudeAgent";
  readonly input: Record<string, unknown>;
  readonly reply?: string;
  readonly exit?: string;
  readonly launchArgs?: string;
  /** The installed Codex version, which decides the flags it is given. */
  readonly version?: string;
}

const codexModel = { instanceId: ProviderInstanceId.make("codex"), model: "gpt-6-luna" };
const claudeModel = {
  instanceId: ProviderInstanceId.make("claudeAgent"),
  model: "claude-haiku-4-5",
};
const reply = (title: string) => JSON.stringify({ title, needsRefinement: false });
const plain = { message: "Please fix the login page on phones", attachments: [] };
const long = `${"a".repeat(4_000)}${"😀".repeat(3_000)}${"z".repeat(4_000)}`;

const cases: ReadonlyArray<Case> = [
  { name: "codex plain", driver: "codex", input: { ...plain, modelSelection: codexModel } },
  {
    name: "codex everything",
    driver: "codex",
    input: {
      message: long,
      attachments: [image, notes],
      projectTitle: "  Harbor  ",
      instructions: "  Write titles in French.  ",
      modelSelection: {
        ...codexModel,
        options: [
          { id: "reasoningEffort", value: "high" },
          { id: "serviceTier", value: "fast" },
        ],
      },
    },
    launchArgs: "--profile work -cmodel=x --enable hooks --enable=web --oss --yolo --config a.b=1",
  },
  {
    name: "codex retitle of a fork",
    driver: "codex",
    input: {
      message: `[Earlier content truncated]\n\n${"b".repeat(9_000)}`,
      attachments: [],
      previousTitle: 'The "old" title',
      forkSource: { title: "Source thread", history: "USER:\nhello" },
      modelSelection: codexModel,
    },
    reply: reply("  'Quoted title'\nsecond line"),
  },
  {
    name: "codex long title",
    driver: "codex",
    input: { ...plain, modelSelection: codexModel },
    reply: reply(`${"word ".repeat(40)}end`),
  },
  {
    name: "codex wrapped title",
    driver: "codex",
    input: { ...plain, modelSelection: codexModel },
    reply: reply(JSON.stringify({ title: "Inside" })),
  },
  {
    name: "codex empty title",
    driver: "codex",
    input: { ...plain, modelSelection: codexModel },
    reply: reply("   "),
  },
  {
    name: "codex echoes the key",
    driver: "codex",
    input: { ...plain, modelSelection: codexModel },
    reply: reply("Title"),
  },
  {
    name: "codex failure",
    driver: "codex",
    input: { ...plain, modelSelection: codexModel },
    reply: "first line\nYou have hit your usage limit.",
    exit: "1",
  },
  ...["0.149.9", "0.150.0-alpha.1", "0.150.0"].map((version) => ({
    name: `codex ${version}`,
    driver: "codex" as const,
    input: { ...plain, modelSelection: codexModel },
    version,
  })),
  { name: "claude plain", driver: "claudeAgent", input: { ...plain, modelSelection: claudeModel } },
  {
    name: "claude with options",
    driver: "claudeAgent",
    input: {
      ...plain,
      projectTitle: "Harbor",
      modelSelection: {
        instanceId: claudeModel.instanceId,
        model: "opus",
        options: [{ id: "effort", value: "low" }],
      },
    },
    reply: reply("Phone login"),
  },
  {
    name: "claude failure",
    driver: "claudeAgent",
    input: { ...plain, modelSelection: claudeModel },
    reply: "Not logged in",
    exit: "1",
  },
];

const environmentFor = (testCase: Case, side: string): Record<string, string> => ({
  ...(Object.fromEntries(
    Object.entries(process.env).filter(([, value]) => value !== undefined),
  ) as Record<string, string>),
  HOME: root,
  USERPROFILE: root,
  CLAUDE_CONFIG_DIR: NodePath.join(root, "claude-home"),
  CODEX_HOME: NodePath.join(root, "codex-home"),
  OCEAN_FAKE_LOG: NodePath.join(root, `${testCase.name}.${side}.log`),
  OCEAN_FAKE_REPLY: testCase.reply ?? reply("Fix phone login"),
  OCEAN_FAKE_VERSION: testCase.version ?? "0.156.1",
  ...(testCase.exit === undefined ? {} : { OCEAN_FAKE_EXIT: testCase.exit }),
});

/** What the program was given, without the folders each side invents. */
function requests(testCase: Case, side: string, titleDirectory: string) {
  const path = NodePath.join(root, `${testCase.name}.${side}.log`);
  if (!NodeFS.existsSync(path)) return [];
  return NodeFS.readFileSync(path, "utf8")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => {
      const entry = JSON.parse(line) as { args: string[]; cwd: string; schema: string | null };
      const cleaned = entry.args.map((arg, index) =>
        ["--output-schema", "--output-last-message"].includes(entry.args[index - 1] ?? "")
          ? "<scratch>"
          : arg,
      );
      return {
        ...entry,
        args: cleaned,
        cwd:
          NodePath.resolve(entry.cwd) === NodePath.resolve(titleDirectory) ? "<titles>" : entry.cwd,
        schema: entry.schema === null ? null : JSON.parse(entry.schema),
        input: (entry as unknown as { input: string }).input,
      };
    });
}

const decodeCodexSettings = Schema.decodeSync(CodexSettings);
const decodeClaudeSettings = Schema.decodeSync(ClaudeSettings);

const node = await Effect.runPromise(
  Effect.gen(function* () {
    const config = yield* ServerConfig.ServerConfig;
    const titleDirectory = NodePath.join(config.providerStatusCacheDir, "claude-title");
    NodeFS.mkdirSync(config.attachmentsDir, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(config.attachmentsDir, "screenshot-1.png"), "png");
    const results: Array<Record<string, unknown>> = [];
    for (const testCase of cases) {
      const environment = environmentFor(testCase, "node");
      const generator =
        testCase.driver === "codex"
          ? yield* makeCodexTextGeneration(
              decodeCodexSettings({
                binaryPath: fake,
                ...(testCase.launchArgs === undefined ? {} : { launchArgs: testCase.launchArgs }),
              }),
              environment,
              // The running server reads this from the provider's probe.
              Effect.succeed({ models: [], version: testCase.version ?? "0.156.1" }),
            )
          : yield* makeClaudeTextGeneration(
              decodeClaudeSettings({ binaryPath: fake }),
              environment,
            );
      const result = yield* generator
        .generateThreadTitle({ cwd: project, ...testCase.input } as never)
        .pipe(
          Effect.map(({ title }) => ({ title }) as Record<string, unknown>),
          Effect.catch((error) => Effect.succeed({ error: error.detail })),
        );
      results.push(result);
    }
    return { results, titleDirectory };
  }).pipe(
    Effect.provide(
      Layer.provideMerge(
        ServerConfig.layerTest(project, { prefix: "rust-titles-" }),
        NodeServices.layer,
      ),
    ),
    Effect.scoped,
  ) as Effect.Effect<{ results: Array<Record<string, unknown>>; titleDirectory: string }>,
);

// Node formats the attachments' stored files from its own folder.
const rustTitles = NodePath.join(root, "rust-claude-title");
const conversations = [
  [
    { role: "user", text: "Add dark mode", attachments: [] },
    { role: "reasoning", text: "thinking" },
    { role: "assistant", text: "Done. ".repeat(600) },
    { role: "user", text: "now the toggle", attachments: [image] },
    { role: "user", text: "", attachments: [notes] },
    { role: "user", text: "/compact" },
    { role: "user", text: "server news", createdBy: "agent", creationSource: "server" },
  ],
  Array.from({ length: 30 }, (_, index) => ({
    role: index % 3 === 2 ? "assistant" : "user",
    text: `message ${index} ${"😀 detail ".repeat(index * 20)}`,
  })),
  [{ role: "user", text: "short" }],
];
const rustCases = [
  ...cases.map((testCase) => ({
    driver: testCase.driver,
    binaryPath: fake,
    launchArgs: testCase.launchArgs ?? "",
    attachmentsDir,
    environment: environmentFor(testCase, "rust"),
    request: { cwd: project, titleDirectory: rustTitles, ...testCase.input },
  })),
  ...conversations.map((messages) => ({ messages })),
];
const casesPath = NodePath.join(root, "cases.json");
NodeFS.writeFileSync(casesPath, JSON.stringify(rustCases));
const rust = JSON.parse(
  NodeChildProcess.execFileSync(probe, [casesPath], {
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  }),
) as Array<Record<string, unknown>>;

const stable = (value: unknown) =>
  JSON.stringify(value, (_, entry: unknown) =>
    entry !== null && typeof entry === "object" && !Array.isArray(entry)
      ? Object.fromEntries(Object.entries(entry).toSorted(([a], [b]) => a.localeCompare(b)))
      : entry,
  );
let exact = 0;
for (const [index, testCase] of cases.entries()) {
  const given = requests(testCase, "node", node.titleDirectory);
  // Image paths sit in each side's own attachment folder.
  const clean = (value: typeof given) =>
    stable(value).replace(/--image","[^"]*screenshot-1\.png/g, '--image","<image>');
  const rustGiven = requests(testCase, "rust", rustTitles);
  const problems: string[] = [];
  if (clean(given) !== clean(rustGiven)) {
    const [a, b] = [clean(given), clean(rustGiven)];
    let at = 0;
    while (at < a.length && a[at] === b[at]) at += 1;
    problems.push(
      `program input: node=${a.slice(Math.max(0, at - 80), at + 200)} rust=${b.slice(Math.max(0, at - 80), at + 200)}`,
    );
  }
  if (stable(node.results[index]) !== stable(rust[index])) {
    problems.push(`result: node=${stable(node.results[index])} rust=${stable(rust[index])}`);
  }
  if (problems.length === 0) exact += 1;
  console.log(
    `${problems.length === 0 ? "exact " : "DIFFER"} ${testCase.name} (${given.length} program runs)`,
  );
  for (const problem of problems) console.log(`    ${problem.slice(0, 700)}`);
}
for (const [index, messages] of conversations.entries()) {
  const expected = formatThreadTitleContext(messages as never);
  const actual = rust[cases.length + index];
  const same = stable(expected) === stable(actual);
  if (same) exact += 1;
  console.log(`${same ? "exact " : "DIFFER"} conversation ${index}`);
  if (!same) {
    const [a, b] = [stable(expected), stable(actual)];
    let at = 0;
    while (at < a.length && a[at] === b[at]) at += 1;
    console.log(`    node=${a.slice(Math.max(0, at - 80), at + 200)}`);
    console.log(`    rust=${b.slice(Math.max(0, at - 80), at + 200)}`);
  }
}
console.log(`${exact}/${cases.length + conversations.length} title cases exact`);
NodeFS.rmSync(root, { recursive: true, force: true });
process.exit(exact === cases.length + conversations.length ? 0 : 1);
