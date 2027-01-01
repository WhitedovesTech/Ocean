#!/usr/bin/env node
// Writing a review guide over the socket: who is refused, what a run shows while
// it works, what the model is run with and asked (Codex and Claude, each a
// stand-in that records it), the guide made of its answer, and what is left in
// the repository afterwards. Each server has its own checkout of one GitHub
// stand-in, so both have to fetch the change.
//
//   node scripts/rust-compare/compare-review-guide-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/global-console, effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("review-guide");
const { run, git, repository, seed, scenario, finish, ghRules, apis, stateDir, normalise } =
  workspace;
const slashed = (path: string) => path.replaceAll("\\", "/");

for (const role of ["AUTHOR", "COMMITTER"]) {
  process.env[`GIT_${role}_DATE`] = "1700000100 +0000";
}

// The change: two layers on `main`, pushed to a repository both sides fetch from.
const source = repository("source");
const write = (file: string, lines: ReadonlyArray<string>) => {
  NodeFS.mkdirSync(NodePath.dirname(NodePath.join(source, file)), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(source, file), `${lines.join("\n")}\n`);
};
const commit = (message: string) => {
  git(source, "add", "-A");
  git(source, "commit", "-m", message);
};
const numbered = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, index) => `line ${from + index}`);
write("src/app.ts", numbered(1, 60));
write("src/old.ts", numbered(1, 8));
commit("base");
git(source, "checkout", "-b", "layer-11");
write("src/lower.ts", numbered(1, 5));
commit("lower");
git(source, "checkout", "-b", "layer-12");
write("src/app.ts", [...numbered(1, 9), ...numbered(100, 140), ...numbered(10, 60)]);
write("src/new file.ts", numbered(1, 6));
write("docs/notes.md", ["-- a rule", "++ a mark"]);
NodeFS.rmSync(NodePath.join(source, "src/old.ts"));
commit("upper");
const stack = [
  git(source, "rev-parse", "layer-11").trim(),
  git(source, "rev-parse", "layer-12").trim(),
] as const;
git(source, "checkout", "main");
const bare = NodePath.join(run, "widgets.git");
git(run, "clone", "--quiet", "--bare", source, bare);

/** The project's checkout, holding only `main`, afresh for each side. */
const project = NodePath.join(run, "repos", "widgets");
function checkout() {
  NodeFS.rmSync(project, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  git(run, "clone", "--quiet", "--no-local", "--single-branch", "--no-tags", bare, project);
  git(project, "remote", "set-url", "origin", "https://github.com/acme/widgets.git");
  git(project, "config", "hook.probe.command", "true");
  git(project, "config", "hook.probe.event", "post-checkout");
}
checkout();
const gitConfig = NodePath.join(run, "gitconfig-fetch");
NodeFS.writeFileSync(
  gitConfig,
  `[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[url "${NodeURL.pathToFileURL(bare).href}"]\n\tinsteadOf = https://github.com/acme/widgets.git\n`,
);

/** What the model answers: the good parts and everything a guide drops. */
const GUIDE = {
  stops: [
    {
      title: " The new block ",
      summary: "Adds a block.",
      attention: { kind: "contract", note: "A promise." },
      extra: "dropped",
      excerpts: [
        { path: "src/app.ts", side: "new", start: 12, end: 20, caption: "" },
        { path: "src/app.ts", side: "new", start: 21, end: 60, caption: "the rest" },
        { path: "src/app.ts", side: "new", start: 80, end: 90, caption: "outside" },
        { path: "src/nothing.ts", side: "new", start: 1, end: 2, caption: "not changed" },
      ],
      files: [
        { path: "src/app.ts", note: "already shown" },
        { path: "docs/notes.md", note: "" },
        { path: "docs/notes.md", note: "a later note" },
        { path: "src/nothing.ts", note: "not changed" },
      ],
      notes: [
        { path: "src/app.ts", line: 15, title: "Inside", body: "b" },
        { path: "src/app.ts", line: 75, title: "Outside", body: "b" },
        { path: "src/app.ts", line: 15, title: "  ", body: "no title" },
      ],
      questions: ["Why?", "   "],
    },
    {
      title: "The old file goes",
      summary: "Removed.",
      attention: { kind: "risk", note: "   " },
      excerpts: [{ path: "src/old.ts", side: "old", start: 6, end: 2, caption: "gone" }],
      files: [],
      notes: [],
      questions: [],
    },
    {
      title: "  ",
      summary: "A stop with no title is dropped.",
      attention: null,
      excerpts: [],
      files: [],
      notes: [],
      questions: [],
    },
  ],
};

// The stand-in agents. Each records what it was run with, waits while `<state>.hold`
// exists, and answers what `<state>.reply` holds.
const shared = `import * as fs from "node:fs";
import * as path from "node:path";
import * as child from "node:child_process";
const args = process.argv.slice(2);
const state = process.env.FAKE_TEXT;
const read = async () => { let text = ""; for await (const chunk of process.stdin) text += chunk; return text; };
const after = (flag) => args[args.indexOf(flag) + 1];
const seen = (more) => {
  const listed = child.execFileSync("git", ["ls-files"], { encoding: "utf8" }).split("\\n").filter(Boolean);
  const head = child.execFileSync("git", ["rev-parse", "HEAD"], { encoding: "utf8" }).trim();
  // The change written out for the writer, as the prompt names it.
  const folder = /- (.*)\\/stat\\.txt:/.exec(more.prompt)?.[1];
  const change = folder
    ? fs.readdirSync(folder).sort().map((name) => [name, fs.readFileSync(path.join(folder, name), "utf8")])
    : [];
  fs.appendFileSync(state + ".log", JSON.stringify({ cwd: process.cwd(), head, listed, change, args, ...more }) + "\\n");
};
const hold = async () => { while (fs.existsSync(state + ".hold")) await new Promise((r) => setTimeout(r, 100)); };
const reply = () => fs.readFileSync(state + ".reply", "utf8");
`;
function program(name: string, body: string): string {
  const script = NodePath.join(run, `${name}.mjs`);
  NodeFS.writeFileSync(script, shared + body);
  const command = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(command, `@echo off\r\nnode "${script}" %*\r\n`);
  return command;
}
const fakeCodex = NodeURL.pathToFileURL(NodePath.join(import.meta.dirname, "fake-codex.mjs")).href;
const codex = program(
  "codex",
  `if (args.includes("mcp")) {
  process.stdout.write("[]");
} else if (args.includes("exec")) {
  const prompt = await read();
  seen({ prompt, schema: fs.readFileSync(after("--output-schema"), "utf8") });
  await hold();
  fs.writeFileSync(after("--output-last-message"), reply());
} else {
  await import(${JSON.stringify(fakeCodex)});
}
`,
);
const claude = program(
  "claude",
  `if (args.includes("--version")) {
  process.stdout.write("2.1.280 (Claude Code)\\n");
} else if (args[0] === "auth") {
  process.stdout.write(JSON.stringify({ loggedIn: true, authMethod: "claude.ai" }));
} else if (args.includes("--json-schema")) {
  const prompt = await read();
  seen({ prompt, settings: JSON.parse(fs.readFileSync(after("--settings"), "utf8")) });
  await hold();
  process.stdout.write(JSON.stringify({ type: "result", structured_output: JSON.parse(reply()) }));
} else {
  process.exit(1);
}
`,
);

const claudeHome = NodePath.join(run, "claude-home");
NodeFS.mkdirSync(claudeHome, { recursive: true });
NodeFS.writeFileSync(
  NodePath.join(claudeHome, "settings.json"),
  JSON.stringify({
    env: { FROM_USER: "1", BOTH: "user" },
    permissions: { allow: ["Bash(*)"], deny: ["Read(.env)"], defaultMode: "bypassPermissions" },
    apiKeyHelper: "helper",
  }),
);
const launchSettings = NodePath.join(run, "launch-settings.json");
NodeFS.writeFileSync(
  launchSettings,
  JSON.stringify({
    env: { BOTH: "launch" },
    permissions: {
      allow: ["Write"],
      deny: ["Read(.env)", "WebFetch"],
      additionalDirectories: ["/"],
    },
  }),
);

const scratch = (kind: Kind) => NodePath.join(run, `scratch-${kind}`);
const settings = (kind: Kind) => ({
  providers: {
    codex: { binaryPath: codex },
    claudeAgent: { binaryPath: claude, launchArgs: `--settings ${slashed(launchSettings)}` },
  },
  worktreesDirectory: scratch(kind),
});

await seed([["widgets", project]]);
ghRules([
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
]);
// The Rust server makes its state folder itself and refuses one made for it.
await (await workspace.start("rust", 0)).stop();
// Its first start made an empty database, and `--db` only fills a missing one.
for (const file of NodeFS.readdirSync(stateDir("rust"))) {
  if (file.startsWith("statev2.sqlite")) NodeFS.rmSync(NodePath.join(stateDir("rust"), file));
}
for (const kind of ["node", "rust"] as const) {
  NodeFS.mkdirSync(stateDir(kind), { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(stateDir(kind), "settings.json"),
    JSON.stringify(settings(kind)),
  );
}

const sorted = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value as Json)
      .toSorted(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([key, item]) => [key, sorted(item)]),
  );
};

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 12 };

async function side(kind: Kind) {
  checkout();
  const world = createWorld({ stack, reviewed: true });
  const fake = createFakeGitHub({
    root: world.root,
    viewer: world.viewer,
    rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
  });
  apis[kind] = fake.api;
  const state = NodePath.join(run, `text-${kind}`);
  /** Takes the random parts out of what a stand-in was run with. */
  const tidy = (text: string) =>
    text
      .replaceAll(/review-guide-[\w-]+?(?=[\\/]+(?:checkout|change))/g, "review-guide-<run>")
      .replaceAll(slashed(scratch(kind)), "<scratch>")
      .replaceAll(scratch(kind), "<scratch>");
  const asked = () => {
    const file = `${state}.log`;
    if (!NodeFS.existsSync(file)) return [];
    const lines = NodeFS.readFileSync(file, "utf8").trim().split("\n");
    NodeFS.rmSync(file);
    return lines.map((line) => {
      const entry = JSON.parse(line) as Json & { args: string[] };
      const valued = new Set(["--output-schema", "--output-last-message"]);
      const args = entry.args.map((arg, at) =>
        valued.has(entry.args[at - 1] ?? "") ||
        (entry.args[at - 1] === "--settings" && "settings" in entry)
          ? "<file>"
          : tidy(arg),
      );
      return sorted({
        ...entry,
        args,
        cwd: tidy(String(entry.cwd)),
        prompt: tidy(String(entry.prompt)),
      });
    });
  };
  const left = () => ({
    worktrees: git(project, "worktree", "list", "--porcelain")
      .split("\n")
      .filter((line) => line.startsWith("worktree ")).length,
    refs: git(project, "for-each-ref", "--format=%(refname)", "refs/ocean").trim(),
    scratch: NodeFS.existsSync(scratch(kind)) ? NodeFS.readdirSync(scratch(kind)) : [],
  });

  return scenario(
    kind,
    async ({ socket, record, call }) => {
      const result = async (tag: string, payload: Json) =>
        normalise(workspace.outcomeOf(await socket.call(tag, payload), normalise)) as {
          success?: Json & { run?: Json | null; guide?: Json | null };
        };
      /** The times a run and a guide carry are each side's own. */
      const still = (value: unknown): unknown => {
        if (value === null || typeof value !== "object") return value;
        if (Array.isArray(value)) return value.map(still);
        return Object.fromEntries(
          Object.entries(value as Json).map(([key, item]) => [
            key,
            ["startedAt", "failedAt", "generatedAt"].includes(key) ? typeof item : still(item),
          ]),
        );
      };
      const show = async (label: string, tag: string, payload: Json) =>
        record(label, sorted(still(await result(tag, payload))));
      const settle = async (label: string, payload: Json = ref) => {
        for (let tries = 0; ; tries++) {
          const found = await result("pullRequests.reviewGuide", payload);
          if ((found.success?.run as { _tag?: string } | null | undefined)?._tag !== "Running") {
            record(label, sorted(still(found)));
            return;
          }
          if (tries > 300) throw new Error(`${label}: the run never ended`);
          await workspace.sleep(200);
        }
      };

      await call("off", "pullRequests.generateReviewGuide", ref);
      await socket.call("server.updateSettings", {
        patch: {
          reviewGuidesEnabled: true,
          reviewGuideModelSelection: { instanceId: "codex", model: "gpt-6-luna" },
          reviewGuideInstructions: "  Keep it short.  ",
        },
      });
      await call("another repository", "pullRequests.generateReviewGuide", {
        ...ref,
        repository: "acme/gadgets",
      });
      await call("no such project", "pullRequests.generateReviewGuide", {
        ...ref,
        projectId: "nothing",
      });
      await show("before", "pullRequests.reviewGuide", ref);

      NodeFS.writeFileSync(`${state}.reply`, JSON.stringify(GUIDE));
      NodeFS.writeFileSync(`${state}.hold`, "");
      await show("start", "pullRequests.generateReviewGuide", ref);
      await show("asked again", "pullRequests.generateReviewGuide", ref);
      await show("while it runs", "pullRequests.reviewGuide", ref);
      NodeFS.rmSync(`${state}.hold`);
      await settle("written by codex");
      const codexRuns = asked() as Array<{ args: string[] }>;
      record("codex was run with", codexRuns);
      // Untrusted text and readable files: no way out that a config could open.
      for (const needed of ['web_search="disabled"', "notify=[]", "read-only"]) {
        if (!codexRuns[0]?.args.includes(needed)) {
          console.log(`FAIL ${kind}: codex was run without ${needed}`);
          process.exitCode = 1;
        }
      }
      record("left behind", left());

      NodeFS.writeFileSync(`${state}.reply`, "not json");
      await show("start a bad one", "pullRequests.generateReviewGuide", ref);
      await settle("an answer that is not a guide");
      asked();
      record("left behind after failing", left());

      NodeFS.writeFileSync(`${state}.reply`, JSON.stringify(GUIDE));
      await socket.call("server.updateSettings", {
        patch: {
          reviewGuideModelSelection: { instanceId: "claudeAgent", model: "claude-sonnet-5" },
          reviewGuideInstructions: "",
        },
      });
      await show("start with claude", "pullRequests.generateReviewGuide", ref);
      await settle("written by claude");
      const claudeRuns = asked() as Array<{ args: string[]; change: unknown[] }>;
      record("claude was run with", claudeRuns);
      // The text under review is untrusted, so Claude gets no shell at all, and
      // reads nothing but the checkout it runs in and the folder added to it.
      const args = claudeRuns[0]?.args ?? [];
      const after = (flag: string) =>
        args.includes(flag) ? args[args.indexOf(flag) + 1] : undefined;
      if (
        after("--tools") !== "Read,Grep,Glob" ||
        args.includes("--allowedTools") ||
        !after("--add-dir")?.endsWith("change") ||
        !claudeRuns[0]?.change.length
      ) {
        console.log(
          `FAIL ${kind}: claude was given ${JSON.stringify(args.slice(args.indexOf("--tools")))}`,
        );
        process.exitCode = 1;
      }
      record("left behind after claude", left());
    },
    {
      GIT_CONFIG_GLOBAL: gitConfig,
      CLAUDE_CONFIG_DIR: claudeHome,
      FAKE_TEXT: state,
    },
  );
}

const node = await side("node");
const rust = await side("rust");
// Git 2.54 and later run hooks from the configuration, which `core.hooksPath` does
// not turn off; an older Git only shows that it was told to leave them out.
for (const kind of ["node", "rust"] as const) {
  const calls = NodeFS.readFileSync(NodePath.join(run, `git-${kind}.log`), "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line) as { args: string[]; env: Record<string, string> });
  const added = calls.filter((call) => call.args.includes("worktree") && call.args.includes("add"));
  const off = added.every((call) =>
    Object.entries(call.env).some(
      ([name, value]) =>
        value === "hook.probe.enabled" && call.env[name.replace("_KEY_", "_VALUE_")] === "false",
    ),
  );
  if (added.length === 0 || !off) {
    console.log(`FAIL ${kind}: a configured hook was left on while the checkout was made`);
    process.exitCode = 1;
  }
}
finish("Review guide", node, rust, {
  // Each run names its base ref and checkout itself.
  command: (command) =>
    command
      .replace(/review-guide\/[0-9a-f-]+\/base/g, "review-guide/<run>/base")
      .replace(/scratch-(?:node|rust)([\\/]+)review-guide-[\w-]+/g, "scratch$1review-guide-<run>"),
});
