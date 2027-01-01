#!/usr/bin/env node
// Compare provider.consumeResetCredit across Node and Rust using a fake Codex app-server.
// Checks refusals, outcome handling, and idempotency-key reuse after a failed redemption.
// oxlint-disable effecttsgo/node-builtin-import -- Standalone comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("reset-credit");
const { args, run, start, connect, outcomeOf } = workspace;

const fakeAppServer = NodePath.join(run, "fake-codex-reset.mjs");
NodeFS.writeFileSync(
  fakeAppServer,
  `import * as fs from "node:fs";
import * as readline from "node:readline";
const modeFile = process.env.RESET_MODE_FILE;
const logFile = process.env.RESET_LOG_FILE;
const mode = () => (fs.existsSync(modeFile) ? fs.readFileSync(modeFile, "utf8").trim() : "noCredit");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { codexHome: process.env.CODEX_HOME, userAgent: "fake-codex/1.0.0", platformFamily: process.platform === "win32" ? "windows" : "unix", platformOs: process.platform === "win32" ? "windows" : process.platform } }) + "\\n");
  } else if (msg.method === "account/read") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { account: { type: "chatgpt", email: "fake@example.invalid", planType: "plus" }, requiresOpenaiAuth: false } }) + "\\n");
  } else if (msg.method === "model/list") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { data: [], nextCursor: null } }) + "\\n");
  } else if (msg.method === "skills/list") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { data: [] } }) + "\\n");
  } else if (msg.method === "config/read") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { config: {}, origins: {} } }) + "\\n");
  } else if (msg.method === "configRequirements/read") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { requirements: null } }) + "\\n");
  } else if (msg.method === "account/rateLimits/read") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { rateLimits: { limitId: "codex", primary: { usedPercent: 10, windowDurationMins: 300, resetsAt: 2000000000 } } } }) + "\\n");
  } else if (msg.method === "account/rateLimitResetCredit/consume") {
    const current = mode();
    fs.appendFileSync(logFile, JSON.stringify({ key: msg.params?.idempotencyKey ?? null, mode: current }) + "\\n");
    if (current === "fail") {
      process.stdout.write(JSON.stringify({ id: msg.id, error: { code: -32000, message: "temporary failure" } }) + "\\n");
    } else {
      process.stdout.write(JSON.stringify({ id: msg.id, result: { outcome: current } }) + "\\n");
    }
  } else if (msg.id !== undefined) {
    process.stdout.write(JSON.stringify({ id: msg.id, result: {} }) + "\\n");
  }
});
`,
);

function fakeCodexCmd(name: string, modeFile: string, logFile: string, home: string) {
  const cmd = NodePath.join(run, `${name}.cmd`);
  NodeFS.writeFileSync(
    cmd,
    `@echo off\r\nset "RESET_MODE_FILE=${modeFile}"\r\nset "RESET_LOG_FILE=${logFile}"\r\nset "CODEX_HOME=${home}"\r\nif "%1"=="--version" (echo codex-cli 0.156.1& exit /b 0)\r\nnode "${fakeAppServer}" %*\r\n`,
  );
  return cmd;
}

const cleanError = (reply: unknown) => {
  const record = reply as { error?: Json };
  if (!record?.error) return reply;
  const { cause: _cause, ...rest } = record.error;
  return { ...record, error: rest };
};

async function runSide(kind: Kind) {
  const side = NodePath.join(run, kind);
  const home = NodePath.join(side, "codex-home");
  NodeFS.mkdirSync(home, { recursive: true });
  const modeFile = NodePath.join(side, "mode.txt");
  const logFile = NodePath.join(side, "calls.jsonl");
  const codexBin = fakeCodexCmd(`codex-${kind}`, modeFile, logFile, home);
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  if (kind === "rust") await (await start(kind, 0)).stop();
  NodeFS.mkdirSync(state, { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      enableProviderUpdateChecks: false,
      providerInstances: {
        codex: {
          driver: "codex",
          enabled: true,
          config: { binaryPath: codexBin, homePath: home },
        },
        codexOff: {
          driver: "codex",
          enabled: false,
          config: { binaryPath: codexBin, homePath: home },
        },
        claudeAgent: {
          driver: "claudeAgent",
          enabled: true,
          config: { binaryPath: NodePath.join(run, "missing-claude.cmd") },
        },
        opencode: { driver: "opencode", enabled: false },
        antigravity: { driver: "antigravity", enabled: false },
      },
    }),
  );

  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const socket = await connect(server);
    const call = async (name: string, payload: Json) => {
      steps.push([
        name,
        cleanError(outcomeOf(await socket.call("provider.consumeResetCredit", payload), (v) => v)),
      ]);
    };
    await call("missing", { instanceId: "nobody" });
    await call("disabled", { instanceId: "codexOff" });
    await call("claude unsupported", { instanceId: "claudeAgent" });
    await call("invalid blank", { instanceId: "   " });

    NodeFS.writeFileSync(modeFile, "fail");
    await call("fail once", { instanceId: "codex" });
    NodeFS.writeFileSync(modeFile, "noCredit");
    await call("retry noCredit", { instanceId: "codex" });
    NodeFS.writeFileSync(modeFile, "reset");
    await call("next reset", { instanceId: "codex" });

    const calls = NodeFS.existsSync(logFile)
      ? NodeFS.readFileSync(logFile, "utf8")
          .trim()
          .split("\n")
          .filter(Boolean)
          .map((line) => JSON.parse(line) as { key: string | null; mode: string })
      : [];
    if (
      calls.length !== 3 ||
      typeof calls[0]!.key !== "string" ||
      calls[0]!.key !== calls[1]!.key ||
      calls[2]!.key === calls[1]!.key
    ) {
      steps.push([
        "idempotency reuse",
        {
          count: calls.length,
          sameRetry: calls[0]?.key === calls[1]?.key,
          freshNext: calls[2]?.key !== calls[1]?.key,
        },
      ]);
    } else {
      steps.push(["idempotency reuse", true]);
    }
    socket.close();
    return steps;
  } finally {
    await server.stop();
  }
}

const node = await runSide("node");
const rust = await runSide("rust");
const failed = compareSteps("Reset credit", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
