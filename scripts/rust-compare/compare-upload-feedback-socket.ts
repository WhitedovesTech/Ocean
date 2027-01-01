#!/usr/bin/env node
// Compare provider.uploadFeedback across Node and Rust using fake Codex sessions.
// oxlint-disable effecttsgo/node-builtin-import -- Standalone comparison harness.
import * as NodeFS from "node:fs";
import { openAgent } from "./mcp-agent.ts";
import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("upload-feedback");
const { args, run } = workspace;

async function runSide(kind: Kind) {
  const agent = await openAgent(workspace, kind, { threads: ["main"] });
  const steps: Array<[string, unknown]> = [];
  try {
    const call = async (name: string, payload: Json) => {
      steps.push([name, agent.normalise(await agent.call("provider.uploadFeedback", payload))]);
    };
    await call("invalid blank", { threadId: "   " });
    await call("no session thread", { threadId: "missing" });
    await call("live codex upload", { threadId: "main", reason: "slow response" });
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await runSide("node");
const rust = await runSide("rust");
const failed = compareSteps("Upload feedback", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
