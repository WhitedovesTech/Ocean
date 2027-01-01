#!/usr/bin/env node
// Compares `orchestration.searchThreads` on Node and Rust over their real
// sockets on identical seeded SQLite databases (wildcards, multi-word, exact
// phrases, non-ASCII case/accents, CJK, short tokens, webhook redaction,
// excluded threads, older settled threads, and limits).
//
//   node scripts/rust-compare/compare-thread-search-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import { ThreadId } from "@ocean/contracts";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";

const { connect, start, run } = openWorkspace("thread-search");

const templateDb = NodePath.join(run, "template.sqlite");
const nodeDbDir = NodePath.join(run, "node", "userdata");
const rustDbDir = NodePath.join(run, "rust-state");
NodeFS.mkdirSync(nodeDbDir, { recursive: true });

const dbLayer = SqlitePersistence.layerFromPath(templateDb).pipe(
  Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
);
const storeLayer = ProjectionStore.layer.pipe(
  Layer.provideMerge(dbLayer),
  Layer.provide(PlatformNodeCrypto.layer),
);

interface SeedThread {
  id: string;
  projectId: string;
  title: string;
  text: string;
  role: "user" | "assistant";
  at: string;
  settledAt?: string;
  subagent?: boolean;
  archived?: boolean;
}

const THREADS: SeedThread[] = [
  {
    id: "t-plain",
    projectId: "p-main",
    title: "Plain",
    text: "just an ordinary plain message",
    role: "user",
    at: "2026-06-01T10:00:00.000Z",
  },
  {
    id: "t-wild",
    projectId: "p-main",
    title: "Wildcard",
    text: "progress rate is 100%_done today",
    role: "user",
    at: "2026-06-01T10:00:01.000Z",
  },
  {
    id: "t-apart",
    projectId: "p-main",
    title: "Apart",
    text: "beta appears before alpha in this sentence",
    role: "assistant",
    at: "2026-06-01T10:00:02.000Z",
  },
  {
    id: "t-phrase",
    projectId: "p-main",
    title: "Phrase",
    text: "exact alpha beta order right here",
    role: "assistant",
    at: "2026-06-01T10:00:03.000Z",
  },
  {
    id: "t-cyr",
    projectId: "p-main",
    title: "Cyrillic",
    text: "критическая ошибка запуска сервера",
    role: "user",
    at: "2026-06-01T10:00:04.000Z",
  },
  {
    id: "t-acc",
    projectId: "p-main",
    title: "Accents",
    text: "fermée café Ocean’s guide",
    role: "user",
    at: "2026-06-01T10:00:05.000Z",
  },
  {
    id: "t-cjk",
    projectId: "p-main",
    title: "CJK",
    text: "한국어 검색 테스트 문장",
    role: "assistant",
    at: "2026-06-01T10:00:06.000Z",
  },
  {
    id: "t-draft",
    projectId: "p-main",
    title: "Drafts",
    text: "please review drafts carefully",
    role: "user",
    at: "2026-06-01T10:00:07.000Z",
  },
  {
    id: "t-fts",
    projectId: "p-main",
    title: "FTS",
    text: "rebuild fts index now",
    role: "user",
    at: "2026-06-01T10:00:08.000Z",
  },
  {
    id: "t-sub",
    projectId: "p-main",
    title: "Subagent",
    text: "rebuild fts hidden subagent",
    role: "user",
    at: "2026-06-01T10:00:09.000Z",
    subagent: true,
  },
  {
    id: "t-arch",
    projectId: "p-main",
    title: "Archived",
    text: "rebuild fts hidden archived",
    role: "user",
    at: "2026-06-01T10:00:10.000Z",
    archived: true,
  },
  {
    id: "t-hook",
    projectId: "p-main",
    title: "Webhook",
    text: "endpoint https://example.test/api/hooks/task1/secretTok123 called",
    role: "assistant",
    at: "2026-06-01T10:00:11.000Z",
  },
  {
    id: "t-old-title",
    projectId: "p-main",
    title: "Needle title",
    text: "unrelated body text",
    role: "user",
    at: "2026-01-01T00:00:00.000Z",
    settledAt: "2026-01-01T00:00:00.000Z",
  },
  {
    id: "t-old-msg",
    projectId: "p-main",
    title: "Older message",
    text: "found needle inside older thread",
    role: "user",
    at: "2026-01-02T00:00:00.000Z",
    settledAt: "2026-01-02T00:00:00.000Z",
  },
  {
    id: "t-new-msg",
    projectId: "p-main",
    title: "Newer message",
    text: "found needle inside newer thread",
    role: "user",
    at: "2026-09-01T00:00:00.000Z",
    settledAt: "2026-09-01T00:00:00.000Z",
  },
  {
    id: "t-snip",
    projectId: "p-main",
    title: "Snippet",
    text: `${"word ".repeat(25)}**İstanbul**   snippetmark   ${"tail ".repeat(60)}`,
    role: "assistant",
    at: "2026-06-01T10:00:12.000Z",
  },
];

await Effect.runPromise(
  Effect.gen(function* () {
    const store = yield* ProjectionStore.ProjectionStoreV2;
    for (const t of THREADS) {
      const ts = DateTime.makeUnsafe(t.at);
      const settledTs = t.settledAt ? DateTime.makeUnsafe(t.settledAt) : null;
      const tid = ThreadId.make(t.id);
      yield* store.apply({
        type: "thread.created",
        threadId: tid,
        occurredAt: ts,
        payload: {
          createdBy: "user",
          creationSource: "web",
          id: tid,
          projectId: t.projectId as never,
          title: t.title,
          providerInstanceId: "codex" as never,
          modelSelection: { instanceId: "codex" as never, model: "gpt-6-luna" },
          runtimeMode: "full-access",
          interactionMode: "default",
          branch: null,
          worktreePath: null,
          pullRequests: [],
          activeProviderThreadId: null,
          lineage: {
            parentThreadId: t.subagent ? "t-plain" : null,
            relationshipToParent: t.subagent ? "subagent" : null,
            rootThreadId: t.subagent ? "t-plain" : tid,
          },
          forkedFrom: null,
          createdAt: ts,
          updatedAt: ts,
          archivedAt: t.archived ? ts : null,
          settledOverride: settledTs ? "settled" : null,
          settledAt: settledTs,
          snoozedUntil: null,
          snoozedAt: null,
          lastVisitedAt: null,
          deletedAt: null,
          titleRegeneration: null,
          titleRenamed: false,
          linkedPullRequest: null,
          issues: [],
          pinnedAt: null,
          pinOrderKey: null,
          autoSettleDisabledAt: null,
          guestShare: null,
        },
      } as never);
      yield* store.apply({
        type: "message.updated",
        threadId: tid,
        occurredAt: ts,
        payload: {
          createdBy: t.role === "user" ? "user" : "agent",
          creationSource: t.role === "user" ? "web" : "provider",
          id: `msg:${t.id}` as never,
          threadId: tid,
          runId: null,
          nodeId: null,
          role: t.role,
          text: t.text,
          attachments: [],
          streaming: false,
          createdAt: ts,
          updatedAt: ts,
        },
      } as never);
    }
  }).pipe(Effect.provide(storeLayer)),
);

const seedDb = new NodeSqlite.DatabaseSync(templateDb);
seedDb
  .prepare(
    `INSERT INTO projection_projects (
       project_id, title, has_custom_title, workspace_root, default_model_selection_json,
       default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json,
       tracked_folders_json, pinned_at, archived_at, created_at, updated_at, deleted_at
     ) VALUES (?, ?, 0, ?, NULL, NULL, 0, NULL, NULL, '[]', '[]', NULL, NULL, ?, ?, NULL)`,
  )
  .run(
    "p-main",
    "Main",
    NodePath.join(run, "project"),
    "2026-06-01T10:00:00.000Z",
    "2026-06-01T10:00:00.000Z",
  );
seedDb.close();

NodeFS.copyFileSync(templateDb, NodePath.join(nodeDbDir, "statev2.sqlite"));

// Let Rust create its own private state folder with protected Windows ACLs,
// then replace statev2.sqlite while it is stopped.
const rustSeed = await start("rust", 1);
await rustSeed.stop();
NodeFS.copyFileSync(templateDb, NodePath.join(rustDbDir, "statev2.sqlite"));

const node = await start("node", 0);
let rust: Awaited<ReturnType<typeof start>>;
try {
  rust = await start("rust", 1);
} catch (error) {
  await node.stop();
  throw error;
}

const QUERIES: ReadonlyArray<{ name: string; payload: Json }> = [
  { name: "wildcard_percent", payload: { query: "%%%", limit: 50 } },
  { name: "wildcard_underscore", payload: { query: "___", limit: 50 } },
  { name: "wildcard_literal", payload: { query: "100%_done", limit: 50 } },
  { name: "multi_word_order", payload: { query: "alpha beta", limit: 50 } },
  { name: "exact_phrase", payload: { query: '"alpha beta"', limit: 50 } },
  { name: "cyrillic_case", payload: { query: "ОШИБКА", limit: 50 } },
  { name: "latin_accents_apostrophe", payload: { query: "fermee cafe ocean's", limit: 50 } },
  { name: "cjk_two_char", payload: { query: "검색", limit: 50 } },
  { name: "short_word_start_and_hidden", payload: { query: "fts", limit: 50 } },
  { name: "webhook_token_redacted", payload: { query: "secretTok123", limit: 50 } },
  {
    name: "older_settled",
    payload: { query: "needle", limit: 50, olderSettledBefore: "2026-06-01T00:00:00.000Z" },
  },
  { name: "limit_one", payload: { query: "needle", limit: 1 } },
  { name: "snippet_unicode_markdown", payload: { query: "snippetmark", limit: 50 } },
];

const summarize = (reply: Json) => {
  const exit = reply.exit as { _tag?: string; value?: Json } | undefined;
  const value = exit?.value ?? {};
  const matches = (Array.isArray(value.matches) ? value.matches : []) as Json[];
  const threads = (Array.isArray(value.threads) ? value.threads : []) as Json[];
  return {
    tag: exit?._tag ?? "missing",
    matchIds: matches.map((m) => String(m.threadId)),
    snippets: matches.map((m) => String(m.snippet ?? "")),
    olderIds: threads.map((t) => String(t.id)),
  };
};

let passed = 0;
let failed = 0;
try {
  const ns = await connect(node);
  const rs = await connect(rust);
  try {
    for (const q of QUERIES) {
      const n = summarize(await ns.call("orchestration.searchThreads", q.payload));
      const r = summarize(await rs.call("orchestration.searchThreads", q.payload));
      const same =
        n.tag === r.tag &&
        JSON.stringify(n.matchIds) === JSON.stringify(r.matchIds) &&
        JSON.stringify(n.olderIds) === JSON.stringify(r.olderIds);
      const snippetDiff = q.name === "snippet_unicode_markdown" && n.snippets[0] !== r.snippets[0];
      if (same && !snippetDiff) {
        passed++;
        console.log(
          `PASS ${q.name}: ids=${JSON.stringify(r.matchIds)} older=${JSON.stringify(r.olderIds)}`,
        );
      } else {
        failed++;
        console.log(`FAIL ${q.name}:\n  node=${JSON.stringify(n)}\n  rust=${JSON.stringify(r)}`);
      }
    }
  } finally {
    ns.close();
    rs.close();
  }
} finally {
  await node.stop();
  await rust.stop();
}

console.log(`thread-search comparison: passed=${passed}, failed=${failed}`);
if (failed > 0) process.exit(1);
