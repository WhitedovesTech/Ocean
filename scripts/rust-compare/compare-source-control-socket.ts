#!/usr/bin/env node
// Compares `sourceControl.*` on the Node and Rust servers over their sockets:
// lookups, clones, publishing, stars and the sign-ins, with the same fake `gh`,
// fake GitHub and local bare repositories.
//
//   node scripts/rust-compare/compare-source-control-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeHttps from "node:https";
import * as NodePath from "node:path";

import { type ApiRequest, type Json, type Kind, openGithubWorkspace } from "./github-fixtures.ts";

const workspace = openGithubWorkspace("source-control");
const { git, repository, scenario, finish, ghRules, apis, stateDir, sleep, run, shim } = workspace;

NodeChildProcess.execFileSync("rustc", [
  "-O",
  "-o",
  NodePath.join(shim, "ssh-refuse.exe"),
  NodePath.join(import.meta.dirname, "ssh-refuse-shim.rs"),
]);

const slashed = (path: string) => path.replaceAll("\\", "/");

/** Each side clones from and pushes to its own bare repositories. */
function remotes(kind: Kind) {
  const root = NodePath.join(run, "remotes", kind);
  const source = repository(`source-${kind}`);
  for (const name of ["acme/widgets", "acme/widgets.git"]) {
    git(run, "clone", "--bare", source, NodePath.join(root, name));
  }
  for (const name of ["octocat/fresh", "acme/shared", "octocat/plain", "octocat/empty"]) {
    git(run, "init", "--bare", NodePath.join(root, name));
  }
  return root;
}

/** GitHub's HTTPS addresses lead to the side's folder; SSH is refused. */
const gitEnv = (root: string) => ({
  GIT_CONFIG_COUNT: "1",
  GIT_CONFIG_KEY_0: `url.file:///${slashed(root)}/.insteadOf`,
  GIT_CONFIG_VALUE_0: "https://github.com/",
  GIT_SSH: NodePath.join(shim, "ssh-refuse.exe"),
  GIT_SSH_VARIANT: "simple",
});

const repositoryBody = (name: string) => ({
  full_name: name,
  html_url: `https://github.com/${name}`,
  clone_url: `https://github.com/${name}.git`,
  ssh_url: `git@github.com:${name}.git`,
  default_branch: "main",
});

/** A device sign-in that is pending once, then answered as `ending` says. */
let polls: Record<string, number> = {};
let ending: "granted" | "denied" | "expired" | "never" = "granted";

function api(request: ApiRequest) {
  const { method, url } = request;
  const path = url.split("?")[0]!;
  const get = method === "GET";
  if (path === "/login/device/code") {
    return {
      body: {
        device_code: "device-1",
        user_code: "ABCD-1234",
        verification_uri: "https://github.com/login/device",
        expires_in: 900,
        interval: 1,
      },
    };
  }
  if (path === "/login/oauth/access_token") {
    if (request.body.includes("refresh_token=")) {
      return {
        body: { access_token: "app-refreshed", refresh_token: "refresh-2", expires_in: 28_800 },
      };
    }
    const seen = (polls[request.body] = (polls[request.body] ?? 0) + 1);
    if (ending === "never" || seen === 1) return { body: { error: "authorization_pending" } };
    if (ending === "denied") return { body: { error: "access_denied" } };
    if (ending === "expired") return { body: { error: "expired_token" } };
    return {
      body: {
        access_token: "app-token",
        refresh_token: "refresh-1",
        expires_in: 28_800,
        refresh_token_expires_in: 1_000_000,
      },
    };
  }
  if (get && path === "/user") return { body: { login: "octocat" } };
  if (get && path === "/user/installations") {
    return {
      body: {
        installations: [
          { id: 1, repository_selection: "all", account: { login: "Acme" } },
          { id: 2, repository_selection: "selected", account: { login: "octocat" } },
        ],
      },
    };
  }
  if (get && path === "/user/installations/2/repositories") {
    return { body: { repositories: [{ full_name: "octocat/Fresh" }] } };
  }
  if (get && path === "/repos/acme/widgets") return { body: repositoryBody("acme/widgets") };
  if (get && path === "/repos/octocat/widgets") return { body: repositoryBody("acme/widgets") };
  if (get && path === "/repos/acme/limited") {
    return {
      status: 403,
      headers: { "x-ratelimit-remaining": "0", "x-ratelimit-reset": "1" },
      body: { message: "API rate limit exceeded" },
    };
  }
  if (get && path === "/repos/acme/broken") return { status: 500, body: { message: "Broken" } };
  if (get && path === "/repos/acme/odd") return { body: { full_name: "" } };
  if (get && path === "/repos/acme/locked") return { status: 401, body: { message: "Bad" } };
  if (method === "POST" && (path === "/user/repos" || path.startsWith("/orgs/acme/"))) {
    const name = (JSON.parse(request.body) as { name: string }).name;
    if (name === "taken") {
      return { status: 422, body: { message: "Repository creation failed." } };
    }
    return {
      status: 201,
      body: repositoryBody(`${path === "/user/repos" ? "octocat" : "acme"}/${name}`),
    };
  }
  if (path === "/user/starred/acme/widgets") return { status: 204 };
  if (path === "/user/starred/acme/odd") return { status: 200, body: {} };
  return { status: 404, body: { message: "Not Found" } };
}
apis.node = api;
apis.rust = api;

const rules = [
  [0, "auth token --hostname github.com", "gh-active-token"],
  [0, "config get user --host github.com", "octocat"],
  [0, "auth token --hostname github.com --user work", "gh-work-token"],
  [0, "auth token --hostname github.com --user repo-login", "gh-repo-token"],
  [1, "auth token --hostname github.com --user gone", ""],
] as const;

const secretName = (field: string, host: string) =>
  `source-control-${[`github`, field, host].map((v) => Buffer.from(v).toString("base64url")).join("-")}.bin`;
const redacted = "\u2022".repeat(6);

/** Writes Settings and their secrets as the Node server keeps them. */
async function settings(
  kind: Kind,
  github: Json,
  secrets: ReadonlyArray<readonly [field: string, value: string]> = [],
) {
  const folder = NodePath.join(stateDir(kind), "secrets");
  NodeFS.mkdirSync(folder, { recursive: true });
  for (const [field, value] of secrets) {
    NodeFS.writeFileSync(NodePath.join(folder, secretName(field, "github.com")), value);
  }
  NodeFS.writeFileSync(
    NodePath.join(stateDir(kind), "settings.json"),
    JSON.stringify({ sourceControlHosts: { github } }),
  );
  await sleep(1_500);
}

/** A checkout with one commit on `main` and nothing else. */
function checkout(kind: Kind, name: string, commit = true) {
  if (commit) return repository(`${kind}-${name}`);
  const path = NodePath.join(run, "repos", `${kind}-${name}`);
  NodeFS.mkdirSync(path, { recursive: true });
  git(path, "init");
  return path;
}

const gitState = (path: string) => {
  const read = (...args: string[]) => {
    try {
      return git(path, ...args).trim();
    } catch {
      return null;
    }
  };
  return {
    remotes: read("remote", "-v"),
    upstream: read("config", "--get-regexp", "^branch\\."),
  };
};

const both = async <T>(work: (kind: Kind) => Promise<T>) => {
  const node = await work("node");
  polls = {};
  return { node, rust: await work("rust") };
};

// The commands and requests of every part are compared together at the end.
await workspace.seed([]);
ghRules(rules);
const roots = { node: remotes("node"), rust: remotes("rust") };

const main = await both((kind) =>
  scenario(
    kind,
    async ({ call, reader, record, socket }) => {
      const work = NodePath.join(run, "work", kind);
      NodeFS.mkdirSync(NodePath.join(work, "full"), { recursive: true });
      NodeFS.writeFileSync(NodePath.join(work, "full", "kept.txt"), "x");
      NodeFS.writeFileSync(NodePath.join(work, "a-file"), "x");
      const local = (value: string) => value.replaceAll(kind, "<side>");
      const shown = (label: string, value: unknown) =>
        record(label, JSON.parse(local(JSON.stringify(value) ?? "null")));

      const source = (name: string, method: string, payload: Json) =>
        call(name, `sourceControl.${method}`, payload);
      const look = (label: string, repositoryName: string, extra: Json = {}) =>
        source(`lookup ${label}`, "lookupRepository", {
          provider: "github",
          repository: repositoryName,
          ...extra,
        });

      for (const provider of ["github", "gitlab", "unknown"]) {
        await source(`publish host ${provider}`, "publishHost", { cwd: work, provider });
      }

      await look("owner/name", "acme/widgets");
      await look("url", "https://github.com/acme/widgets.git");
      await look("with host", "github.com/acme/widgets");
      await look("bare name", "widgets");
      await look("too many parts", "a/b/c/d");
      await look("missing", "acme/nothing");
      await look("rate limited", "acme/limited");
      await look("server error", "acme/broken");
      await look("unreadable answer", "acme/odd");
      await look("refused token", "acme/locked");
      await look("unreachable host", "acme/widgets", {
        cwd: undefined,
        repository: "https://github.invalid/a/b",
      });
      await source("lookup unknown provider", "lookupRepository", {
        provider: "unknown",
        repository: "a/b",
      });
      await source("lookup gitlab", "lookupRepository", { provider: "gitlab", repository: "a/b" });
      await source("lookup wrong input", "lookupRepository", { provider: "github" });

      for (const [label, repositoryName, method] of [
        ["starred", "acme/widgets", "starred"],
        ["not starred", "acme/nothing", "starred"],
        ["starred odd answer", "acme/odd", "starred"],
        ["starred dot path", "acme/..", "starred"],
        ["starred one part", "acme", "starred"],
        ["star", "acme/widgets", "star"],
        ["star refused", "acme/nothing", "star"],
      ] as const) {
        await source(label, method, {
          provider: "github",
          host: "github.com",
          repository: repositoryName,
        });
      }
      await source("starred gitlab", "starred", {
        provider: "gitlab",
        host: "gitlab.com",
        repository: "a/b",
      });
      await source("starred unusable host", "starred", {
        provider: "github",
        host: "github.com/evil",
        repository: "acme/widgets",
      });

      for (const provider of ["github", "gitlab"]) {
        for (const method of ["signInStart", "signInWait", "signInCancel"]) {
          await source(`${method} ${provider}`, method, { provider, host: `${provider}.com` });
        }
        await source(`app access ${provider}`, "appAccess", {
          provider,
          host: `${provider}.com`,
          repository: "acme/widgets",
        });
      }

      const clone = async (label: string, name: string, payload: Json) => {
        await source(`clone ${label}`, "cloneRepository", {
          destinationPath: NodePath.join(work, name),
          ...payload,
        });
        shown(`clone ${label} files`, NodeFS.existsSync(NodePath.join(work, name, "README.md")));
      };
      await clone("by name, ssh refused", "by-name", {
        provider: "github",
        repository: "acme/widgets",
      });
      await clone("by name over https", "by-https", {
        provider: "github",
        repository: "acme/widgets",
        protocol: "https",
      });
      await clone("by name over ssh only", "by-ssh", {
        provider: "github",
        repository: "acme/widgets",
        protocol: "ssh",
      });
      await clone("by address", "by-address", { remoteUrl: "git@github.com:acme/widgets.git" });
      await clone("unknown address", "gone", {
        remoteUrl: "https://user:secret@github.com/acme/nowhere.git?token=hidden",
      });
      await clone("into a full folder", "full", { remoteUrl: "https://github.com/acme/widgets" });
      await clone("into a file", "a-file", { remoteUrl: "https://github.com/acme/widgets" });
      await clone("missing repository", "no-repo", {
        provider: "github",
        repository: "acme/nothing",
      });
      await clone("nothing to clone", "nothing", {});
      await source("clone without destination", "cloneRepository", {
        destinationPath: "  ",
        remoteUrl: "x",
      });

      // A clone nobody waits for any more must not leave Git running.
      const gitLog = NodePath.join(run, `git-${kind}.log`);
      const cloning = socket.send("sourceControl.cloneRepository", {
        destinationPath: NodePath.join(work, "cancelled"),
        remoteUrl: "https://github.com/acme/widgets",
      });
      for (let waited = 0; !NodeFS.readFileSync(gitLog, "utf8").includes('"cancelled"'); waited++) {
        if (waited > 500) throw new Error("the clone never started");
        await sleep(20);
      }
      socket.interrupt(cloning);
      const [stopped] = await socket.until(cloning, (queue) => queue.length > 0, "the cancel");
      shown("cancelled clone", (stopped as { exit?: { cause?: unknown[] } }).exit?.cause?.length);
      await sleep(7_000);
      shown("cancelled clone: git outlived it", NodeFS.existsSync(`${gitLog}.outlived`));
      shown("cancelled clone: cloned", NodeFS.existsSync(NodePath.join(work, "cancelled", ".git")));

      const publish = async (label: string, path: string, payload: Json) => {
        await source(`publish ${label}`, "publishRepository", {
          cwd: path,
          provider: "github",
          visibility: "private",
          ...payload,
        });
        shown(`publish ${label} git`, gitState(path));
      };
      await publish("new, ssh refused", checkout(kind, "fresh"), { repository: "fresh" });
      const occupied = checkout(kind, "occupied");
      git(occupied, "remote", "add", "origin", "https://github.com/other/thing.git");
      await publish("in an organization over https", occupied, {
        repository: "acme/shared",
        protocol: "https",
        visibility: "public",
      });
      await publish("over ssh only", checkout(kind, "plain"), {
        repository: "octocat/plain",
        protocol: "ssh",
      });
      await publish("without commits", checkout(kind, "empty", false), {
        repository: "empty",
        remoteName: "hub",
      });
      await publish("name taken", checkout(kind, "taken"), { repository: "taken" });
      await publish("unknown provider", checkout(kind, "u"), {
        repository: "x",
        provider: "unknown",
      });
      await publish("gitlab", checkout(kind, "g"), { repository: "x", provider: "gitlab" });

      // Each publish is followed by a status refresh in the background. Under
      // the `gh` token, whose reads are paused since the rate limit above, it
      // asks GitHub nothing; one that only got there after the next save would.
      await sleep(8_000);
      // The token saved in Ocean outranks gh.
      await settings(kind, { tokens: { "github.com": redacted } }, [["tokens", "saved-token"]]);
      await look("with the saved token", "acme/widgets");
      await source("starred with the saved token", "starred", {
        provider: "github",
        host: "GitHub.com",
        repository: "acme/widgets",
      });
      await settings(kind, {
        hosts: {
          "github.com": {
            account: "gone",
            owners: { Acme: "work" },
            repositories: { "acme/broken": "repo-login" },
          },
        },
      });
      await look("with the owner's login", "acme/widgets");
      await look("with the repository's login", "acme/broken");
      await look("with no rule", "octocat/widgets");
      await settings(kind, { hosts: { "github.com": { enabled: false } } });
      await look("on a host turned off", "acme/widgets");
      await source("starred on a host turned off", "starred", {
        provider: "github",
        host: "github.com",
        repository: "acme/widgets",
      });
      await settings(kind, {});

      const restricted = await reader();
      for (const [method, payload] of [
        ["lookupRepository", { provider: "github", repository: "acme/widgets" }],
        ["cloneRepository", { destinationPath: NodePath.join(work, "no"), remoteUrl: "x" }],
        [
          "publishRepository",
          { cwd: work, provider: "github", repository: "x", visibility: "private" },
        ],
        ["publishHost", { cwd: work, provider: "github" }],
        ["signInStart", { provider: "github", host: "github.com" }],
        ["signInWait", { provider: "github", host: "github.com" }],
        ["signInCancel", { provider: "github", host: "github.com" }],
        ["appAccess", { provider: "github", host: "github.com", repository: "a/b" }],
        ["starred", { provider: "github", host: "github.com", repository: "acme/widgets" }],
        ["star", { provider: "github", host: "github.com", repository: "acme/widgets" }],
      ] as const) {
        const reply = await restricted.call(`sourceControl.${method}`, payload);
        const exit = reply.exit as { _tag?: string; cause?: Array<{ error?: Json }> };
        shown(
          `reader ${method}`,
          exit._tag === "Success" ? "allowed" : exit.cause?.[0]?.error?._tag,
        );
      }
    },
    { GIT_SHIM_HOLD: "cancelled", ...gitEnv(roots[kind]) },
  ),
);

// The "Ocean for GitHub" sign-in, which a server offers once it has the app's id.
const app = await both((kind) =>
  scenario(
    kind,
    async ({ call, socket, record }) => {
      const signIn = { provider: "github", host: "github.com" };
      const source = (label: string, method: string, payload: Json = signIn) =>
        call(label, `sourceControl.${method}`, payload);
      const saved = (label: string) => {
        const folder = NodePath.join(stateDir(kind), "secrets");
        const secret = NodePath.join(folder, secretName("signIns", "github.com"));
        const file = NodePath.join(stateDir(kind), "settings.json");
        const session = NodeFS.existsSync(secret)
          ? (JSON.parse(NodeFS.readFileSync(secret, "utf8")) as Json)
          : null;
        record(label, {
          access: session?.accessToken ?? null,
          refresh: session?.refreshToken ?? null,
          expires: typeof session?.accessTokenExpiresAt,
          settings: NodeFS.existsSync(file)
            ? ((JSON.parse(NodeFS.readFileSync(file, "utf8")) as Json).sourceControlHosts ?? null)
            : null,
        });
      };
      const prompt = async (label: string) => {
        const reply = await socket.call("sourceControl.signInStart", signIn);
        const value = (reply.exit as { value?: Json }).value;
        record(label, { ...value, expiresAt: typeof value?.expiresAt });
      };
      const access = async (label: string) => {
        for (const name of [
          "acme/widgets",
          "octocat/fresh",
          "https://github.com/octocat/other.git",
        ]) {
          await source(`${label} ${name}`, "appAccess", { ...signIn, repository: name });
        }
      };

      await access("access signed out");
      await source("wait before starting", "signInWait");
      await source("start on another host", "signInStart", {
        provider: "github",
        host: "ghe.example.com",
      });
      ending = "denied";
      await prompt("start to be denied");
      await source("wait denied", "signInWait");
      polls = {};
      ending = "expired";
      await prompt("start to expire");
      await source("wait expired", "signInWait");
      ending = "never";
      await prompt("start to cancel");
      const cancelled = socket.send("sourceControl.signInWait", signIn);
      await sleep(200);
      await source("cancel", "signInCancel");
      record("wait cancelled", (await socket.until(cancelled, (q) => q.length > 0, "cancel"))[0]);
      await prompt("start to be replaced");
      const replaced = socket.send("sourceControl.signInWait", signIn);
      await sleep(200);
      polls = {};
      ending = "granted";
      await prompt("start again");
      record("wait replaced", (await socket.until(replaced, (q) => q.length > 0, "replace"))[0]);
      await source("wait granted", "signInWait");
      saved("session saved");
      await access("access signed in");
      await call("lookup as the app", "sourceControl.lookupRepository", {
        provider: "github",
        repository: "acme/widgets",
      });
      await call("starred as the app, then as the user", "sourceControl.starred", {
        ...signIn,
        repository: "acme/nothing",
      });
      // A session past its time is refreshed before the next request.
      NodeFS.writeFileSync(
        NodePath.join(stateDir(kind), "secrets", secretName("signIns", "github.com")),
        JSON.stringify({
          accessToken: "app-old",
          accessTokenExpiresAt: 1,
          refreshToken: "refresh-old",
          refreshTokenExpiresAt: null,
        }),
      );
      await settings(kind, { signIns: { "github.com": redacted }, hosts: {} });
      await call("lookup after expiry", "sourceControl.lookupRepository", {
        provider: "github",
        repository: "acme/widgets",
      });
      saved("session refreshed");
    },
    { OCEAN_FEATURE_FLAGS: "github_app_client_id=client-1", ...gitEnv(roots[kind]) },
  ),
);

// Without a socket, requests go out over HTTPS. A local server with its own
// certificate stands in for an enterprise host.
const tls = NodePath.join(run, "tls");
NodeFS.mkdirSync(tls);
const openssl = NodeChildProcess.execFileSync("where", ["git"], { encoding: "utf8" })
  .split(/\r?\n/)[0]!
  .replace(/(mingw64\\)?(cmd|bin)\\git\.exe\s*$/i, "usr\\bin\\openssl.exe");
const ssl = (...args: string[]) =>
  NodeChildProcess.execFileSync(openssl, args, { cwd: tls, stdio: "pipe" });
NodeFS.writeFileSync(
  NodePath.join(tls, "leaf.ext"),
  "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n",
);
ssl(
  "req",
  "-x509",
  "-newkey",
  "rsa:2048",
  "-nodes",
  "-keyout",
  "ca.key",
  "-out",
  "ca.pem",
  "-days",
  "2",
  "-subj",
  "/CN=Compare CA",
);
ssl(
  "req",
  "-newkey",
  "rsa:2048",
  "-nodes",
  "-keyout",
  "leaf.key",
  "-out",
  "leaf.csr",
  "-subj",
  "/CN=localhost",
);
ssl(
  "x509",
  "-req",
  "-in",
  "leaf.csr",
  "-CA",
  "ca.pem",
  "-CAkey",
  "ca.key",
  "-CAcreateserial",
  "-out",
  "leaf.pem",
  "-days",
  "2",
  "-extfile",
  "leaf.ext",
);
let overHttps: unknown[] = [];
const secure = NodeHttps.createServer(
  {
    key: NodeFS.readFileSync(NodePath.join(tls, "leaf.key")),
    cert: NodeFS.readFileSync(NodePath.join(tls, "leaf.pem")),
  },
  (request, response) => {
    overHttps.push({
      method: request.method,
      url: request.url,
      authorization: request.headers.authorization,
      accept: request.headers.accept,
      agent: request.headers["user-agent"],
      version: request.headers["x-github-api-version"],
    });
    response.writeHead(204).end();
  },
);
await new Promise<void>((resolve) => secure.listen(51_299, "127.0.0.1", resolve));
ghRules([[0, "auth token --hostname localhost:51299", "enterprise-token"]], false);
const https = await both(async (kind) => {
  overHttps = [];
  const steps = await scenario(
    kind,
    async ({ call, record }) => {
      for (const method of ["starred", "star"]) {
        await call(`https ${method}`, `sourceControl.${method}`, {
          provider: "github",
          host: "localhost:51299",
          repository: "acme/widgets",
        });
      }
      record("https requests", overHttps);
    },
    { NODE_EXTRA_CA_CERTS: NodePath.join(tls, "ca.pem") },
  );
  return steps;
});
secure.close();

finish(
  "Source control socket comparison",
  [...main.node, ...app.node, ...https.node],
  [...main.rust, ...app.rust, ...https.rust],
  {
    known: [
      [
        /^git (?:-c core\.hooksPath=\S+ )?--git-dir |^git symbolic-ref --quiet --short HEAD|^request .*"operationName":"PullRequestsByHead".*"_0_name":"thing"/,
        "publishing reads the branch name, and re-reads the branch status through the Git status code, which looks up the branch's pull request where Node does not",
      ],
      [
        /^git -C \. var GIT_CONFIG_(?:GLOBAL|SYSTEM)$/,
        "Rust asks Git where its settings live, to know when a repository must be named again",
      ],
    ],
  },
);
