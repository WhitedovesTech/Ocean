#!/usr/bin/env node
// Compare /api/orchestration/threads/:threadId/bounded query flags across Node and Rust:
// deferWork, deferTurns, pruneOffWindowMessages, and historyGap.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone comparison.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("bounded-flags");
const { args, run, start, project } = workspace;

const now = "2026-12-30T12:00:00.000Z";
const later = "2026-12-30T12:05:00.000Z";

function seedDatabase(dbPath: string) {
  const db = new NodeSqlite.DatabaseSync(dbPath);
  try {
    const insertProject = db.prepare(
      `INSERT INTO projection_projects (
        project_id, title, workspace_root, scripts_json, created_at, updated_at,
        default_model_selection_json, default_thread_env_mode, favicon_path, auto_pull,
        project_icon_json, pinned_at, archived_at, deleted_at, has_custom_title, tracked_folders_json
      ) VALUES (?, ?, ?, '[]', ?, ?, NULL, NULL, NULL, 0, NULL, NULL, NULL, NULL, 0, '[]')`,
    );
    insertProject.run("p1", "p1", project, now, now);

    const insertThread = db.prepare(
      `INSERT INTO orchestration_v2_projection_threads (
        thread_id, project_id, title, default_provider, provider_instance_id,
        runtime_mode, interaction_mode, active_provider_thread_id,
        created_at, updated_at, archived_at, deleted_at, payload_json
      ) VALUES (?, 'p1', ?, 'codex', 'codex', 'approval-required', 'default', NULL, ?, ?, NULL, NULL, ?)`,
    );
    const insertRun = db.prepare(
      `INSERT INTO orchestration_v2_projection_runs (
        run_id, thread_id, ordinal, provider, provider_instance_id,
        provider_thread_id, status, requested_at, completed_at, payload_json
      ) VALUES (?, ?, ?, 'codex', 'codex', NULL, ?, '${now}', NULL, ?)`,
    );
    const insertMsg = db.prepare(
      `INSERT INTO orchestration_v2_projection_messages (
        message_id, thread_id, run_id, node_id, role, streaming,
        created_at, updated_at, payload_json, search_text, cjk_bigrams
      ) VALUES (?, ?, NULL, NULL, ?, 0, ?, ?, ?, '', '')`,
    );
    const insertItem = db.prepare(
      `INSERT INTO orchestration_v2_projection_turn_items (
        turn_item_id, thread_id, run_id, node_id, provider_thread_id,
        provider_turn_id, parent_item_id, ordinal, type, status,
        updated_at, payload_json, inline_work_output
      ) VALUES (?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, '${now}', ?, 0)`,
    );

    const baseThread = (id: string, title: string, activeRunId: string | null) => ({
      id,
      projectId: "p1",
      title,
      providerInstanceId: "codex",
      modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      runtimeMode: "approval-required",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      cwd: project,
      createdBy: "user",
      creationSource: "web",
      status: "idle",
      activeRunId,
      activeProviderThreadId: null,
      latestRunId: activeRunId,
      latestTurnId: null,
      pendingRequestCount: 0,
      hasActionableProposedPlan: false,
      lineage: {
        rootThreadId: id,
        parentThreadId: null,
        relationshipToParent: null,
      },
      createdAt: now,
      updatedAt: later,
      archivedAt: null,
      settledOverride: null,
      settledAt: null,
      unsettledAt: null,
      snoozedUntil: null,
      snoozedAt: null,
      pinnedAt: null,
      pinOrderKey: null,
      activeOrderKey: null,
      lastVisitedAt: null,
      deletedAt: null,
      forkedFrom: null,
      linkedPullRequest: null,
      branchPullRequest: null,
      historyOrigin: "native",
    });

    // Thread "big": run:old (completed) + run:big (completed with 160 command_execution items + intermediate/final replies).
    insertThread.run("big", "Big", now, later, JSON.stringify(baseThread("big", "Big", null)));
    insertRun.run(
      "run:old",
      "big",
      1,
      "completed",
      JSON.stringify({
        id: "run:old",
        threadId: "big",
        ordinal: 1,
        providerInstanceId: "codex",
        providerThreadId: null,
        rootNodeId: null,
        activeAttemptId: null,
        status: "completed",
        userMessageId: "m:old-user",
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        requestedAt: now,
        startedAt: now,
        completedAt: now,
        checkpointId: null,
        contextHandoffId: null,
      }),
    );
    insertMsg.run(
      "m:old-user",
      "big",
      "user",
      now,
      now,
      JSON.stringify({
        id: "m:old-user",
        threadId: "big",
        runId: "run:old",
        nodeId: null,
        createdBy: "user",
        creationSource: "web",
        role: "user",
        text: "old question",
        attachments: [],
        streaming: false,
        createdAt: now,
        updatedAt: now,
      }),
    );
    insertMsg.run(
      "m:old-assistant",
      "big",
      "assistant",
      now,
      now,
      JSON.stringify({
        id: "m:old-assistant",
        threadId: "big",
        runId: "run:old",
        nodeId: null,
        createdBy: "agent",
        creationSource: "server",
        role: "assistant",
        text: "old answer",
        attachments: [],
        streaming: false,
        createdAt: now,
        updatedAt: now,
      }),
    );
    insertRun.run(
      "run:big",
      "big",
      2,
      "completed",
      JSON.stringify({
        id: "run:big",
        threadId: "big",
        ordinal: 2,
        providerInstanceId: "codex",
        providerThreadId: null,
        rootNodeId: null,
        activeAttemptId: null,
        status: "completed",
        userMessageId: "m:big-user",
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        requestedAt: now,
        startedAt: now,
        completedAt: later,
        checkpointId: null,
        contextHandoffId: null,
      }),
    );
    insertMsg.run(
      "m:big-user",
      "big",
      "user",
      now,
      now,
      JSON.stringify({
        id: "m:big-user",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        createdBy: "user",
        creationSource: "web",
        role: "user",
        text: "run many steps",
        attachments: [],
        streaming: false,
        createdAt: now,
        updatedAt: now,
      }),
    );
    let ord = 100;
    insertItem.run(
      "item:big-user",
      "big",
      "run:big",
      null,
      ord++,
      "user_message",
      "completed",
      JSON.stringify({
        id: "item:big-user",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        providerThreadId: null,
        providerTurnId: null,
        nativeItemRef: null,
        parentItemId: null,
        title: null,
        ordinal: ord - 1,
        type: "user_message",
        messageId: "m:big-user",
        inputIntent: "turn_start",
        createdBy: "user",
        creationSource: "web",
        text: "run many steps",
        attachments: [],
        status: "completed",
        startedAt: now,
        completedAt: now,
        updatedAt: now,
      }),
    );
    for (let i = 0; i < 80; i++) {
      const id = `item:cmd:${i}`;
      insertItem.run(
        id,
        "big",
        "run:big",
        null,
        ord++,
        "command_execution",
        "completed",
        JSON.stringify({
          id,
          threadId: "big",
          runId: "run:big",
          nodeId: null,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          title: null,
          ordinal: ord - 1,
          type: "command_execution",
          command: `echo ${i}`,
          input: `echo ${i}`,
          output: "",
          exitCode: 0,
          status: "completed",
          startedAt: now,
          completedAt: now,
          updatedAt: now,
        }),
      );
    }
    insertMsg.run(
      "m:mid",
      "big",
      "assistant",
      now,
      now,
      JSON.stringify({
        id: "m:mid",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        createdBy: "agent",
        creationSource: "server",
        role: "assistant",
        text: "mid update",
        attachments: [],
        streaming: false,
        createdAt: now,
        updatedAt: now,
      }),
    );
    insertItem.run(
      "item:mid",
      "big",
      "run:big",
      null,
      ord++,
      "assistant_message",
      "completed",
      JSON.stringify({
        id: "item:mid",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        providerThreadId: null,
        providerTurnId: null,
        nativeItemRef: null,
        parentItemId: null,
        title: null,
        ordinal: ord - 1,
        type: "assistant_message",
        messageId: "m:mid",
        text: "mid update",
        attachments: [],
        streaming: false,
        status: "completed",
        startedAt: now,
        completedAt: now,
        updatedAt: now,
      }),
    );
    for (let i = 80; i < 160; i++) {
      const id = `item:cmd:${i}`;
      insertItem.run(
        id,
        "big",
        "run:big",
        null,
        ord++,
        "command_execution",
        "completed",
        JSON.stringify({
          id,
          threadId: "big",
          runId: "run:big",
          nodeId: null,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          title: null,
          ordinal: ord - 1,
          type: "command_execution",
          command: `echo ${i}`,
          input: `echo ${i}`,
          output: "",
          exitCode: 0,
          status: "completed",
          startedAt: now,
          completedAt: now,
          updatedAt: now,
        }),
      );
    }
    insertMsg.run(
      "m:final",
      "big",
      "assistant",
      later,
      later,
      JSON.stringify({
        id: "m:final",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        createdBy: "agent",
        creationSource: "server",
        role: "assistant",
        text: "all done",
        attachments: [],
        streaming: false,
        createdAt: later,
        updatedAt: later,
      }),
    );
    insertItem.run(
      "item:final",
      "big",
      "run:big",
      null,
      ord++,
      "assistant_message",
      "completed",
      JSON.stringify({
        id: "item:final",
        threadId: "big",
        runId: "run:big",
        nodeId: null,
        providerThreadId: null,
        providerTurnId: null,
        nativeItemRef: null,
        parentItemId: null,
        title: null,
        ordinal: ord - 1,
        type: "assistant_message",
        messageId: "m:final",
        text: "all done",
        attachments: [],
        streaming: false,
        status: "completed",
        startedAt: later,
        completedAt: later,
        updatedAt: later,
      }),
    );

    // Thread "gap": one running turn with 520 tool items (prompt falls behind the 500-item window).
    insertThread.run("gap", "Gap", now, later, JSON.stringify(baseThread("gap", "Gap", "run:gap")));
    insertRun.run(
      "run:gap",
      "gap",
      1,
      "running",
      JSON.stringify({
        id: "run:gap",
        threadId: "gap",
        ordinal: 1,
        providerInstanceId: "codex",
        providerThreadId: null,
        rootNodeId: null,
        activeAttemptId: null,
        status: "running",
        userMessageId: "m:gap-user",
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        requestedAt: now,
        startedAt: now,
        completedAt: null,
        checkpointId: null,
        contextHandoffId: null,
      }),
    );
    insertMsg.run(
      "m:gap-user",
      "gap",
      "user",
      now,
      now,
      JSON.stringify({
        id: "m:gap-user",
        threadId: "gap",
        runId: "run:gap",
        nodeId: null,
        createdBy: "user",
        creationSource: "web",
        role: "user",
        text: "long running task",
        attachments: [],
        streaming: false,
        createdAt: now,
        updatedAt: now,
      }),
    );
    let gOrd = 1;
    insertItem.run(
      "item:gap-user",
      "gap",
      "run:gap",
      null,
      gOrd++,
      "user_message",
      "completed",
      JSON.stringify({
        id: "item:gap-user",
        threadId: "gap",
        runId: "run:gap",
        nodeId: null,
        providerThreadId: null,
        providerTurnId: null,
        nativeItemRef: null,
        parentItemId: null,
        title: null,
        ordinal: gOrd - 1,
        type: "user_message",
        messageId: "m:gap-user",
        inputIntent: "turn_start",
        createdBy: "user",
        creationSource: "web",
        text: "long running task",
        attachments: [],
        status: "completed",
        startedAt: now,
        completedAt: now,
        updatedAt: now,
      }),
    );
    for (let i = 0; i < 520; i++) {
      const id = `item:gap-cmd:${i}`;
      insertItem.run(
        id,
        "gap",
        "run:gap",
        null,
        gOrd++,
        "command_execution",
        "completed",
        JSON.stringify({
          id,
          threadId: "gap",
          runId: "run:gap",
          nodeId: null,
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          title: null,
          ordinal: gOrd - 1,
          type: "command_execution",
          command: `step ${i}`,
          input: `step ${i}`,
          output: "",
          exitCode: 0,
          status: "completed",
          startedAt: now,
          completedAt: now,
          updatedAt: now,
        }),
      );
    }
  } finally {
    db.close();
  }
}

function summarize(body: Record<string, unknown>) {
  const projection = (body.projection ?? {}) as Record<string, unknown>;
  const visible = Array.isArray(projection.visibleTurnItems)
    ? (projection.visibleTurnItems as Array<{ item?: Record<string, unknown> }>)
    : [];
  const messages = Array.isArray(projection.messages)
    ? (projection.messages as Array<{ id?: string }>).map((m) => m.id)
    : [];
  const deferred = visible
    .filter((row) => row.item?.deferredWork !== undefined)
    .map((row) => {
      const dw = row.item!.deferredWork as Record<string, unknown>;
      return {
        id: row.item?.id,
        itemCount: dw.itemCount,
        lastOrdinal: dw.lastOrdinal,
        deferredTurn: dw.deferredTurn === true,
        hasCursor: typeof dw.cursor === "string" && dw.cursor.length > 0,
      };
    });
  return {
    visibleCount: visible.length,
    firstId: visible[0]?.item?.id ?? null,
    hasMoreHistory: body.hasMoreHistory,
    hasHistoryGapCursor:
      typeof body.historyGapCursor === "string" && body.historyGapCursor.length > 0,
    messages: messages.toSorted(),
    deferred,
  };
}

async function runSide(kind: Kind) {
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  await (await start(kind, 0)).stop();
  seedDatabase(NodePath.join(state, "statev2.sqlite"));
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  try {
    const get = async (name: string, path: string) => {
      const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
        headers: { cookie: server.cookie, "x-ocean-orchestration-protocol": "2" },
      });
      const body = (await response.json()) as Record<string, unknown>;
      steps.push([name, { status: response.status, ...summarize(body) }]);
    };
    await get("big plain", "/api/orchestration/threads/big/bounded");
    await get("big deferWork", "/api/orchestration/threads/big/bounded?deferWork=1");
    await get("big deferTurns", "/api/orchestration/threads/big/bounded?deferWork=1&deferTurns=1");
    await get(
      "big pruneOffWindow",
      "/api/orchestration/threads/big/bounded?pruneOffWindowMessages=1",
    );
    await get("gap plain", "/api/orchestration/threads/gap/bounded");
    await get("gap historyGap", "/api/orchestration/threads/gap/bounded?historyGap=1");

    // Every older page back to the first message, as scrolling up loads them.
    const read = async (path: string) =>
      (await (
        await fetch(`http://127.0.0.1:${server.port}${path}`, {
          headers: { cookie: server.cookie, "x-ocean-orchestration-protocol": "2" },
        })
      ).json()) as Record<string, unknown>;
    const ids = (rows: unknown) =>
      (rows as ReadonlyArray<{ item: { id: string } }>).map((row) => row.item.id);
    for (const thread of ["big", "gap"]) {
      for (const query of ["", "deferWork=1&deferTurns=1"]) {
        const path = `/api/orchestration/threads/${thread}`;
        const bounded = await read(`${path}/bounded?${query}`);
        let cursor = bounded.historyCursor as string | null | undefined;
        const first = ids((bounded.projection as Record<string, unknown>).visibleTurnItems);
        const pages: string[][] = [];
        while (cursor && pages.length < 50) {
          const page = await read(`${path}/history?cursor=${encodeURIComponent(cursor)}&${query}`);
          pages.push(ids(page.items));
          cursor = page.nextCursor as string | null;
        }
        const all = [...pages.toReversed().flat(), ...first];
        steps.push([
          `${thread} history ${query || "plain"}`,
          { pages, repeated: all.length - new Set(all).size, ended: !cursor },
        ]);
      }
    }
    return steps;
  } finally {
    await server.stop();
  }
}

const node = await runSide("node");
const rust = await runSide("rust");
const failed = compareSteps("Bounded flags", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
