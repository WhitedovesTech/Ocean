#!/usr/bin/env node
// Compare HTTP entry points and the requested OTLP check against both servers.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone comparison.
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import { openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("http-entrypoints");
const { run, args, restrictedCookie } = workspace;
const receiver = NodeHttp.createServer((request, response) => {
  request.resume();
  request.on("end", () => {
    response.writeHead(request.url === "/reject" ? 403 : 200);
    response.end();
  });
});
await new Promise<void>((resolve) => receiver.listen(0, "127.0.0.1", resolve));
const address = receiver.address();
if (!address || typeof address === "string") throw new Error("No test receiver port");
const url = `http://127.0.0.1:${address.port}`;

async function runSide(kind: Kind) {
  const agent = await openAgent(workspace, kind, { threads: ["main"] });
  const { server } = agent;
  const steps: Array<[string, unknown]> = [];
  try {
    const limited = await restrictedCookie(server, ["terminal:read"]);
    const request = async (
      name: string,
      path: string,
      options: { method?: string; payload?: object; cookie?: string; protocol?: boolean } = {},
    ) => {
      const headers: Record<string, string> = {};
      if (options.cookie !== "none") headers.cookie = options.cookie ?? server.cookie;
      if (options.protocol !== false) headers["x-ocean-orchestration-protocol"] = "2";
      if (options.payload !== undefined) headers["content-type"] = "application/json";
      const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
        method: options.method ?? "GET",
        headers,
        ...(options.payload === undefined ? {} : { body: JSON.stringify(options.payload) }),
      });
      const text = await response.text();
      let body: unknown = text;
      try {
        body = JSON.parse(text);
      } catch {
        /* non-JSON response */
      }
      if (body && typeof body === "object" && !Array.isArray(body)) {
        const record = body as Record<string, unknown>;
        if (typeof record.traceId === "string" && /^[0-9a-f]{32}$/.test(record.traceId)) {
          record.traceId = "<trace>";
        }
      }
      steps.push([name, agent.normalise({ status: response.status, body })]);
    };
    for (const [name, path] of [
      ["transcript", "/api/orchestration/threads/main/transcript"],
      ["bounded", "/api/orchestration/threads/main/bounded"],
      ["projects", "/api/projects"],
    ] as const) {
      await request(name, path);
      await request(`${name} unknown`, path.replace("/main/", "/missing/"), { cookie: limited });
      await request(`${name} unsigned`, path, { cookie: "none" });
    }
    await request("transcript missing", "/api/orchestration/threads/missing/transcript");
    await request("bounded missing", "/api/orchestration/threads/missing/bounded");
    await request(
      "bounded options",
      "/api/orchestration/threads/main/bounded?deferWork=1&deferTurns=1&compactIds=1&compactTurnItems=1&dedupeBodies=1&compactItemBodies=1&historyGap=1&pruneOffWindowMessages=1",
    );
    const project = {
      type: "project.update",
      commandId: "edit",
      projectId: "p1",
      title: "Renamed",
    };
    await request("project mutation forbidden", "/api/projects/mutate", {
      method: "POST",
      payload: project,
      cookie: limited,
    });
    await request("project mutation", "/api/projects/mutate", { method: "POST", payload: project });
    await request("project mutation invalid", "/api/projects/mutate", {
      method: "POST",
      payload: { type: "bad" },
    });
    const preview = { threadId: "main", url: "https://example.invalid/" };
    await request("preview forbidden", "/api/preview/open", {
      method: "POST",
      payload: preview,
      cookie: limited,
    });
    await request("preview invalid", "/api/preview/open", {
      method: "POST",
      payload: { threadId: "main", url: "file:///x" },
    });
    await request("preview missing", "/api/preview/open", {
      method: "POST",
      payload: { ...preview, threadId: "missing" },
    });
    for (const [name, signal, target] of [
      ["traces accepted", "traces", "/ok"],
      ["metrics rejected", "metrics", "/reject"],
      ["logs unreachable", "logs", ":1"],
    ] as const) {
      const endpoint = target === ":1" ? "http://127.0.0.1:1/" : `${url}${target}`;
      const result = await agent.call("server.checkOtlpEndpoint", { signal, url: endpoint });
      const success = result.success as Record<string, unknown> | undefined;
      if (success?._tag === "Accepted") success.latencyMs = 0;
      steps.push([name, agent.normalise(result)]);
    }
    return steps;
  } finally {
    await agent.close();
  }
}
try {
  const node = await runSide("node");
  const rust = await runSide("rust");
  const failed = compareSteps("HTTP entrypoints", node, rust, args.includes("--show"));
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
  if (failed) process.exitCode = 1;
} finally {
  receiver.close();
}
