#!/usr/bin/env node
// Compares Node's readableSearchText / plainSearchText / cjkSearchPairs against
// Rust ocean-server's message_search module on synthetic edge cases (links,
// citations, code spans, tables, RTL, CJK) and on recorded fixtures, and
// verifies FTS5 message search finds the exact same threads in both DBs.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import * as PlatformNodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodeServices from "@effect/platform-node/NodeServices";
import { ThreadId } from "@ocean/contracts";
import { serializeAssistantCitation } from "@ocean/shared/assistantCitations";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import {
  cjkSearchPairs,
  plainSearchText,
  readableSearchText,
} from "../../apps/server/src/orchestration-v2/messageSearchIndex.ts";
import * as ProjectionStore from "../../apps/server/src/orchestration-v2/ProjectionStore.ts";
import * as SqlitePersistence from "../../apps/server/src/persistence/Sqlite.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};
const writeProbe = getFlag("--probe");
if (!writeProbe || !NodeFS.existsSync(writeProbe)) {
  throw new Error(`Missing --probe binary: ${writeProbe ?? "<unset>"}`);
}

const citeNoComment = serializeAssistantCitation({
  version: 1,
  environmentId: "env-1" as never,
  threadId: "thread-1" as never,
  messageId: "msg-1" as never,
  text: "quoted phrase from assistant",
  start: 0,
  end: 28,
  prefix: "before ",
  suffix: " after",
});

const citeWithComment = serializeAssistantCitation({
  version: 1,
  environmentId: "env-1" as never,
  threadId: "thread-1" as never,
  messageId: "msg-2" as never,
  text: "重要な設計の判断",
  start: 2,
  end: 10,
  prefix: "",
  suffix: "",
  comment: "explain this [\\_\\_init\\_\\_.py](src/foo/__init__.py)",
});

const CASES: ReadonlyArray<{ name: string; text: string; query?: string }> = [
  { name: "plain_ascii", text: "Hello world from Ocean.", query: "Ocean" },
  {
    name: "escaped_file_link",
    text: "Open [\\_\\_init\\_\\_.py](src/__init__.py) now.",
    query: "__init__.py",
  },
  {
    name: "nested_bracket_link",
    text: 'See [the [docs] guide](https://example.com/a_(b)/c "title")!',
    query: "docs",
  },
  {
    name: "html_entity_brackets",
    text: "Edit [pages/&#91;id&#93;.tsx](pages/[id].tsx) today.",
    query: "[id].tsx",
  },
  {
    name: "angle_destination_with_spaces",
    text: 'Read [My Notes](<docs/My Notes.md> "my title") please.',
    query: "My Notes",
  },
  {
    name: "inline_code_opaque",
    text: "Literal `[\\_\\_x\\_\\_](a.md)` and real [\\_\\_y\\_\\_](b.md).",
    query: "__y__",
  },
  {
    name: "double_backtick_code",
    text: "Code ``keep `[a](b)` raw`` plus [\\[k\\]](c.md).",
    query: "[k]",
  },
  {
    name: "citation_plain",
    text: `Please check ${citeNoComment} carefully.`,
    query: "quoted phrase",
  },
  { name: "citation_with_comment_and_cjk", text: `Question: ${citeWithComment}`, query: "設計" },
  {
    name: "markdown_table",
    text: "| File | Link |\n| --- | --- |\n| init | [\\_\\_main\\_\\_.py](src/__main__.py) |",
    query: "__main__.py",
  },
  {
    name: "rtl_arabic_hebrew",
    text: "مرحبا بالعالم שלום עולם [تقرير\\_2026.md](docs/r.md)",
    query: "تقرير_2026",
  },
  {
    name: "cjk_ja_zh_ko",
    text: "東京の天気は晴れです。数据库迁移已完成。한국어 검색 테스트.",
    query: "검색",
  },
  {
    name: "unclosed_bracket_and_newline",
    text: "Not a [link\n](https://example.com) and escaped \\[a\\](b)",
    query: "escaped",
  },
  {
    name: "image_in_link",
    text: "[![alt\\_img](a.png) label\\_1](https://example.com)",
    query: "alt_img",
  },
  { name: "curly_apostrophe", text: "It’s Ocean’s fast search index.", query: "Ocean's" },
];

// Also pull any assistant/user messages from cached node-raw recordings if present.
const nodeRawDir = getFlag("--node-dir");
const fixtureTexts: Array<{ name: string; text: string }> = [];
if (nodeRawDir && NodeFS.existsSync(nodeRawDir)) {
  for (const driver of ["codex", "claudeAgent"]) {
    const dir = NodePath.join(nodeRawDir, driver);
    if (!NodeFS.existsSync(dir)) continue;
    for (const file of NodeFS.readdirSync(dir).sort()) {
      if (!file.endsWith(".json")) continue;
      const arr = JSON.parse(NodeFS.readFileSync(NodePath.join(dir, file), "utf8")) as Array<{
        type?: string;
        message?: { text?: string };
      }>;
      for (const ev of arr) {
        if (
          ev.type === "message.updated" &&
          typeof ev.message?.text === "string" &&
          ev.message.text.length > 0
        ) {
          fixtureTexts.push({ name: `${driver}/${file}`, text: ev.message.text });
        }
      }
    }
  }
}

const allCases = [...CASES.map((c) => ({ name: c.name, text: c.text })), ...fixtureTexts];
const rustOut = JSON.parse(
  NodeChildProcess.execFileSync(writeProbe, ["search-text"], {
    input: JSON.stringify(allCases.map((c) => c.text)),
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  }),
) as Array<{ searchText: string | null; plain: string; cjkBigrams: string | null }>;

let diffs = 0;
for (let i = 0; i < allCases.length; i++) {
  const c = allCases[i]!;
  const nodeSearchText = readableSearchText(c.text);
  const nodePlain = plainSearchText(c.text);
  const nodeCjk = cjkSearchPairs(nodeSearchText ?? c.text);
  const r = rustOut[i]!;
  if (nodeSearchText !== r.searchText || nodePlain !== r.plain || nodeCjk !== r.cjkBigrams) {
    diffs++;
    console.log(
      `DIFF ${c.name}:\n  searchText node=${JSON.stringify(nodeSearchText)} rust=${JSON.stringify(r.searchText)}\n  plain      node=${JSON.stringify(nodePlain)} rust=${JSON.stringify(r.plain)}\n  cjkBigrams node=${JSON.stringify(nodeCjk)} rust=${JSON.stringify(r.cjkBigrams)}`,
    );
  }
}
console.log(
  `search-text parity: total=${allCases.length} (synthetic=${CASES.length}, recorded=${fixtureTexts.length}), diff=${diffs}`,
);

// End-to-end FTS5 thread search comparison on real migrated SQLite DBs.
const workDir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "ocean-search-cmp-"));
try {
  const templateDb = NodePath.join(workDir, "template.sqlite");
  const nodeDb = NodePath.join(workDir, "node.sqlite");
  const rustDb = NodePath.join(workDir, "rust.sqlite");
  const rustState = NodePath.join(workDir, "rust-state");
  NodeFS.mkdirSync(rustState, { recursive: true });

  const tplLayer = SqlitePersistence.layerFromPath(templateDb).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  await Effect.runPromise(Effect.void.pipe(Effect.provide(tplLayer)));
  NodeFS.copyFileSync(templateDb, nodeDb);
  NodeFS.copyFileSync(templateDb, rustDb);

  const now = DateTime.makeUnsafe("2026-06-01T12:00:00.000Z");
  const events: Array<Record<string, unknown>> = [];
  for (let i = 0; i < CASES.length; i++) {
    const c = CASES[i]!;
    const tid = `thread:search:${i}`;
    events.push({
      commandId: `s-cmd-t-${i}`,
      eventId: `s-ev-t-${i}`,
      threadId: tid,
      eventType: "thread.created",
      occurredAt: "2026-06-01T12:00:00.000Z",
      payload: {
        id: tid,
        projectId: "project:search:1",
        title: c.name,
        providerInstanceId: "codex",
        modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
        creationSource: "web",
        lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: tid },
        runtimeMode: "full-access",
        interactionMode: "default",
        activeProviderThreadId: null,
        createdAt: "2026-06-01T12:00:00.000Z",
        updatedAt: "2026-06-01T12:00:00.000Z",
        archivedAt: null,
        deletedAt: null,
      },
    });
    events.push({
      commandId: `s-cmd-m-${i}`,
      eventId: `s-ev-m-${i}`,
      threadId: tid,
      eventType: "message.updated",
      occurredAt: "2026-06-01T12:00:01.000Z",
      payload: {
        id: `msg:search:${i}`,
        threadId: tid,
        runId: null,
        nodeId: null,
        role: "assistant",
        createdBy: "agent",
        text: c.text,
        attachments: [],
        streaming: false,
        createdAt: "2026-06-01T12:00:01.000Z",
        updatedAt: "2026-06-01T12:00:01.000Z",
      },
    });
  }

  // Apply via Node ProjectionStore.
  const nodeDbLayer = SqlitePersistence.layerFromPath(nodeDb).pipe(
    Layer.provide(Layer.mergeAll(NodeServices.layer, PlatformNodeCrypto.layer)),
  );
  const storeLayer = ProjectionStore.layer.pipe(
    Layer.provideMerge(nodeDbLayer),
    Layer.provide(PlatformNodeCrypto.layer),
  );
  await Effect.runPromise(
    Effect.gen(function* () {
      const store = yield* ProjectionStore.ProjectionStoreV2;
      for (let i = 0; i < CASES.length; i++) {
        const c = CASES[i]!;
        const tid = ThreadId.make(`thread:search:${i}`);
        yield* store.apply({
          type: "thread.created",
          threadId: tid,
          occurredAt: now,
          payload: {
            createdBy: "user",
            creationSource: "web",
            id: tid,
            projectId: "project:search:1" as never,
            title: c.name,
            providerInstanceId: "codex" as never,
            modelSelection: { instanceId: "codex" as never, model: "gpt-6-luna" },
            runtimeMode: "full-access",
            interactionMode: "default",
            branch: null,
            worktreePath: null,
            pullRequests: [],
            activeProviderThreadId: null,
            lineage: { parentThreadId: null, relationshipToParent: null, rootThreadId: tid },
            forkedFrom: null,
            createdAt: now,
            updatedAt: now,
            archivedAt: null,
            settledOverride: null,
            settledAt: null,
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
          occurredAt: now,
          payload: {
            createdBy: "agent",
            creationSource: "provider",
            id: `msg:search:${i}` as never,
            threadId: tid,
            runId: null,
            nodeId: null,
            role: "assistant",
            text: c.text,
            attachments: [],
            streaming: false,
            createdAt: now,
            updatedAt: now,
          },
        } as never);
      }
    }).pipe(Effect.provide(storeLayer)),
  );

  // Apply via Rust writer.rs.
  NodeChildProcess.execFileSync(
    writeProbe,
    ["apply-events", "--db", rustDb, "--state-dir", rustState],
    { input: JSON.stringify(events), encoding: "utf8", maxBuffer: 32 * 1024 * 1024 },
  );

  const nd = new NodeSqlite.DatabaseSync(nodeDb, { readOnly: true });
  const rd = new NodeSqlite.DatabaseSync(rustDb, { readOnly: true });
  let queryDiffs = 0;
  try {
    const queryThreads = (db: NodeSqlite.DatabaseSync, q: string): string[] => {
      const escaped = `"${q.replaceAll('"', '""')}"`;
      const isCjk2 =
        /^[\u3041-\u3096\u309d-\u309f\u30a1-\u30fa\u30fc-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af\uf900-\ufaff]{2}$/.test(
          q,
        );
      const table = isCjk2
        ? "orchestration_v2_message_cjk_search"
        : "orchestration_v2_message_search";
      const rows = db
        .prepare(
          `SELECT DISTINCT m.thread_id
           FROM ${table} s
           JOIN orchestration_v2_projection_messages m ON m.rowid = s.rowid
           WHERE ${table} MATCH ?
           ORDER BY m.thread_id`,
        )
        .all(escaped) as Array<{ thread_id: string }>;
      return rows.map((r) => r.thread_id);
    };
    for (const c of CASES) {
      if (!c.query) continue;
      const nt = queryThreads(nd, c.query);
      const rt = queryThreads(rd, c.query);
      if (JSON.stringify(nt) !== JSON.stringify(rt) || nt.length === 0) {
        queryDiffs++;
        console.log(
          `SEARCH DIFF ${c.name} (q=${JSON.stringify(c.query)}): node=${JSON.stringify(nt)} rust=${JSON.stringify(rt)}`,
        );
      }
    }
    console.log(
      `FTS5 search parity: queries=${CASES.filter((c) => c.query).length}, diff=${queryDiffs}`,
    );
    if (diffs > 0 || queryDiffs > 0) process.exit(1);
  } finally {
    nd.close();
    rd.close();
  }
} finally {
  NodeFS.rmSync(workDir, { recursive: true, force: true });
}
