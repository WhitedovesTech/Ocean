#!/usr/bin/env node
// Asks both servers what source control the machine has, against a fake `gh`
// and a fake GitHub, in each state a GitHub sign-in can be in.
//
//   node scripts/rust-compare/compare-discovery-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const { seed, scenario, finish, ghRules, apis, shim } = openGithubWorkspace("discovery");
// Azure is outside this comparison; keep a runner-installed az from probing its account.
const path = [shim, ...(process.env.PATH ?? "").split(";")]
  .filter(
    (folder) =>
      ![".exe", ".cmd", ".bat", ".com"].some((ext) =>
        NodeFS.existsSync(NodePath.join(folder, `az${ext}`)),
      ),
  )
  .join(";");
await seed([]);

type Rules = Parameters<typeof ghRules>[0];
const version: Rules[number] = [
  0,
  "--version",
  "\u001b[1mgh version 2.90.0\u001b[0m (2026-11-01)\nhttps://github.invalid/release",
];
const account = (host: string, login: string, more: Json = {}) => ({
  state: "success",
  active: true,
  host,
  login,
  ...more,
});
const status = (code: number, output: string): Rules => [
  version,
  [code, "auth status --json hosts", output],
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
];
const hosts = (entries: Record<string, Json[]>) => status(0, JSON.stringify({ hosts: entries }));

const signedOut = status(1, "You are not logged into any GitHub hosts. Run gh auth login.");
const signedIn = hosts({ "github.com": [account("github.com", "octocat")] });
const several = hosts({
  "github.com": [
    account("github.com", "idle", { active: false }),
    account("github.com", "octocat"),
    account("github.com", "broken", { state: "error", active: false, error: " bad token " }),
  ],
  "GitHub.Example.com": [account("GitHub.Example.com", "work", { tokenSource: "keyring" })],
});

const CASES: ReadonlyArray<readonly [name: string, rules: Rules]> = [
  ["signed out", signedOut],
  ["signed in", signedIn],
  ["several accounts and hosts", several],
  [
    "every account failing",
    hosts({
      "github.com": [account("github.com", "octocat", { state: "timeout", error: "slow" })],
    }),
  ],
  ["no accounts", hosts({})],
  ["an old gh", status(1, "unknown flag: --json\nUsage: gh auth status")],
  ["a token line first", status(1, "- Token: not-to-be-shown\nSomething broke")],
  ["output that is not the report", status(0, "surprise")],
  ["a gh that will not say its version", [[1, "--version", ""], ...signedIn.slice(1)]],
  ["a gh that fails everything", []],
];

const viewer = (reply: "octocat" | "refused" | "broken") => (request: { url: string }) =>
  !request.url.endsWith("/user")
    ? { status: 404, body: { message: "Not Found" } }
    : reply === "octocat"
      ? { body: { login: "octocat" } }
      : reply === "refused"
        ? { status: 401, body: { message: "Bad credentials" } }
        : { status: 500, body: { message: "Broken" } };

const github = (settings: Json) => ({ patch: { sourceControlHosts: { github: settings } } });

async function run(kind: Kind) {
  const plain = await scenario(
    kind,
    async ({ call, record }) => {
      const ask = async (name: string, rules: Rules) => {
        ghRules(rules);
        await call(name, "server.discoverSourceControl", {});
      };
      for (const [name, rules] of CASES) await ask(name, rules);

      const save = (name: string, settings: Json) =>
        call(`save: ${name}`, "server.updateSettings", github(settings));
      await save("a chosen account", { hosts: { "github.com": { account: "idle" } } });
      await ask("the chosen account", several);
      await save("a host turned off", { hosts: { "github.com": { enabled: false } } });
      await ask("one host turned off", several);
      await ask("its only host turned off", signedIn);
      await save("hosts back on", { hosts: {} });
      record("", null);

      for (const reply of ["octocat", "refused", "broken"] as const) {
        apis[kind] = viewer(reply);
        await save(`a token, ${reply}`, { tokens: { "github.com": `made-up-token-${reply}` } });
        await ask(`a saved token, ${reply}`, signedOut);
      }
      await save("a reference", {
        tokens: { "github.com": { provider: "nowhere", reference: "op://made/up" } },
      });
      await ask("a saved token that cannot be read", signedIn);
    },
    { PATH: path },
    true,
  );
  apis[kind] = viewer("octocat");
  const fromEnvironment = await scenario(
    kind,
    async ({ call }) => {
      for (const [name, rules] of [
        ["a token in the environment", signedOut],
        ["a token in the environment beside gh", signedIn],
      ] as const) {
        ghRules(rules);
        await call(name, "server.discoverSourceControl", {});
      }
      apis[kind] = viewer("refused");
      await call("a refused environment token", "server.discoverSourceControl", {});
    },
    {
      PATH: path,
      GH_TOKEN: "made-up-environment-token",
      OCEAN_FEATURE_FLAGS: "github_app_client_id=made-up",
    },
    true,
  );
  return [...plain, ...fromEnvironment];
}

const node = await run("node");
finish("Source control discovery", node, await run("rust"));
