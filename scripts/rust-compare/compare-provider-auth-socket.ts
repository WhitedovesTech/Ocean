#!/usr/bin/env node
// Signs stand-in Codex and Claude instances in and out through both servers,
// and compares every reply, every state two clients were sent, and what the
// programs were asked. Nothing reaches a real provider or account.
//
//   node scripts/rust-compare/compare-provider-auth-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder> --fake <fake_cli.exe>
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { args, run, start, connect, outcomeOf, restrictedCookie, sleep, project } =
  openWorkspace("provider-auth");
const fakeBin = args[args.indexOf("--fake") + 1];
if (!args.includes("--fake") || fakeBin === undefined)
  throw new Error("Pass --fake <fake_cli.exe>");

const initialize = {
  result: {
    userAgent: "codex/0.130.0",
    codexHome: "C:/fake-codex-home",
    platformFamily: "windows",
    platformOs: "windows",
  },
};
const completed = (success: boolean, error: string | null = null) => ({
  method: "account/login/completed",
  params: { loginId: "login-1", success, error },
  afterMs: 1_500,
});
const codex = (replies: Json, notify: Json = {}) => ({
  driver: "codex",
  scenario: {
    version: "0.130.0",
    replies: {
      initialize,
      "account/read": { result: { account: { type: "apiKey" }, requiresOpenaiAuth: false } },
      "account/login/cancel": { result: { status: "canceled" } },
      "account/logout": { result: {} },
      ...replies,
    },
    notify,
  },
});
const device = {
  result: {
    type: "chatgptDeviceCode",
    loginId: "login-1",
    verificationUrl: "https://auth.openai.example/device",
    userCode: " ABCD-1234 ",
  },
};
const LINK = "https://claude.ai/oauth/authorize?code=true&state=fake";
const claude = (auth: Json) => ({ driver: "claudeAgent", scenario: { version: "2.1.300", auth } });
const login = (more: Json = {}) => ({
  print: ["Opening your browser.", `If it did not open, visit: ${LINK}.`, "Paste the code:"],
  readCode: true,
  signs: true,
  ...more,
});

const emptyHome = NodePath.join(run, "empty-home");
NodeFS.mkdirSync(emptyHome, { recursive: true });
/** The runtime's home and app data are empty folders; Node needs itself on PATH. */
const antigravityEnvironment = Object.entries({
  PATH: NodePath.dirname(process.execPath),
  USERPROFILE: emptyHome,
  LOCALAPPDATA: emptyHome,
  HOME: emptyHome,
}).map(([name, value]) => ({ name, value, sensitive: false }));

/** The redirect the browser flow is sent back to; this script answers it. */
const delivered: string[] = [];
const loopback = NodeHttp.createServer((request, response) => {
  delivered.push(request.url ?? "");
  response.end("ok");
});
await new Promise<void>((resolve) => loopback.listen(0, "127.0.0.1", resolve));
const redirectPort = (loopback.address() as { port: number }).port;
const redirect = `http://127.0.0.1:${redirectPort}/`;
const googleLink = (path: string, back: string) =>
  `https://accounts.google.com${path}?response_type=code&state=s1&redirect_uri=${encodeURIComponent(back)}`;
const codeLink = googleLink("/o/oauth2/auth", "https://antigravity.google/oauth-callback");
const browserLink = googleLink("/o/oauth2/v2/auth", redirect);

const select = (id: string, category: string, currentValue: string, values: string[]) => ({
  id,
  name: id.toUpperCase(),
  category,
  type: "select",
  currentValue,
  options: values.map((value) => ({ value, name: value.toUpperCase() })),
});
const modelOptions = (model: string) => [
  select("model", "model", model, ["gemini-a", "gemini-b"]),
  ...(model === "gemini-a" ? [select("thinking", "thought_level", "low", ["low", "high"])] : []),
];
const acp = (change: Json = {}) => ({
  initialize: {
    result: {
      protocolVersion: 1,
      agentInfo: { name: "antigravity-acp", title: "Google Antigravity", version: "1.5.30" },
      agentCapabilities: {
        loadSession: true,
        promptCapabilities: { image: true, audio: true, embeddedContext: true },
        sessionCapabilities: { resume: {} },
        auth: { logout: {} },
      },
      authMethods: [
        { id: "oauth-personal", name: "Google" },
        { id: "gemini-api-key", name: "Key" },
        { id: "oauth-business", name: "Enterprise" },
      ],
    },
  },
  authenticate: { result: {} },
  "session/new": {
    result: {
      sessionId: "session-1",
      configOptions: modelOptions("gemini-a"),
      modes: {
        currentModeId: "default",
        availableModes: [
          { id: "default", name: "Default" },
          { id: "auto", name: "Auto" },
        ],
      },
    },
  },
  "session/set_config_option": {
    values: {
      "gemini-a": { result: { configOptions: modelOptions("gemini-a") } },
      "gemini-b": { result: { configOptions: modelOptions("gemini-b") } },
    },
  },
  logout: { result: {} },
  ...change,
});
const agy = (config: Json, replies: Json, auth: Json = {}) => ({
  driver: "antigravity",
  config,
  scenario: { version: "1.5.30", replies, auth },
});
const agyLogin = (more: Json = {}) => ({
  login: { print: ["Sign in:", codeLink], readCode: true, signs: true, ...more },
});

const instances: Record<string, { driver: string; scenario: Json; config?: Json }> = {
  agyGoogle: agy({}, acp(), agyLogin()),
  agyLoginFails: agy({}, acp(), agyLogin({ exit: 1, signs: false })),
  agyBadLink: agy({}, acp(), agyLogin({ print: ["https://accounts.google.com/nope"] })),
  agyKey: agy({ authMethod: "gemini-api-key", apiKey: "made-up" }, acp()),
  agyKeyRefused: agy(
    { authMethod: "gemini-api-key", apiKey: "made-up" },
    acp({ authenticate: { error: { code: -32602, message: "bad key" } } }),
  ),
  agyBrowser: agy(
    { authMethod: "oauth-business", gcpProject: "p", gcpLocation: "l" },
    acp({
      authenticate: {
        result: {},
        stderr: `__OCEAN_ANTIGRAVITY_AUTH_URL__${JSON.stringify(browserLink)}`,
        delayMs: 3_000,
      },
    }),
  ),
  device: codex({ "account/login/start": device }, { "account/login/start": completed(true) }),
  browser: codex(
    {
      "account/login/start": {
        result: { type: "chatgpt", loginId: "login-1", authUrl: "https://auth.openai.example/a" },
      },
    },
    { "account/login/start": completed(false, "the person closed the page") },
  ),
  key: codex({ "account/login/start": { result: { type: "apiKey" } } }),
  refused: codex({
    "account/login/start": {
      error: { code: -32603, message: "device code request failed with status 403 Forbidden" },
    },
  }),
  badLink: codex({
    "account/login/start": { result: { ...device.result, verificationUrl: "file:///etc" } },
  }),
  waiting: codex({ "account/login/start": device }),
  claude: claude({ login: login(), status: {}, logout: {} }),
  claudeFails: claude({ login: login({ exit: 1, signs: false }), status: {} }),
  claudeUnsigned: claude({ login: login({ signs: false }), status: {} }),
  claudeNoLink: claude({ login: { print: ["no link here"], exit: 0 }, status: {} }),
  claudeLogoutFails: claude({ logout: { exit: 1 } }),
};

const programNames: Record<string, string> = {
  codex: "codex.exe",
  claudeAgent: "claude.exe",
  antigravity: "agy.exe",
};
const program = (id: string) =>
  NodePath.join(run, "fakes", id, programNames[instances[id]!.driver]!);
const beside = (id: string, suffix: string) => program(id).replace(/exe$/, suffix);
for (const [id, instance] of Object.entries(instances)) {
  NodeFS.mkdirSync(NodePath.dirname(program(id)), { recursive: true });
  NodeFS.copyFileSync(fakeBin, program(id));
  NodeFS.writeFileSync(beside(id, "scenario.json"), JSON.stringify(instance.scenario));
}

// Disabled, so no status check runs the programs: only signing in does.
const settings = {
  enableProviderUpdateChecks: false,
  providerInstances: Object.fromEntries(
    Object.entries(instances).map(([id, instance]) => [
      id,
      {
        driver: instance.driver,
        // Antigravity publishes a sign-in only for an instance that is on.
        enabled: instance.driver === "antigravity",
        ...(instance.driver === "antigravity" ? { environment: antigravityEnvironment } : {}),
        config: { ...instance.config, binaryPath: program(id) },
      },
    ]),
  ),
};

const stateOf = (kind: Kind) =>
  NodePath.join(run, kind === "node" ? NodePath.join("node", "userdata") : "rust-state");

/** Ids are numbered as they appear; times, folders and request ids are the run's own. */
function normaliser(kind: Kind) {
  const ids = new Map<string, string>();
  const state = stateOf(kind);
  return (value: unknown): unknown => {
    const text = JSON.stringify(value) ?? "null";
    return JSON.parse(
      text
        .split(JSON.stringify(state).slice(1, -1))
        .join("<state>")
        .replace(/ocean-claude-login-[A-Za-z0-9-]+/g, "ocean-claude-login-<n>")
        .replace(/ocean-antigravity-(login|setup)-[A-Za-z0-9-]+/g, "ocean-antigravity-$1-<n>")
        // Each server answers for the runtime's browser with its own program.
        .replace(/"BROWSER":"(?:[^"\\]|\\.)*"/g, '"BROWSER":"<browser>"')
        .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z/g, "<time>")
        .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) => {
          if (!ids.has(id)) ids.set(id, `<id-${ids.size + 1}>`);
          return ids.get(id)!;
        }),
    );
  };
}

/** What each program was started with and told, without request ids. */
function journal(id: string): unknown[] {
  const file = beside(id, "log.jsonl");
  if (!NodeFS.existsSync(file)) return [];
  const lines = NodeFS.readFileSync(file, "utf8")
    .split("\n")
    .filter((line) => line.length > 0)
    .map((line) => {
      const entry = JSON.parse(line) as { in?: Json };
      if (!entry.in) return entry;
      // Request and trace ids are the run's own.
      const { id: _id, traceId: _trace, spanId: _span, sampled: _sampled, ...rest } = entry.in;
      return { in: rest };
    });
  NodeFS.rmSync(file);
  NodeFS.rmSync(beside(id, "signed-in"), { force: true });
  return lines;
}

async function see(kind: Kind): Promise<Record<string, unknown>> {
  const state = stateOf(kind);
  // The Rust server makes its state folder itself and refuses one it did not.
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(NodePath.join(state, "settings.json"), JSON.stringify(settings));
  const server = await start(kind, 0);
  const seen: Record<string, unknown> = {};
  const normalise = normaliser(kind);
  try {
    const first = await connect(server);
    // Another session, as a second device of the same person would have.
    const second = await connect(
      server,
      await restrictedCookie(server, ["orchestration:read", "providers:manage"]),
    );

    const streams = new Map<string, number>();
    const call = async (name: string, method: string, payload: Json) => {
      const reply = await first.call(`provider.auth.${method}`, payload);
      seen[name] = normalise(outcomeOf(reply, (value) => value));
      return reply;
    };
    const states = (id: string) => first.events(streams.get(id)!) as Array<Json>;
    const watch = async (id: string) => {
      streams.set(id, first.send("provider.auth.subscribe", { instanceId: id }));
      await first.until(streams.get(id)!, (queue) => queue.length > 0, `${id} state`);
    };
    const reach = async (id: string, ...phases: string[]) => {
      await first.until(
        streams.get(id)!,
        (queue) => phases.includes(String(queue.at(-1)?.phase)),
        `${id} ${phases.join(" or ")}`,
      );
    };
    const begin = async (id: string, more: Json = {}) => {
      await watch(id);
      return call(`${id}: start`, "start", { instanceId: id, ...more });
    };
    const flowId = (id: string) => String(states(id).at(-1)!.flowId);
    const interaction = (id: string) => (states(id).at(-1)!.interaction as Json).id as string;
    const finished = async (id: string) => {
      await reach(id, "succeeded", "failed");
      // Time for a state too many to arrive.
      await sleep(300);
      seen[`${id}: states`] = normalise(states(id));
      seen[`${id}: program`] = normalise(journal(id));
    };

    await begin("device", { callbackMode: "client" });
    await finished("device");
    await call("device: signs out", "logout", { instanceId: "device" });
    await sleep(300);
    seen["device: after signing out"] = normalise([states("device").at(-1), journal("device")]);

    await begin("browser", { callbackMode: "server" });
    await finished("browser");

    await begin("key", { methodId: "apiKey" });
    await reach("key", "waiting");
    const answer = (name: string, values: Json, interactionId = interaction("key")) =>
      call(name, "respond", {
        instanceId: "key",
        flowId: flowId("key"),
        interactionId,
        response: { type: "credentials", values },
      });
    await answer("key: empty", { apiKey: "  " });
    await answer("key: another question", { apiKey: "made-up" }, "other");
    await call("key: a browser answer", "respond", {
      instanceId: "key",
      flowId: flowId("key"),
      interactionId: interaction("key"),
      response: { type: "browser", action: "accept" },
    });
    await answer("key: answered", { apiKey: " made-up-key " });
    await finished("key");

    await begin("refused", {});
    await finished("refused");
    await begin("badLink", {});
    await finished("badLink");

    await begin("waiting", {});
    await reach("waiting", "waiting");
    const watched = second.send("provider.auth.subscribe", { instanceId: "waiting" });
    await second.until(watched, (queue) => queue.length > 0, "the other client's state");
    const theirs = async (name: string, method: string, payload: Json) => {
      seen[name] = normalise(
        outcomeOf(await second.call(`provider.auth.${method}`, payload), (value) => value),
      );
    };
    await theirs("waiting: other client starts", "start", { instanceId: "waiting" });
    await theirs("waiting: other client cancels", "cancel", {
      instanceId: "waiting",
      flowId: flowId("waiting"),
    });
    await call("waiting: starting again", "start", { instanceId: "waiting" });
    await call("waiting: cancel another", "cancel", { instanceId: "waiting", flowId: "other" });
    await call("waiting: redirect", "complete", {
      instanceId: "waiting",
      flowId: flowId("waiting"),
      callbackUrl: "https://example.com/back",
    });
    await call("waiting: cancel", "cancel", { instanceId: "waiting", flowId: flowId("waiting") });
    await sleep(1_000);
    seen["waiting: states"] = normalise(states("waiting"));
    seen["waiting: other client"] = normalise(second.events(watched));
    seen["waiting: program"] = normalise(journal("waiting"));

    await begin("claude", {});
    await reach("claude", "waiting");
    const paste = (name: string, callbackUrl: string) =>
      call(name, "complete", { instanceId: "claude", flowId: flowId("claude"), callbackUrl });
    await paste("claude: spaced code", "two words");
    const pasted = flowId("claude");
    await paste("claude: code", " the-code#state ");
    await call("claude: code twice", "complete", {
      instanceId: "claude",
      flowId: pasted,
      callbackUrl: "again",
    });
    await finished("claude");
    await call("claude: signs out", "logout", { instanceId: "claude" });
    await sleep(300);
    seen["claude: after signing out"] = normalise([states("claude").at(-1), journal("claude")]);

    for (const id of ["claudeFails", "claudeUnsigned"]) {
      await begin(id, { methodId: "console" });
      await reach(id, "waiting");
      await call(`${id}: code`, "complete", {
        instanceId: id,
        flowId: flowId(id),
        callbackUrl: "code",
      });
      await finished(id);
    }
    await begin("claudeNoLink", { methodId: "sso" });
    await finished("claudeNoLink");
    await watch("claudeLogoutFails");
    await call("claudeLogoutFails: signs out", "logout", { instanceId: "claudeLogoutFails" });
    await sleep(500);
    seen["claudeLogoutFails: states"] = normalise(states("claudeLogoutFails"));
    seen["claudeLogoutFails: program"] = normalise(journal("claudeLogoutFails"));

    /** The row's account and models, once the sign-in has been published. */
    const config = first.send("subscribeServerConfig", {});
    const row = async (id: string) => {
      await sleep(1_500);
      const rows = first
        .events(config)
        .flatMap((event) =>
          event.type === "providerStatuses"
            ? [(event.payload as { providers: Json[] }).providers]
            : event.type === "snapshot"
              ? [(event.config as { providers: Json[] }).providers]
              : [],
        )
        .at(-1);
      const found = rows?.find((provider) => provider.instanceId === id) ?? {};
      return normalise({ ...found, checkedAt: undefined, versionAdvisory: undefined });
    };
    const agyJournal = (id: string) => journal(id);

    await begin("agyGoogle", {});
    await reach("agyGoogle", "waiting");
    const code = (name: string, id: string, value: string) =>
      call(name, "respond", {
        instanceId: id,
        flowId: flowId(id),
        interactionId: interaction(id),
        response: { type: "credentials", values: { code: value } },
      });
    await code("agyGoogle: not a code", "agyGoogle", "two words");
    await code("agyGoogle: code", "agyGoogle", " 4/made-up ");
    await reach("agyGoogle", "succeeded", "failed");
    await sleep(300);
    seen["agyGoogle: states"] = normalise(states("agyGoogle"));
    seen["agyGoogle: row"] = await row("agyGoogle");
    seen["agyGoogle: program"] = normalise(agyJournal("agyGoogle"));
    await call("agyGoogle: signs out", "logout", { instanceId: "agyGoogle" });
    await sleep(300);
    seen["agyGoogle: after signing out"] = normalise([states("agyGoogle").at(-1)]);
    seen["agyGoogle: signed-out row"] = await row("agyGoogle");
    seen["agyGoogle: sign-out program"] = normalise(agyJournal("agyGoogle"));

    await begin("agyLoginFails", {});
    await reach("agyLoginFails", "waiting");
    await code("agyLoginFails: code", "agyLoginFails", "made-up");
    await finished("agyLoginFails");
    await begin("agyBadLink", {});
    await finished("agyBadLink");

    await begin("agyKey", {});
    await finished("agyKey");
    seen["agyKey: row"] = await row("agyKey");
    journal("agyKey");

    // `/logout` typed in a chat signs the instance out.
    await first.call("projects.mutate", {
      type: "project.create",
      commandId: "logout-project",
      projectId: "logout",
      title: "logout",
      workspaceRoot: project,
    });
    await first.call("orchestration.launchThread", {
      commandId: "logout-launch",
      threadId: "logout",
      projectId: "logout",
      title: "Sign out",
      modelSelection: { instanceId: "agyKey", model: "gemini-a" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
      initialMessage: { messageId: "logout-message", text: "/logout", attachments: [] },
    });
    const chat = async () => {
      for (let tries = 0; tries < 100; tries += 1) {
        const reply = outcomeOf(
          await first.call("orchestration.getThreadProjection", { threadId: "logout" }),
          (value) => value,
        ) as { success?: { runs: Json[]; turnItems: Json[] } };
        const status = reply.success?.runs[0]?.status;
        if (status === "completed" || status === "failed") {
          return {
            status,
            items: reply.success!.turnItems.map(({ type, status, title, output, failure }) => ({
              type,
              status,
              title,
              output,
              failure,
            })),
          };
        }
        await sleep(200);
      }
      return "did not end";
    };
    seen["chat /logout: chat"] = normalise(await chat());
    seen["chat /logout: row"] = await row("agyKey");
    seen["chat /logout: program"] = normalise(journal("agyKey"));
    await begin("agyKeyRefused", {});
    await finished("agyKeyRefused");

    await begin("agyBrowser", {});
    await reach("agyBrowser", "waiting");
    const back = (name: string, url: string) =>
      call(name, "complete", {
        instanceId: "agyBrowser",
        flowId: flowId("agyBrowser"),
        callbackUrl: url,
      });
    await back("agyBrowser: another sign-in's redirect", `${redirect}?state=other&code=c`);
    await back("agyBrowser: redirect", `${redirect}?state=s1&code=c`);
    await finished("agyBrowser");
    seen["agyBrowser: delivered"] = delivered.splice(0);

    await call("no such instance", "start", { instanceId: "absent" });
    await call("unknown method", "start", { instanceId: "device", methodId: "magic" });
    await sleep(500);
    await call("remove a method", "removeMethod", { instanceId: "device", methodId: "apiKey" });
    await call("payload refused", "start", { instanceId: "device", callbackMode: "elsewhere" });
    const absent = first.send("provider.auth.subscribe", { instanceId: "absent" });
    await first.until(absent, (queue) => queue.length > 0, "absent stream");
    seen["watch no such instance"] = normalise(
      outcomeOf(first.events(absent)[0] as Json, (value) => value),
    );
    first.close();
    second.close();
    return seen;
  } finally {
    await server.stop();
  }
}

/** Where two recordings first differ. */
function firstDifference(path: string, node: unknown, rust: unknown): string {
  if (Array.isArray(node) && Array.isArray(rust) && node.length !== rust.length) {
    const same = (left: unknown, right: unknown) => {
      try {
        NodeAssert.deepStrictEqual(right, left);
        return true;
      } catch {
        return false;
      }
    };
    const index = node.findIndex((item, i) => !same(item, rust[i]));
    const at = index === -1 ? node.length : index;
    return `${path}: node has ${node.length}, rust ${rust.length}; ${firstDifference(`${path}[${at}]`, node[at], rust[at])}`;
  }
  if (node !== null && rust !== null && typeof node === "object" && typeof rust === "object") {
    for (const key of new Set([...Object.keys(node), ...Object.keys(rust)])) {
      const left: unknown = (node as Json)[key];
      const right: unknown = (rust as Json)[key];
      try {
        NodeAssert.deepStrictEqual(right, left);
      } catch {
        return firstDifference(`${path}.${key}`, left, right);
      }
    }
  }
  return `${path}: node=${JSON.stringify(node)} rust=${JSON.stringify(rust)}`;
}

const node = await see("node");
const rust = await see("rust");
NodeFS.writeFileSync(NodePath.join(run, "seen.json"), JSON.stringify({ node, rust }, null, 1));
let passed = 0;
let failed = 0;
for (const name of new Set([...Object.keys(node), ...Object.keys(rust)])) {
  try {
    NodeAssert.deepStrictEqual(rust[name], node[name]);
    passed += 1;
  } catch {
    failed += 1;
    console.log(`DIFFER  ${name}\n  ${firstDifference("", node[name], rust[name])}`);
  }
}
console.log(`Provider sign-in socket comparison: ${passed} passed, ${failed} failed.`);
loopback.close();
process.exitCode = failed === 0 ? 0 : 1;
