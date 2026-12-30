#!/usr/bin/env node
// Compares how both servers use a GitHub token that Settings keep in a secret
// provider: how 1Password is asked, what GitHub is sent, and what is said when
// the secret cannot be read.
//   node scripts/rust-compare/compare-secret-tokens-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { createFakeGitHub } from "./fake-github.ts";
import { type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";
import { createWorld } from "./pr-world.ts";

const workspace = openGithubWorkspace("secret-tokens");
const { repository, seed, scenario, finish, ghRules, apis, sleep, shim, stateDir } = workspace;
NodeFS.copyFileSync(NodePath.join(shim, "gh.exe"), NodePath.join(shim, "op.exe"));

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
const inner = repository("inner", { origin: "https://github.example.com/acme/inner.git" });
await seed([
  ["widgets", widgets],
  ["inner", inner],
]);

const reading = "--cache=false read --account=acme --no-newline";
const vault = { kind: "one_password", label: "Work vault", config: { account: "acme" } };
const secret = (name: string, provider = "vault") => ({
  provider,
  reference: `op://team/github/${name}`,
});
const one = { "github.com": secret("public") };
const two = { ...one, "github.example.com": secret("inner") };

const ref = { projectId: "widgets", host: "github.com", repository: "acme/widgets", number: 7 };
const results = {} as Record<Kind, Array<[string, unknown]>>;

async function suite(
  name: string,
  tokens: Json,
  rules: ReadonlyArray<readonly [number, string, string]>,
  provider: Json = vault,
) {
  ghRules(rules);
  for (const kind of ["node", "rust"] as const) {
    const world = createWorld();
    const fake = createFakeGitHub({
      root: world.root,
      viewer: world.viewer,
      rest: (request, url) => world.rest(request.method, url, request.headers.accept ?? ""),
    });
    const tokensSent: string[] = [];
    apis[kind] = (request) => {
      tokensSent.push(request.headers.authorization ?? "");
      return fake.api(request);
    };
    const found = await scenario(kind, async ({ call, socket, record }) => {
      const ask = (label: string, method: string, payload: Json) =>
        call(`${name}: ${label}`, method, payload);
      // Written once the server has made its folder, and given time to be seen.
      NodeFS.writeFileSync(
        NodePath.join(stateDir(kind), "settings.json"),
        JSON.stringify({
          secretProviders: { vault: provider },
          sourceControlHosts: { github: { tokens } },
        }),
      );
      for (const projectId of ["widgets", "inner"]) {
        await socket.call("pullRequests.linkedThreads", {
          projectId,
          repository: "a/b",
          number: 1,
        });
      }
      await sleep(1_500);
      await ask("identity", "pullRequests.routingIdentity", { host: "github.com" });
      await ask("summary", "pullRequests.summary", ref);
      await ask("list", "pullRequests.list", { state: "open", projectId: "widgets" });
      await ask("issues", "issues.list", { projectId: "widgets", state: "open" });
      await ask("lookup", "sourceControl.lookupRepository", {
        provider: "github",
        repository: "acme/widgets",
      });
      await ask("enterprise", "pullRequests.summary", {
        projectId: "inner",
        host: "github.example.com",
        repository: "acme/inner",
        number: 2,
      });
      record(`${name}: tokens sent`, [...new Set(tokensSent)].toSorted());
    });
    results[kind] = [...(results[kind] ?? []), ...found];
  }
}

const gh = [0, "auth token --hostname github.com", "gh-active-token"] as const;
const read = (name: string, value: string) =>
  [0, `${reading} op://team/github/${name}`, value] as const;
await suite("one reference", one, [read("public", "vault-token"), gh]);
await suite("two references", two, [
  read("public", "vault-token"),
  read("inner", "inner-token"),
  gh,
]);
await suite("locked", one, [gh]);
await suite("one of two unreadable", two, [read("public", "vault-token"), gh]);
await suite("empty secret", one, [read("public", "  "), gh]);
await suite("not a reference", { "github.com": { provider: "vault", reference: "vault/token" } }, [
  gh,
]);
await suite("provider gone", { "github.com": secret("public", "removed") }, [gh]);
await suite("another kind of provider", one, [gh], {
  ...vault,
  kind: "keychain",
  label: "Key chain",
});

finish("Secret token comparison", results.node, results.rust, {
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
