#!/usr/bin/env node
// Compare agentSessions.scan and agentSessions.import across Node and Rust
// using isolated fake Claude/Codex homes only (never real user homes).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date -- Standalone comparison.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("agent-sessions");
const { args, run, start, connect, outcomeOf, project } = workspace;

const CLAUDE_SESSION_ID = "11111111-2222-4333-8444-555555555555";
const CODEX_SESSION_ID = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const CODEX_SUBAGENT_ID = "99999999-8888-4777-8666-555555555555";
const CLAUDE_OTHER_ID = "22222222-3333-4444-8555-666666666666";
const CLAUDE_SYNTH_ID = "33333333-4444-4555-8666-777777777777";
const CLAUDE_BROKEN_ID = "44444444-5555-4666-8777-888888888888";

function writeFakeHomes(root: string, mainProject: string, otherProject: string) {
  const claudeHome = NodePath.join(root, "fake-claude");
  const codexHome = NodePath.join(root, "fake-codex");
  const claudeProjDir = NodePath.join(claudeHome, "projects", "main-proj");
  const claudeOtherDir = NodePath.join(claudeHome, "projects", "other-proj");
  const codexDayDir = NodePath.join(codexHome, "sessions", "2026", "12", "30");
  NodeFS.mkdirSync(claudeProjDir, { recursive: true });
  NodeFS.mkdirSync(claudeOtherDir, { recursive: true });
  NodeFS.mkdirSync(codexDayDir, { recursive: true });

  const ts = new Date(Date.now() - 60_000).toISOString();
  const ts2 = new Date(Date.now() - 30_000).toISOString();

  // Valid Claude session for main project.
  NodeFS.writeFileSync(
    NodePath.join(claudeProjDir, `${CLAUDE_SESSION_ID}.jsonl`),
    [
      JSON.stringify({
        type: "user",
        cwd: mainProject,
        sessionId: CLAUDE_SESSION_ID,
        timestamp: ts,
        message: { role: "user", content: "Explain the parser logic" },
      }),
      JSON.stringify({
        type: "assistant",
        cwd: mainProject,
        sessionId: CLAUDE_SESSION_ID,
        timestamp: ts2,
        message: {
          role: "assistant",
          model: "claude-opus-5-6",
          content: [{ type: "text", text: "The parser streams lines with bounded memory." }],
        },
      }),
      JSON.stringify({
        type: "summary",
        aiTitle: "Parser explanation",
        sessionId: CLAUDE_SESSION_ID,
      }),
    ].join("\n") + "\n",
  );

  // Synthetic-only Claude error session (must be skipped).
  NodeFS.writeFileSync(
    NodePath.join(claudeProjDir, `${CLAUDE_SYNTH_ID}.jsonl`),
    [
      JSON.stringify({
        type: "user",
        cwd: mainProject,
        sessionId: CLAUDE_SYNTH_ID,
        timestamp: ts,
        message: { role: "user", content: "hello" },
      }),
      JSON.stringify({
        type: "assistant",
        cwd: mainProject,
        sessionId: CLAUDE_SYNTH_ID,
        timestamp: ts2,
        message: { role: "assistant", model: "<synthetic>", content: "Invalid API key" },
      }),
    ].join("\n") + "\n",
  );

  // Broken + half-written Claude session (valid first pair, corrupt middle line, truncated EOF).
  NodeFS.writeFileSync(
    NodePath.join(claudeProjDir, `${CLAUDE_BROKEN_ID}.jsonl`),
    [
      JSON.stringify({
        type: "user",
        cwd: mainProject,
        sessionId: CLAUDE_BROKEN_ID,
        timestamp: ts,
        message: { role: "user", content: "Recover after crash" },
      }),
      "{broken json line",
      JSON.stringify({
        type: "assistant",
        cwd: mainProject,
        sessionId: CLAUDE_BROKEN_ID,
        timestamp: ts2,
        message: { role: "assistant", model: "claude-opus-5-6", content: "Recovered cleanly." },
      }),
      '{"type":"assistant","cwd":"' + mainProject.replaceAll("\\", "\\\\") + '","mess',
    ].join("\n"),
  );

  // Valid Claude session for unimported project.
  NodeFS.writeFileSync(
    NodePath.join(claudeOtherDir, `${CLAUDE_OTHER_ID}.jsonl`),
    [
      JSON.stringify({
        type: "user",
        cwd: otherProject,
        sessionId: CLAUDE_OTHER_ID,
        timestamp: ts,
        message: { role: "user", content: "Other repo question" },
      }),
      JSON.stringify({
        type: "assistant",
        cwd: otherProject,
        sessionId: CLAUDE_OTHER_ID,
        timestamp: ts2,
        message: { role: "assistant", model: "claude-opus-5-6", content: "Other repo answer" },
      }),
    ].join("\n") + "\n",
  );

  // Valid Codex rollout for main project (with duplicate response_item user message).
  NodeFS.writeFileSync(
    NodePath.join(codexDayDir, `rollout-2026-12-30T10-00-00-${CODEX_SESSION_ID}.jsonl`),
    [
      JSON.stringify({
        type: "session_meta",
        timestamp: ts,
        payload: { id: CODEX_SESSION_ID, cwd: mainProject },
      }),
      JSON.stringify({
        type: "turn_context",
        timestamp: ts,
        payload: { model: "gpt-6.3-astra" },
      }),
      JSON.stringify({
        type: "event_msg",
        timestamp: ts,
        payload: { type: "user_message", message: "Check build script" },
      }),
      JSON.stringify({
        type: "response_item",
        timestamp: ts,
        payload: {
          type: "message",
          role: "user",
          content: [{ type: "input_text", text: "Check build script" }],
        },
      }),
      JSON.stringify({
        type: "response_item",
        timestamp: ts2,
        payload: {
          type: "message",
          role: "assistant",
          content: [{ type: "output_text", text: "Build script uses CARGO_BUILD_JOBS=2." }],
        },
      }),
    ].join("\n") + "\n",
  );

  // Subagent Codex rollout (must be excluded by scan).
  NodeFS.writeFileSync(
    NodePath.join(codexDayDir, `rollout-2026-12-30T10-05-00-${CODEX_SUBAGENT_ID}.jsonl`),
    [
      JSON.stringify({
        type: "session_meta",
        timestamp: ts,
        payload: { id: CODEX_SUBAGENT_ID, cwd: mainProject, source: { subagent: {} } },
      }),
      JSON.stringify({
        type: "event_msg",
        timestamp: ts,
        payload: { type: "user_message", message: "Subagent work" },
      }),
    ].join("\n") + "\n",
  );

  // Codex session_index.jsonl rename.
  NodeFS.writeFileSync(
    NodePath.join(codexHome, "session_index.jsonl"),
    JSON.stringify({ id: CODEX_SESSION_ID, thread_name: "Build script review" }) + "\n",
  );

  return { claudeHome, codexHome };
}

function snapshotTree(dir: string): Record<string, string> {
  const out: Record<string, string> = {};
  const walk = (cur: string) => {
    for (const entry of NodeFS.readdirSync(cur, { withFileTypes: true }).toSorted((a, b) =>
      a.name.localeCompare(b.name),
    )) {
      const full = NodePath.join(cur, entry.name);
      if (entry.isDirectory()) walk(full);
      else
        out[NodePath.relative(dir, full).replaceAll("\\", "/")] = NodeFS.readFileSync(full, "utf8");
    }
  };
  walk(dir);
  return out;
}

const otherProject = NodePath.join(run, "other-project");
NodeFS.mkdirSync(otherProject, { recursive: true });

async function runSide(kind: Kind) {
  const sideRoot = NodePath.join(run, `homes-${kind}`);
  const { claudeHome, codexHome } = writeFakeHomes(sideRoot, project, otherProject);
  const beforeClaude = snapshotTree(claudeHome);
  const beforeCodex = snapshotTree(codexHome);

  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  await (await start(kind, 0)).stop();
  const settingsPath = NodePath.join(state, "settings.json");
  const settings = NodeFS.existsSync(settingsPath)
    ? (JSON.parse(NodeFS.readFileSync(settingsPath, "utf8")) as Record<string, unknown>)
    : {};
  settings.providerInstances = {
    claudeAgent: { driver: "claudeAgent", enabled: true, config: { homePath: claudeHome } },
    codex: { driver: "codex", enabled: true, config: { homePath: codexHome } },
  };
  NodeFS.writeFileSync(settingsPath, JSON.stringify(settings, null, 2));

  const server = await start(kind, 0);
  const client = await connect(server);
  const steps: Array<[string, unknown]> = [];
  const norm = (p: string) => p.replaceAll("\\", "/").toLowerCase();
  const mainNorm = norm(project);
  const otherNorm = norm(otherProject);
  const labelPath = (p: string) =>
    norm(p) === mainNorm ? "<main>" : norm(p) === otherNorm ? "<other>" : p;

  try {
    const projectId = "p1";
    const created = outcomeOf(
      await client.call("projects.mutate", {
        type: "project.create",
        commandId: "create-p1",
        projectId,
        title: "Main Project",
        workspaceRoot: project,
        defaultModelSelection: { instanceId: "codex", model: "gpt-6.3-astra" },
        createdAt: new Date().toISOString(),
      }),
      (v) => v,
    ) as { success?: unknown; error?: unknown };
    steps.push(["project created", { ok: "success" in created }]);

    const scan = outcomeOf(await client.call("agentSessions.scan", {}), (v) => v) as {
      success?: {
        candidates?: Array<{
          path: string;
          sources: string[];
          threadCount: number;
          alreadyImported: boolean;
          projectId?: string;
        }>;
      };
    };
    steps.push([
      "scan",
      {
        ok: "success" in scan,
        candidates: (scan.success?.candidates ?? [])
          .map((c) => ({
            path: labelPath(c.path),
            sources: [...c.sources].toSorted(),
            threadCount: c.threadCount,
            alreadyImported: c.alreadyImported,
            hasProjectId: typeof c.projectId === "string" && c.projectId.length > 0,
          }))
          .toSorted((a, b) => a.path.localeCompare(b.path)),
      },
    ]);

    const missing = outcomeOf(
      await client.call("agentSessions.import", { projectId: "missing-proj" }),
      (v) => v,
    ) as { success?: unknown; error?: { _tag?: string } };
    steps.push([
      "import missing project",
      { ok: "success" in missing, tag: missing.error?._tag ?? null },
    ]);

    const changed = outcomeOf(
      await client.call("agentSessions.import", {
        projectId,
        expectedWorkspaceRoot: otherProject,
      }),
      (v) => v,
    ) as { success?: unknown; error?: { _tag?: string } };
    steps.push([
      "import changed root",
      { ok: "success" in changed, tag: changed.error?._tag ?? null },
    ]);

    const first = outcomeOf(
      await client.call("agentSessions.import", {
        projectId,
        expectedWorkspaceRoot: project,
      }),
      (v) => v,
    ) as { success?: unknown };
    steps.push(["import first", { ok: "success" in first, value: first.success ?? null }]);

    const second = outcomeOf(
      await client.call("agentSessions.import", {
        projectId,
        expectedWorkspaceRoot: project,
      }),
      (v) => v,
    ) as { success?: unknown };
    steps.push([
      "import second (idempotent)",
      { ok: "success" in second, value: second.success ?? null },
    ]);

    const homesUnchanged =
      JSON.stringify(beforeClaude) === JSON.stringify(snapshotTree(claudeHome)) &&
      JSON.stringify(beforeCodex) === JSON.stringify(snapshotTree(codexHome));
    steps.push(["homes untouched", { unchanged: homesUnchanged }]);

    return { steps, dbPath: NodePath.join(state, "statev2.sqlite") };
  } finally {
    client.close();
    await server.stop();
  }
}

const nodeRun = await runSide("node");
const rustRun = await runSide("rust");
const readImported = (dbPath: string) => {
  const db = new NodeSqlite.DatabaseSync(dbPath, { readOnly: true });
  try {
    const rows = db
      .prepare(
        "SELECT thread_id, title, payload_json FROM orchestration_v2_projection_threads WHERE thread_id LIKE 'import:%' ORDER BY thread_id ASC",
      )
      .all() as Array<{ thread_id: string; title: string; payload_json: string }>;
    const msgCount = (tid: string) =>
      (
        db
          .prepare(
            "SELECT COUNT(*) AS c FROM orchestration_v2_projection_messages WHERE thread_id = ?",
          )
          .get(tid) as { c: number }
      ).c;
    return rows.map((r) => {
      const p = JSON.parse(r.payload_json) as { historyOrigin?: string };
      return {
        id: r.thread_id,
        title: r.title,
        historyOrigin: p.historyOrigin ?? null,
        messages: msgCount(r.thread_id),
      };
    });
  } finally {
    db.close();
  }
};
nodeRun.steps.push(["imported threads", readImported(nodeRun.dbPath)]);
rustRun.steps.push(["imported threads", readImported(rustRun.dbPath)]);
const failed = compareSteps(
  "Agent sessions",
  nodeRun.steps,
  rustRun.steps,
  args.includes("--show"),
);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
