// What the GitHub comparisons share: a fake `gh`, a fake GitHub API behind the
// address `gh config get http_unix_socket` gives, a recording Git, repositories,
// seeded projects, and the field by field comparison. Nothing reaches GitHub.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

export type { Json, Kind };

export interface ApiRequest {
  readonly method: string;
  readonly url: string;
  readonly headers: Record<string, string>;
  readonly body: string;
}

export interface ApiReply {
  readonly status?: number;
  readonly headers?: Record<string, string>;
  readonly body?: unknown;
  /** Take the request and hang up without answering. */
  readonly drop?: boolean;
  /** Answer only after this long. */
  readonly delayMs?: number;
}

export type Api = (request: ApiRequest) => ApiReply;

const notFound: ApiReply = { status: 404, body: { message: "Not Found" } };

/** The request headers GitHub reads; connection plumbing differs by client. */
const HEADERS = [
  "accept",
  "authorization",
  "content-type",
  "x-github-api-version",
  "if-none-match",
];

/** Everything Rust adds to a Git command on purpose, each by name. */
const SAFETY_EXTRAS: ReadonlyArray<readonly [pattern: RegExp, plain: string]> = [
  [/^(?:-c (?:core\.fsmonitor=false|protocol\.ext\.allow=never) )+/, ""],
  [/^config -- /, "config "],
  [/^remote set-url -- /, "remote set-url "],
];

/** Where the block opened at `open` closes. */
function closing(text: string, open: number): number {
  let depth = 0;
  for (let at = open; at < text.length; at++) {
    if (text[at] === "{") depth++;
    else if (text[at] === "}" && --depth === 0) return at;
  }
  return text.length - 1;
}

/**
 * The lookups of a batched GraphQL request, one entry each. Which lookups share
 * a request depends on the milliseconds between them, so what is compared is
 * what was looked up and what was asked of it. `null` for a request that is not
 * batched.
 */
function graphqlLookups(body: unknown): Array<unknown> | null {
  const { query, variables, operationName } = (body ?? {}) as {
    query?: unknown;
    variables?: Record<string, unknown>;
    operationName?: unknown;
  };
  if (typeof query !== "string" || !query.includes("_0_")) return null;
  const open = query.indexOf("{", query.indexOf(")"));
  const end = closing(query, open);
  const operation = query.slice(open + 1, end);
  const lookups: Array<unknown> = [];
  const alias = /_(\d+)_\w+:/g;
  for (let match = alias.exec(operation); match; match = alias.exec(operation)) {
    const last = closing(operation, operation.indexOf("{", match.index));
    const prefix = `_${match[1]}_`;
    // Variables first: a long line in a report is cut at its end.
    lookups.push({
      operationName,
      variables: Object.fromEntries(
        Object.entries(variables ?? {})
          .filter(([name]) => name.startsWith(prefix))
          .map(([name, value]) => [name.slice(prefix.length), value])
          .toSorted(([a], [b]) => String(a).localeCompare(String(b))),
      ),
      field: operation.slice(match.index, last + 1).replaceAll(prefix, "_"),
      fragments: query.slice(end + 1),
    });
    alias.lastIndex = last + 1;
  }
  return lookups.length > 0 ? lookups : null;
}

export function openGithubWorkspace(name: string) {
  const workspace = openWorkspace(name);
  const { run } = workspace;

  for (const variable of [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_HOST",
  ]) {
    delete process.env[variable];
  }
  const gitConfig = NodePath.join(run, "gitconfig");
  NodeFS.writeFileSync(gitConfig, "[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n");
  process.env.GIT_CONFIG_GLOBAL = gitConfig;
  process.env.GIT_CONFIG_NOSYSTEM = "1";
  process.env.GH_CONFIG_DIR = NodePath.join(run, "gh-config");

  const realGit = NodeChildProcess.execFileSync("where", ["git"], { encoding: "utf8" })
    .split(/\r?\n/)[0]!
    .trim();
  const shim = NodePath.join(run, "shim");
  NodeFS.mkdirSync(shim);
  for (const tool of ["git", "gh"]) {
    NodeChildProcess.execFileSync("rustc", [
      "-O",
      "-o",
      NodePath.join(shim, `${tool}.exe`),
      NodePath.join(import.meta.dirname, `${tool}-shim.rs`),
    ]);
  }

  function git(cwd: string, ...gitArgs: string[]): string {
    const result = NodeChildProcess.spawnSync(realGit, gitArgs, {
      cwd,
      env: {
        ...process.env,
        GIT_AUTHOR_NAME: "Compare",
        GIT_AUTHOR_EMAIL: "compare@example.invalid",
        GIT_COMMITTER_NAME: "Compare",
        GIT_COMMITTER_EMAIL: "compare@example.invalid",
        GIT_AUTHOR_DATE: "1700000000 +0000",
        GIT_COMMITTER_DATE: "1700000000 +0000",
      },
      encoding: "utf8",
    });
    if (result.status !== 0) throw new Error(`git ${gitArgs.join(" ")} failed: ${result.stderr}`);
    return result.stdout;
  }

  /** A repository with one commit and the named remotes. */
  function repository(folder: string, remotes: Record<string, string> = {}) {
    const path = NodePath.join(run, "repos", folder);
    NodeFS.mkdirSync(path, { recursive: true });
    git(path, "init");
    NodeFS.writeFileSync(NodePath.join(path, "README.md"), "hello\n");
    git(path, "add", "-A");
    git(path, "commit", "-m", "init");
    for (const [remote, url] of Object.entries(remotes)) git(path, "remote", "add", remote, url);
    return path;
  }

  // Where each request came from, named when only one side sends it.
  const lastStep: Record<Kind, string> = { node: "", rust: "" };
  const askedAfter = new WeakMap<ApiRequest, string>();
  const entrySteps = new Map<string, string>();

  // The fake API and what each side asked of it.
  const socketPath = `\\\\.\\pipe\\ocean-${name}-${process.pid}-${Date.now()}`;
  const requests: Record<Kind, ApiRequest[]> = { node: [], rust: [] };
  const apis: Record<Kind, Api> = { node: () => notFound, rust: () => notFound };
  // Each side has its own pipe, so a late request cannot be filed under the other.
  const servers = (["node", "rust"] as const).map((kind) => {
    const server = NodeHttp.createServer((incoming, response) => {
      const chunks: Buffer[] = [];
      incoming.on("data", (chunk: Buffer) => chunks.push(chunk));
      incoming.on("end", () => {
        const request: ApiRequest = {
          method: incoming.method ?? "GET",
          url: incoming.url ?? "/",
          headers: Object.fromEntries(
            HEADERS.flatMap((header) => {
              const value = incoming.headers[header];
              return value === undefined ? [] : [[header, String(value)]];
            }),
          ),
          body: Buffer.concat(chunks).toString(),
        };
        requests[kind].push(request);
        askedAfter.set(request, `after "${lastStep[kind]}" at ${Math.round(process.uptime())}s`);
        const reply = apis[kind](request);
        if (reply.drop === true) {
          response.socket?.destroy();
          return;
        }
        const body = reply.body;
        const answer = () => {
          response.writeHead(reply.status ?? 200, {
            "content-type": typeof body === "string" ? "text/plain" : "application/json",
            ...reply.headers,
          });
          response.end(
            body === undefined ? "" : typeof body === "string" ? body : JSON.stringify(body),
          );
        };
        if (reply.delayMs === undefined) answer();
        else setTimeout(answer, reply.delayMs).unref();
      });
    });
    server.listen(`${socketPath}-${kind}`);
    return server;
  });

  const rulesFile = (kind: Kind) => NodePath.join(run, `gh-rules-${kind}.tsv`);
  /**
   * `[exit code, arguments, output]`; a command with no rule fails. Without
   * `socket`, `gh` names none and the servers use HTTPS.
   */
  function ghRules(rules: ReadonlyArray<readonly [number, string, string]>, socket = true) {
    for (const kind of ["node", "rust"] as const) {
      NodeFS.writeFileSync(
        rulesFile(kind),
        [
          ...rules,
          ...(socket ? [[0, "config get http_unix_socket", `${socketPath}-${kind}`] as const] : []),
        ]
          .map(([code, args, output]) => `${code}\t${args}\t${output.replaceAll("\n", "\\n")}`)
          .join("\n"),
      );
    }
  }

  const callLog = (tool: "gh" | "git", kind: Kind) => NodePath.join(run, `${tool}-${kind}.log`);
  const serverEnv = (kind: Kind, extra: Record<string, string> = {}) => ({
    PATH: `${shim};${process.env.PATH}`,
    // No server under test may reach a real Git host.
    GIT_ALLOW_PROTOCOL: "file",
    GIT_SHIM_REAL: realGit,
    GIT_SHIM_LOG: callLog("git", kind),
    GH_SHIM_LOG: callLog("gh", kind),
    GH_SHIM_RULES: rulesFile(kind),
    ...extra,
  });

  const nodeDb = NodePath.join(run, "node", "userdata", "statev2.sqlite");
  const seedDb = NodePath.join(run, "seed-db", "statev2.sqlite");
  /** Where each server keeps its settings and secrets. */
  const stateDir = (kind: Kind) =>
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");

  /**
   * Creates the projects on a Node server, lets `prepare` write rows, and
   * copies the database for the Rust server.
   */
  async function seed(
    projects: ReadonlyArray<readonly [id: string, folder: string]>,
    prepare: (database: NodeSqlite.DatabaseSync) => void = () => {},
  ) {
    ghRules([]);
    const server = await workspace.start("node", 51_200, [], serverEnv("node"));
    try {
      const socket = await workspace.connect(server);
      for (const [projectId, workspaceRoot] of projects) {
        const reply = await socket.call("projects.mutate", {
          type: "project.create",
          commandId: `seed-${projectId}`,
          projectId,
          title: projectId,
          workspaceRoot,
          defaultModelSelection: null,
          createWorkspaceRootIfMissing: false,
        });
        if ((reply.exit as { _tag?: string } | undefined)?._tag !== "Success") {
          throw new Error(`project.create failed: ${JSON.stringify(reply)}`);
        }
      }
      socket.close();
    } finally {
      await server.stop();
    }
    const database = new NodeSqlite.DatabaseSync(nodeDb);
    prepare(database);
    database.exec("PRAGMA wal_checkpoint(TRUNCATE)");
    database.close();
    NodeFS.mkdirSync(NodePath.dirname(seedDb), { recursive: true });
    NodeFS.copyFileSync(nodeDb, seedDb);
    for (const kind of ["node", "rust"] as const) {
      requests[kind] = [];
      for (const tool of ["gh", "git"] as const)
        NodeFS.rmSync(callLog(tool, kind), { force: true });
    }
  }

  /** Each side writes into its own folders, which differ only in name. */
  const sideless = (text: string) =>
    text.replace(/(work|repos|remotes)([\\/]+)(?:node|rust)\b/g, "$1$2<side>");
  const normalise = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(normalise);
    if (typeof value === "string") {
      return sideless(value)
        .replaceAll(run, "<run>")
        .replaceAll(run.replaceAll("\\", "/"), "<run>")
        .replaceAll(`${socketPath}-node`, "<api>")
        .replaceAll(`${socketPath}-rust`, "<api>");
    }
    if (value === null || typeof value !== "object") return value;
    return Object.fromEntries(
      Object.entries(value as Json)
        .filter(([key]) => key !== "traceId" && key !== "cause")
        .map(([key, item]) => {
          if (key === "streamId") return [key, "<stream>"] as const;
          // Each side paused, and read, at its own moment.
          if ((key === "retryAt" || key === "observedAt") && typeof item === "number") {
            return [key, "<time>"] as const;
          }
          return [key, normalise(item)] as const;
        })
        .toSorted(([a], [b]) => a.localeCompare(b)),
    );
  };

  const nextPort: Record<Kind, number> = { node: 51_210, rust: 51_240 };
  /** Runs the same steps against one server and returns what each gave. */
  async function scenario(
    kind: Kind,
    steps: (context: {
      kind: Kind;
      socket: Awaited<ReturnType<typeof workspace.connect>>;
      reader: () => Promise<Awaited<ReturnType<typeof workspace.connect>>>;
      call: (name: string, tag: string, payload: Json) => Promise<void>;
      /** An HTTP request with the signed-in cookie, or one with only `scopes`. */
      post: (name: string, path: string, payload: Json, scopes?: string[]) => Promise<void>;
      /** A socket signed in with only `scopes`. */
      limited: (scopes: string[]) => Promise<Awaited<ReturnType<typeof workspace.connect>>>;
      record: (name: string, value: unknown) => void;
    }) => Promise<void>,
    env: Record<string, string> = {},
    preparedPath = false,
  ) {
    const results: Array<[string, unknown]> = [];
    const record = (label: string, value: unknown) => {
      lastStep[kind] = label;
      results.push([label, normalise(value)]);
    };
    const extra = kind === "rust" ? ["--db", seedDb] : [];
    const server = await workspace.start(
      kind,
      nextPort[kind]++,
      extra,
      serverEnv(kind, env),
      "127.0.0.1",
      preparedPath,
    );
    try {
      const socket = await workspace.connect(server);
      const outcome = async (on: typeof socket, label: string, tag: string, payload: Json) => {
        const result = workspace.outcomeOf(await on.call(tag, payload), normalise) as {
          failure?: string;
        };
        // A refused payload differs only in its wording.
        record(label, result.failure === "Die" ? { failure: "Die" } : result);
      };
      let reader: typeof socket | undefined;
      const others: Array<typeof socket> = [];
      await steps({
        kind,
        socket,
        record,
        call: (label, tag, payload) => outcome(socket, label, tag, payload),
        limited: async (scopes) => {
          const other = await workspace.connect(
            server,
            await workspace.restrictedCookie(server, scopes),
          );
          others.push(other);
          return other;
        },
        post: async (label, path, payload, scopes) => {
          const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
            method: "POST",
            headers: {
              "content-type": "application/json",
              cookie:
                scopes === undefined
                  ? server.cookie
                  : await workspace.restrictedCookie(server, scopes),
            },
            body: JSON.stringify(payload),
          });
          const text = await response.text();
          let body: unknown = text;
          try {
            body = JSON.parse(text);
          } catch {
            // Not JSON.
          }
          // A refused payload differs only in its wording.
          record(
            label,
            response.status === 400 ? { status: 400 } : { status: response.status, body },
          );
        },
        reader: async () => {
          reader ??= await workspace.connect(
            server,
            await workspace.restrictedCookie(server, ["orchestration:read"]),
          );
          return reader;
        },
      });
      reader?.close();
      for (const other of others) other.close();
      socket.close();
      await workspace.sleep(100);
    } catch (error) {
      record("stopped", String(error).slice(0, 2_000));
    } finally {
      await server.stop();
    }
    return results;
  }

  const lines = (path: string) =>
    NodeFS.existsSync(path) ? NodeFS.readFileSync(path, "utf8").split("\n").filter(Boolean) : [];

  /** The GitHub CLI commands a side ran, without the fake address. */
  const ghCommands = (kind: Kind) =>
    new Set(lines(callLog("gh", kind)).map((line) => sideless(line).replaceAll(run, "<run>")));

  const gitCommands = (kind: Kind) =>
    new Set(
      lines(callLog("git", kind)).map((line) => {
        const call = JSON.parse(line) as { args: string[] };
        return (
          sideless(call.args.join(" "))
            // A background fetch's private folder has a random name.
            .replaceAll(/tmp_objdir-ocean-[A-Za-z0-9]+/g, "tmp_objdir-ocean-<n>")
            .replaceAll(run, "<run>")
            .replaceAll(run.replaceAll("\\", "/"), "<run>")
        );
      }),
    );

  const apiRequests = (kind: Kind) =>
    requests[kind].flatMap((request) => {
      let body: unknown = request.body;
      try {
        body = normalise(JSON.parse(request.body));
      } catch {
        // Not JSON.
      }
      return (graphqlLookups(body) ?? [body]).map((looked) => {
        const entry = JSON.stringify({
          method: request.method,
          url: request.url,
          headers: normalise(request.headers),
          body: looked,
        });
        entrySteps.set(`${kind} ${entry}`, askedAfter.get(request) ?? "");
        return entry;
      });
    });

  /** Prints every step and the commands and requests behind them; exits 1 on a difference. */
  function finish(
    label: string,
    node: Array<[string, unknown]>,
    rust: Array<[string, unknown]>,
    options: {
      /** Commands Rust makes through code this comparison does not cover. */
      readonly known?: ReadonlyArray<readonly [pattern: RegExp, why: string]>;
      /** Steps that answer differently by design; one that stops differing fails. */
      readonly differs?: Readonly<Record<string, string>>;
      /** Names each side chooses itself, such as its own folders. */
      readonly command?: (command: string) => string;
    } = {},
  ) {
    let failed = 0;
    let expectedDifferences = 0;
    for (let index = 0; index < Math.max(node.length, rust.length); index++) {
      const [step, expected] = node[index] ?? ["missing", null];
      const actual = rust[index]?.[1] ?? null;
      const why = options.differs?.[step];
      if (why !== undefined && JSON.stringify(expected) !== JSON.stringify(actual)) {
        expectedDifferences++;
        console.log(`KNOWN DIFFERENCE ${step}: ${why}`);
      } else if (why !== undefined) {
        failed++;
        console.log(`FAIL ${step}\n  expected to differ: ${why}`);
      } else if (JSON.stringify(expected) === JSON.stringify(actual)) {
        console.log(
          workspace.args.includes("--show")
            ? `PASS ${step} ${JSON.stringify(actual)}`
            : `PASS ${step}`,
        );
      } else {
        failed++;
        console.log(
          `FAIL ${step}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
        );
      }
    }
    let differences = 0;
    const known = new Map<string, number>();
    const report = (what: string, entry: string) => {
      const why = options.known?.find(([pattern]) => pattern.test(`${what} ${entry}`))?.[1];
      if (why === undefined) {
        differences++;
        // A long line is cut in a report, so what names the request comes first.
        const asked =
          what === "request"
            ? `${JSON.stringify((JSON.parse(entry) as { body?: { variables?: unknown } }).body?.variables)} ${entrySteps.get(`rust ${entry}`)} `
            : "";
        console.log(`ONLY RUST ${what} ${asked}${entry}`);
      } else {
        known.set(why, (known.get(why) ?? 0) + 1);
      }
    };
    const compare = (what: string, expected: Iterable<string>, actual: Iterable<string>) => {
      const [left, right] = [new Set(expected), new Set(actual)];
      for (const entry of right) if (!left.has(entry)) report(what, entry);
      for (const entry of left) {
        if (!right.has(entry)) console.log(`only node ${what} ${entry}`);
      }
    };
    compare("gh", ghCommands("node"), ghCommands("rust"));
    // Node also reads Git for work of its own, so only what it never runs counts.
    // Rust adds its safety settings to Git calls on purpose; the rest must match.
    const named = options.command ?? ((command: string) => command);
    const nodeGit = new Set([...gitCommands("node")].map(named));
    let hardened = 0;
    let configReads = 0;
    for (const command of [...gitCommands("rust")].map(named)) {
      const plain = SAFETY_EXTRAS.reduce(
        (text, [pattern, replacement]) => text.replace(pattern, replacement),
        command,
      );
      // Compared once the safety settings are off, as Rust puts them on these too.
      if (plain === "-C . var GIT_CONFIG_GLOBAL" || plain === "-C . var GIT_CONFIG_SYSTEM") {
        configReads++;
        continue;
      }
      if (plain !== command) hardened++;
      if (!nodeGit.has(command) && !nodeGit.has(plain)) report("git", plain);
    }
    if (configReads > 0) {
      console.log(
        `KNOWN DIFFERENCE (${configReads}): Rust asks Git where global/system config files live, to know when repository identity must be refreshed`,
      );
    }
    if (hardened > 0) {
      console.log(
        `KNOWN DIFFERENCE (${hardened}): commands carry Rust's Git safety settings or separators`,
      );
    }
    compare("request", apiRequests("node"), apiRequests("rust"));
    for (const [why, count] of known) console.log(`KNOWN DIFFERENCE (${count}): ${why}`);
    console.log(
      `\n${label}: ${node.length - failed - expectedDifferences} passed, ${failed} failed, ` +
        `${expectedDifferences} differ by design. ` +
        `API requests node=${requests.node.length} rust=${requests.rust.length}. ` +
        `Commands or requests only Rust made: ${differences}.`,
    );
    for (const server of servers) server.close();
    NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
    if (failed > 0 || differences > 0) process.exitCode = 1;
  }

  return {
    ...workspace,
    git,
    shim,
    repository,
    seed,
    scenario,
    finish,
    ghRules,
    serverEnv,
    apis,
    requests,
    stateDir,
    normalise,
  };
}
