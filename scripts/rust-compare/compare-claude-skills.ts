#!/usr/bin/env node
// Builds a made-up Claude home with every kind of skill, has Node and Rust
// (`provider_probe skills`) find them and plan a dispatch for each prompt, and
// prints the differences.
//
//   node scripts/rust-compare/compare-claude-skills.ts --probe <provider_probe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeUtil from "node:util";

import * as NodeServices from "@effect/platform-node/NodeServices";
import * as HostProcess from "@ocean/shared/HostProcess";
import * as Effect from "effect/Effect";

import {
  hasClaudeSkillMention,
  planClaudeSkillDispatch,
} from "../../apps/server/src/provider/Drivers/ClaudeSkillDispatch.ts";
import { discoverClaudeSkills } from "../../apps/server/src/provider/Drivers/ClaudeSkills.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const probe = process.argv[process.argv.indexOf("--probe") + 1];
if (!probe) throw new Error("--probe <provider_probe> is required");

const root = NodeFS.realpathSync(
  NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "claude-skills-")),
);
const home = NodePath.join(root, "home");
const repository = NodePath.join(root, "repo");
const cwd = NodePath.join(repository, "app");
const config = NodePath.join(home, ".claude");
const programData = NodePath.join(root, "ProgramData");
const programFiles = NodePath.join(root, "ProgramFiles");
const inline = NodePath.join(root, "inline");
const added = NodePath.join(root, "added");
const market = NodePath.join(root, "market");
const org = "11111111-2222-3333-4444-555555555555";
const account = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
const bucket = `${org}_${account.toLowerCase()}`;

const write = (path: string, contents: string | object) => {
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, typeof contents === "string" ? contents : JSON.stringify(contents));
};
const skill = (directory: string, frontmatter?: string) =>
  write(
    NodePath.join(directory, "SKILL.md"),
    frontmatter === undefined ? "Body only.\n" : `---\n${frontmatter}\n---\nBody.\n`,
  );
const user = (name: string, frontmatter?: string) =>
  skill(NodePath.join(config, "skills", name), frontmatter);

NodeFS.mkdirSync(NodePath.join(repository, ".git"), { recursive: true });
user("plain", "name: plain\ndescription: A plain skill");
user("quoted", 'description: "Quoted: with a colon"');
user("block", "description: |\n  first line\n  second line");
user("colons", "description: does this: and that # comment");
user("special", "description: [maybe] a {thing} & more: yes\nargument-hint: [file]");
user("manual", "disable-model-invocation: yes");
user("hidden", "user-invocable: off");
user("numbers", "disable-model-invocation: 1\nuser-invocable: 0");
user("broken", "description: 'unterminated\n  : :");
user("empty", "");
user("bare");
user("crlf", "description: windows\r");
write(NodePath.join(config, "skills", "bom", "SKILL.md"), "\ufeff---\ndescription: bom\n---\n");
user("anthropic-skills", "description: reserved");
user("claims", "name: anthropic-skills:x");
user("shared", "description: from the user");
user("off-one", "description: switched off");
user("only-user", "description: user only");
skill(NodePath.join(cwd, ".claude", "skills", "shared"), "description: from the project");
skill(NodePath.join(cwd, ".claude", "skills", "local"), "description: project");
skill(NodePath.join(added, ".claude", "skills", "extra"), "description: added");
skill(
  NodePath.join(programFiles, "ClaudeCode", ".claude", "skills", "org"),
  "description: managed",
);
write(
  NodePath.join(config, "settings.json"),
  `{
  // comments and trailing commas are read
  "skillOverrides": { "off-one": "off", "only-user": "user-invocable-only", "plain": "name-only", },
  "enabledPlugins": {
    "one@market": true,
    "two@market": true,
    "three@market": false,
    "rooted@local": true,
    "proj@market": true,
    "gone@market": true,
    "switched@inline": false,
  },
}`,
);
write(NodePath.join(cwd, ".claude", "settings.local.json"), {
  skillOverrides: { plain: "off", block: "sometimes" },
});
write(NodePath.join(programData, "ClaudeCode", "managed-settings.json"), {
  enabledPlugins: { "locked@market": false },
});

const install = (name: string) => NodePath.join(config, "plugins", "cache", name);
const manifest = (directory: string, value: object) =>
  write(NodePath.join(directory, ".claude-plugin", "plugin.json"), value);
manifest(install("one"), { name: "one", skills: ["./extra"] });
skill(NodePath.join(install("one"), "skills", "a"), "description: default folder");
skill(NodePath.join(install("one"), "extra", "b"), "name: ignored\ndescription: declared");
skill(NodePath.join(install("one"), "skills", "odd name"), "description: not a mention");
skill(install("two"), "name: two:solo\ndescription: a lone skill");
manifest(install("three"), { name: "three" });
skill(NodePath.join(install("three"), "skills", "c"), "description: disabled");
skill(NodePath.join(install("proj"), "skills", "p"), "description: project plugin");
skill(NodePath.join(market, "skills", "listed", "d"), "description: listed by the marketplace");
skill(NodePath.join(market, "skills", "unlisted"), "description: not listed");
write(NodePath.join(market, ".claude-plugin", "marketplace.json"), {
  plugins: [{ name: "rooted", source: "./", skills: ["./skills/listed"] }],
});
write(NodePath.join(config, "plugins", "known_marketplaces.json"), {
  local: { installLocation: market, source: { source: "directory" } },
  market: { installLocation: NodePath.join(root, "nowhere") },
});
write(NodePath.join(config, "plugins", "installed_plugins.json"), {
  plugins: {
    "one@market": [{ scope: "user", installPath: install("one") }],
    "two@market": [
      { scope: "user", installPath: install("missing") },
      { scope: "user", installPath: install("two") },
    ],
    "three@market": [{ scope: "user", installPath: install("three") }],
    "rooted@local": [{ scope: "user", installPath: install("stale") }],
    "proj@market": [
      { scope: "project", projectPath: NodePath.join(root, "other"), installPath: install("one") },
      { scope: "project", projectPath: repository, installPath: install("proj") },
    ],
    "gone@market": [{ scope: "user", installPath: install("gone") }],
  },
});

manifest(NodePath.join(inline, "first"), { name: "inline-one" });
skill(NodePath.join(inline, "first", "skills", "e"), "description: inline");
manifest(NodePath.join(inline, "second"), { name: "switched" });
skill(NodePath.join(inline, "second", "skills", "f"), "description: switched off");
manifest(NodePath.join(inline, "third"), { name: "locked" });
skill(NodePath.join(inline, "third", "skills", "g"), "description: locked by the organization");
manifest(NodePath.join(root, "flag"), { name: "flagged" });
skill(NodePath.join(root, "flag", "skills", "h"), "description: from the flag");

write(NodePath.join(home, ".claude.json"), {
  oauthAccount: { organizationUuid: org, accountUuid: account },
});
write(NodePath.join(config, "skills", "synced", `.bucket-${bucket}`), "");
skill(NodePath.join(config, "skills", "synced", bucket, "Cloud Skill"), "description: spaced");
skill(NodePath.join(config, "skills", "synced", bucket, "cloud"), "description: synced");
const synced = NodePath.join(config, "plugins", "synced");
write(NodePath.join(synced, `.bucket-${bucket}`), "");
write(NodePath.join(synced, bucket, "manifest.json"), {
  plugins: [
    { pluginId: "1", name: "web:tool.", generation: 2 },
    { pluginId: "2", name: "one" },
  ],
});
skill(NodePath.join(synced, bucket, "web_tool~g2", "skills", "i"), "description: synced plugin");

const environment = {
  ProgramData: programData,
  ProgramFiles: programFiles,
  CLAUDE_CODE_PLUGIN_DIRS: inline,
};
const launchArgs = `--plugin-dir "${NodePath.join(root, "flag")}" --add-dir "${added}" --verbose`;
const prompts = [
  "$plain",
  "$plain do the thing",
  "please $plain.",
  "**$quoted** now",
  "$shared and then $manual with\nmore",
  "$manual then $plain",
  "$manual $manual again",
  "first $only-user, then $plain!",
  "$one:a go",
  "$one:b,c",
  "$anthropic-skills:cloud x",
  "costs $20k and $50-100k, $1e6",
  "$off-one",
  "$hidden",
  "$unknown $plain",
  "$plain:",
  "a$plain",
  "（$plain）",
  "use $plain。",
  "€plain and £colons",
  "$plain)…",
  "$plain-",
  "nothing here",
];

let found = 0;
const report = (what: string, rust: unknown, node: unknown) => {
  if (NodeUtil.isDeepStrictEqual(rust, node)) return;
  found++;
  if (found <= 12) console.log("DIFF", what, JSON.stringify({ rust, node }));
};
const cases = [
  { name: "full", homePath: "", launchArgs, cwd, environment },
  { name: "no-folder", homePath: "", launchArgs: "", cwd: undefined, environment },
  {
    name: "injected-token",
    homePath: "",
    launchArgs: "",
    cwd,
    environment: {
      ...environment,
      CLAUDE_CODE_OAUTH_TOKEN: "t",
      CLAUDE_CODE_ORGANIZATION_UUID: org,
    },
  },
];
for (const entry of cases) {
  const node = await Effect.runPromise(
    discoverClaudeSkills(
      { homePath: entry.homePath, launchArgs: entry.launchArgs },
      entry.cwd,
      entry.environment,
    ).pipe(
      Effect.provideService(HostProcess.HomeDirectory, home),
      Effect.provide(NodeServices.layer),
    ),
  );
  const invocable = new Map(
    node
      .filter((item) => item.enabled && item.userInvocable !== false)
      .map((item) => [item.name, item]),
  );
  const file = NodePath.join(root, `${entry.name}.json`);
  write(file, { ...entry, home, prompts });
  const rust = JSON.parse(
    NodeChildProcess.execFileSync(probe, ["skills", file], { encoding: "utf8" }),
  ) as { skills: Array<{ name: string }>; plans: unknown[] };
  const before = found;
  report(
    `${entry.name}: names`,
    rust.skills.map((item) => item.name),
    node.map((item) => item.name),
  );
  for (const item of node) {
    report(
      `${entry.name}: ${item.name}`,
      rust.skills.find((other) => other.name === item.name),
      { ...item },
    );
  }
  prompts.forEach((prompt, index) =>
    report(`${entry.name}: ${JSON.stringify(prompt)}`, rust.plans[index], {
      mention: hasClaudeSkillMention(prompt),
      plan: JSON.parse(JSON.stringify(planClaudeSkillDispatch(prompt, invocable) ?? null)),
    }),
  );
  console.log(
    `${entry.name}: ${node.length} skills and ${prompts.length} prompts, ${found - before} differ`,
  );
}
NodeFS.rmSync(root, { recursive: true, force: true });
process.exit(found === 0 ? 0 : 1);
