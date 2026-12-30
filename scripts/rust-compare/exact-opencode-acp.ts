#!/usr/bin/env node
// Strict field-by-field, in-order comparison between real Node adapter event
// streams (OpenCode2Adapter and AcpRegistryAdapter/AntigravityAdapter) and Rust
// `opencode_acp_probe`. Normalizes ONLY server-clock timestamps and generated
// IDs via a consistent bijective map (same ID always maps to the same token,
// distinct IDs never collide, so ID mix-ups still fail).
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

const args = process.argv.slice(2);
const getFlag = (name: string) => {
  const i = args.indexOf(name);
  return i === -1 ? undefined : args[i + 1];
};

const probeBin = getFlag("--probe");
const nodeDir = getFlag("--node-dir");
const scenarioFilter = getFlag("--scenario");
const selfTest = args.includes("--self-test");

const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
const WALL_CLOCK_WINDOW_MS = 48 * 60 * 60 * 1000;
const UUID_RE = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi;
const RUN_ID_RE = /\brun:[A-Za-z0-9_-]+/g;
const ATTEMPT_ID_RE = /\brun-attempt:[A-Za-z0-9_-]+:\d+/g;
const PROVIDER_THREAD_ID_RE = /\bprovider-thread:[A-Za-z0-9_%:-]+/g;

interface IdMapper {
  readonly forward: Map<string, string>;
  readonly reverse: Map<string, string>;
}

function makeIdMapper(): IdMapper {
  return { forward: new Map(), reverse: new Map() };
}

function mapToken(mapper: IdMapper, kind: string, raw: string): string {
  const existing = mapper.forward.get(raw);
  if (existing !== undefined) return existing;
  const token = `<${kind}-${mapper.forward.size + 1}>`;
  mapper.forward.set(raw, token);
  mapper.reverse.set(token, raw);
  return token;
}

function normalizeString(val: string, capturedAtMs: number, ids: IdMapper): string {
  if (ISO_RE.test(val)) {
    const at = Date.parse(val);
    if (val.startsWith("1970-")) return `<CLOCK+${Math.floor(at / 3_600_000)}h>`;
    if (Math.abs(at - capturedAtMs) < WALL_CLOCK_WINDOW_MS) {
      return `<CLOCK+${Math.round((at - capturedAtMs) / 3_600_000)}h>`;
    }
    return val;
  }
  // Only map generated IDs consistently; keep fixed domain strings verbatim.
  return val
    .replace(UUID_RE, (m) => mapToken(ids, "uuid", m))
    .replace(ATTEMPT_ID_RE, (m) => mapToken(ids, "attempt", m))
    .replace(RUN_ID_RE, (m) => mapToken(ids, "run", m))
    .replace(PROVIDER_THREAD_ID_RE, (m) => mapToken(ids, "pthread", m));
}

function normalizeValue(val: unknown, capturedAtMs: number, ids: IdMapper): unknown {
  if (val === null || val === undefined) return val;
  if (typeof val === "string") return normalizeString(val, capturedAtMs, ids);
  if (Array.isArray(val)) return val.map((item) => normalizeValue(item, capturedAtMs, ids));
  if (typeof val === "object") {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(val as Record<string, unknown>).sort()) {
      const v = (val as Record<string, unknown>)[k];
      if (v !== undefined) out[k] = normalizeValue(v, capturedAtMs, ids);
    }
    return out;
  }
  return val;
}

function firstDiff(path: string, expected: unknown, actual: unknown): string | null {
  if (Object.is(expected, actual)) return null;
  if (typeof expected !== typeof actual || expected === null || actual === null) {
    return `${path}: node=${JSON.stringify(expected)} rust=${JSON.stringify(actual)}`;
  }
  if (Array.isArray(expected) && Array.isArray(actual)) {
    if (expected.length !== actual.length) {
      const firstMismatch = Math.min(expected.length, actual.length);
      for (let i = 0; i < firstMismatch; i++) {
        const d = firstDiff(`${path}[${i}]`, expected[i], actual[i]);
        if (d) {
          return `${path}.length: node=${expected.length} rust=${actual.length}; first=${d}`;
        }
      }
      return `${path}.length: node=${expected.length} rust=${actual.length}`;
    }
    for (let i = 0; i < expected.length; i++) {
      const d = firstDiff(`${path}[${i}]`, expected[i], actual[i]);
      if (d) return d;
    }
    return null;
  }
  if (typeof expected === "object" && typeof actual === "object") {
    const eObj = expected as Record<string, unknown>;
    const aObj = actual as Record<string, unknown>;
    const keys = [...new Set([...Object.keys(eObj), ...Object.keys(aObj)])].sort();
    for (const k of keys) {
      if (!(k in eObj)) return `${path}.${k}: missing in node, rust=${JSON.stringify(aObj[k])}`;
      if (!(k in aObj)) return `${path}.${k}: node=${JSON.stringify(eObj[k])}, missing in rust`;
      const d = firstDiff(`${path}.${k}`, eObj[k], aObj[k]);
      if (d) return d;
    }
    return null;
  }
  return `${path}: node=${JSON.stringify(expected)} rust=${JSON.stringify(actual)}`;
}

function runSelfTest(): void {
  const now = Date.parse("2026-10-10T00:00:00.000Z");
  const check = (a: unknown, b: unknown) =>
    firstDiff(
      "events",
      normalizeValue(a, now, makeIdMapper()),
      normalizeValue(b, now, makeIdMapper()),
    );
  const mustDiff = (label: string, a: unknown, b: unknown) => {
    if (check(a, b) === null) throw new Error(`Self-test FAILED (expected diff): ${label}`);
  };
  const mustMatch = (label: string, a: unknown, b: unknown) => {
    const d = check(a, b);
    if (d !== null) throw new Error(`Self-test FAILED (expected match): ${label}: ${d}`);
  };

  mustMatch("same clock hour matches", "1970-01-01T00:00:00.001Z", "2026-10-10T00:00:05.000Z");
  mustMatch(
    "consistent uuid mapping matches",
    ["00000000-0000-4000-8000-000000000001", "00000000-0000-4000-8000-000000000001"],
    ["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"],
  );
  mustDiff(
    "swapped uuid mapping fails",
    ["00000000-0000-4000-8000-000000000001", "00000000-0000-4000-8000-000000000002"],
    ["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"],
  );
  mustDiff("order mismatch fails", [{ type: "a" }, { type: "b" }], [{ type: "b" }, { type: "a" }]);
  mustDiff("missing field fails", { a: 1, b: 2 }, { a: 1 });
  console.log("exact-opencode-acp self-test passed (5/5 assertions)");
}

if (selfTest) {
  runSelfTest();
  process.exit(0);
}

if (!probeBin || !NodeFS.existsSync(probeBin)) {
  throw new Error(`Missing --probe binary: ${probeBin ?? "<unset>"}`);
}
if (!nodeDir || !NodeFS.existsSync(nodeDir)) {
  throw new Error(`Missing --node-dir directory: ${nodeDir ?? "<unset>"}`);
}

interface NodeCapture {
  events: unknown[];
  /** Absent for the fork, which the probe drives by itself. */
  host?: Array<{ method: string; input: unknown; result?: unknown }>;
  forkedNativeId?: string;
  transcript: Record<string, unknown>;
  capturedAtMs: number;
}

const fixturesDir = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");
const files = NodeFS.readdirSync(nodeDir)
  .filter((f) => f.endsWith(".json") && f.startsWith("opencode2_"))
  .sort();

let exact = 0;
let diff = 0;

for (const file of files) {
  const name = file.replace(/\.json$/, "");
  if (scenarioFilter && name !== scenarioFilter) continue;
  const capture = JSON.parse(
    NodeFS.readFileSync(NodePath.join(nodeDir, file), "utf8"),
  ) as NodeCapture;
  const txPath = NodePath.join(fixturesDir, name, "opencode_transcript.ndjson");
  const hostPath = NodePath.join(nodeDir, `${name}.host.json`);
  const fork = capture.host === undefined;
  if (!fork) NodeFS.writeFileSync(hostPath, JSON.stringify(capture.host));
  try {
    const command = fork ? ["live-opencode2-fork", txPath] : ["replay-opencode2", txPath, hostPath];
    const raw = NodeChildProcess.execFileSync(probeBin, command, {
      encoding: "utf8",
      maxBuffer: 64 * 1024 * 1024,
    });
    const rust = JSON.parse(raw) as { events: unknown[]; forkedNativeId?: string };
    const forked = firstDiff("forkedNativeId", capture.forkedNativeId, rust.forkedNativeId);
    const d =
      forked ??
      firstDiff(
        "events",
        normalizeValue(capture.events, capture.capturedAtMs, makeIdMapper()),
        normalizeValue(rust.events, Date.now(), makeIdMapper()),
      );
    if (d === null) {
      exact++;
      console.log(`EXACT ${name} (${capture.events.length} events)`);
    } else {
      diff++;
      console.log(`DIFF  ${name}: ${d.slice(0, 360)}`);
    }
  } finally {
    NodeFS.rmSync(hostPath, { force: true });
  }
}

console.log(`\nExact parity summary: exact=${exact}, diff=${diff}, total=${exact + diff}`);
if (diff > 0) {
  process.exitCode = 1;
}
