#!/usr/bin/env node
// Compares Rust ocean-terminal protocol logic against @ocean/contracts.
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness driving a spawned Rust probe binary.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";

import {
  retainTerminalSnapshotHistory,
  skipTerminalSnapshotContinuation,
  TERMINAL_SEQUENCE_GROUND,
  terminalSequenceEnd,
  terminalSequenceStateAfter,
} from "@ocean/contracts";

import { sanitizeTerminalHistoryChunk } from "../../apps/server/src/terminal/Manager.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const probeIdx = args.indexOf("--probe");
const probe = probeIdx === -1 ? undefined : args[probeIdx + 1];
if (!probe || !NodeFS.existsSync(probe)) {
  throw new Error(`Missing --probe binary: ${probe ?? "<unset>"}`);
}

const historyCases = [
  { history: "plain ascii line\n", maxBytes: 100 },
  { history: "abc\x1b[31mhello🌍\x1b[0m", maxBytes: 12 },
  { history: "abc\x1b]0;very-long-title", maxBytes: 5 },
  { history: "prefix\x1b[38;2;1;2;3m日本語テスト\x1b[0m", maxBytes: 14 },
  { history: "line1\nline2\nline3\n", maxBytes: 6 },
  { history: "\x1b[1;32m", maxBytes: 3 },
  { history: `${"a".repeat(20)}\x1b[?25hok`, maxBytes: 8 },
  { history: "emoji🎉🎊🎈🚀", maxBytes: 8 },
];

const sequenceCases = [
  { state: TERMINAL_SEQUENCE_GROUND, text: "hello" },
  { state: TERMINAL_SEQUENCE_GROUND, text: "\x1b[31m" },
  { state: TERMINAL_SEQUENCE_GROUND, text: "\x1b[31" },
  { state: TERMINAL_SEQUENCE_GROUND, text: "\x1b]0;window title" },
  { state: TERMINAL_SEQUENCE_GROUND, text: "\x1b]0;window title\x07after" },
  { state: 3, text: "31mhello" },
  { state: 6, text: "title\x1b\\next" },
  { state: 1, text: "[32mhi" },
  { state: 1, text: "\\after" },
  { state: 3, text: "1;2H\x1b[0m" },
];

const rustOut = JSON.parse(
  NodeChildProcess.execFileSync(probe, ["protocol-check"], {
    input: JSON.stringify({ historyCases, sequenceCases }),
    encoding: "utf8",
  }),
) as {
  history: Array<{ history: string; historySequenceState?: number }>;
  sequence: Array<{ stateAfter: number; end: number; skipState: number; skipData: string }>;
  coalesced: Array<Record<string, unknown>>;
  windowFullAfterSend: boolean;
  windowLimitAfterFastAck: number;
};

let passed = 0;
let failed = 0;
const check = (name: string, expected: unknown, actual: unknown) => {
  const eJson = JSON.stringify(expected);
  const aJson = JSON.stringify(actual);
  if (eJson === aJson) {
    console.log(`PASS ${name}`);
    passed++;
  } else {
    console.log(`FAIL ${name}: node=${eJson} rust=${aJson}`);
    failed++;
  }
};

for (let i = 0; i < historyCases.length; i++) {
  const c = historyCases[i]!;
  const nodeRes = retainTerminalSnapshotHistory(c.history, c.maxBytes);
  const rustRes = rustOut.history[i]!;
  check(`history[${i}].history`, nodeRes.history, rustRes.history);
  check(
    `history[${i}].historySequenceState`,
    nodeRes.historySequenceState ?? null,
    rustRes.historySequenceState ?? null,
  );
}

for (let i = 0; i < sequenceCases.length; i++) {
  const c = sequenceCases[i]!;
  const nodeState = terminalSequenceStateAfter(c.state, c.text);
  const nodeEnd = terminalSequenceEnd(c.state, c.text);
  const nodeSkip = skipTerminalSnapshotContinuation(c.state, c.text);
  const rustRes = rustOut.sequence[i]!;
  check(`sequence[${i}].stateAfter`, nodeState, rustRes.stateAfter);
  check(`sequence[${i}].end`, nodeEnd, rustRes.end);
  check(`sequence[${i}].skipState`, nodeSkip.state, rustRes.skipState);
  check(`sequence[${i}].skipData`, nodeSkip.data, rustRes.skipData);
}

check("coalesced.len", 1, rustOut.coalesced.length);
check("coalesced[0].data", "ab", rustOut.coalesced[0]?.data);
check("coalesced[0].sequence", 2, rustOut.coalesced[0]?.sequence);
check("window.fullAfterSend", true, rustOut.windowFullAfterSend);
check("window.growsOnFastAck", true, rustOut.windowLimitAfterFastAck > 65_536);

// History sanitizing, on random chunked input, against the server's own function.
const tokens = [
  ..."[]P^_;?$>=:/ nRcpyqumhlZ0123456789abx#(\\\r\n",
  "\x1b",
  "\x1b",
  "\x1b",
  "\x1b[",
  "\x1b]",
  "\x1bP",
  "\x07",
  "\x18",
  "\x1a",
  "\x1b\\",
  "10;?",
  "4;1;?",
  "rgb:ff/ff/ff",
  "$q",
  "\x01",
  "\x7f",
  "\u0085",
  "\u0090",
  "\u009a",
  "\u009b",
  "\u009c",
  "\u009d",
  "é",
  "日",
  "🌍",
];
let seed = 7;
const random = (limit: number) => {
  seed = (seed * 48_271) % 2_147_483_647;
  return seed % limit;
};
const chunkCases = Array.from({ length: 4_000 }, () =>
  Array.from({ length: 1 + random(4) }, () =>
    Array.from({ length: random(12) }, () => tokens[random(tokens.length)]!).join(""),
  ),
);
const sanitized = JSON.parse(
  NodeChildProcess.execFileSync(probe, ["sanitize-check"], {
    input: JSON.stringify(chunkCases),
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  }),
) as Array<Array<{ visible: string; pending: string; omitted: string[] }>>;
let sanitizeFailures = 0;
for (let i = 0; i < chunkCases.length; i++) {
  let pending: Parameters<typeof sanitizeTerminalHistoryChunk>[0] = "";
  const expected = chunkCases[i]!.map((chunk) => {
    const omitted: string[] = [];
    const result = sanitizeTerminalHistoryChunk(pending, chunk, omitted);
    pending = result.pendingControlSequence;
    return { visible: result.visibleText, pending: String(pending), omitted };
  });
  const actual = sanitized[i]!.map(({ visible, pending, omitted }) => ({
    visible,
    pending,
    omitted,
  }));
  if (JSON.stringify(expected) !== JSON.stringify(actual)) {
    sanitizeFailures++;
    if (sanitizeFailures <= 5) {
      console.log(
        `FAIL sanitize[${i}] input=${JSON.stringify(chunkCases[i])}\n  node=${JSON.stringify(expected)}\n  rust=${JSON.stringify(actual)}`,
      );
    }
  }
}
check("sanitize.randomCases.differences", 0, sanitizeFailures);

console.log(`\nTerminal protocol comparison: ${passed} passed, ${failed} failed.`);
if (failed > 0) {
  process.exit(1);
}
