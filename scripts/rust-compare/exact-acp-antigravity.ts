#!/usr/bin/env node
// Strict field-by-field, in-order comparison for ACP (acpRegistry) and
// Antigravity against Node's real adapter event dumps produced by
// `scripts/rust-compare/dump-acp-antigravity.ts`.
// Normalizes ONLY clock timestamps and generated IDs via a consistent bijective
// map (same ID always maps to the same token; distinct IDs never collide).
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
const suiteFilter = getFlag("--suite"); // "acp" | "antigravity" | undefined (both)

if (!probeBin || !NodeFS.existsSync(probeBin)) {
  throw new Error(`Missing --probe binary: ${probeBin ?? "<unset>"}`);
}
if (!nodeDir || !NodeFS.existsSync(nodeDir)) {
  throw new Error(`Missing --node-dir directory: ${nodeDir ?? "<unset>"}`);
}

const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
const WALL_CLOCK_WINDOW_MS = 48 * 60 * 60 * 1000;
const UUID_RE = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi;
const RUN_ID_RE = /\brun:[A-Za-z0-9_-]+/g;
const ATTEMPT_ID_RE = /\brun-attempt:[A-Za-z0-9_-]+:\d+/g;
const PROVIDER_THREAD_ID_RE = /\bprovider-thread:[A-Za-z0-9_%:-]+/g;

interface IdMapper {
  readonly forward: Map<string, string>;
}

function mapToken(mapper: IdMapper, kind: string, raw: string): string {
  const existing = mapper.forward.get(raw);
  if (existing !== undefined) return existing;
  const token = `<${kind}-${mapper.forward.size + 1}>`;
  mapper.forward.set(raw, token);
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

const fixturesDir = NodePath.resolve(import.meta.dirname, "../../apps/server/testkit/fixtures");

function runSuite(suite: "acp" | "antigravity") {
  const dir = NodePath.join(nodeDir!, suite);
  if (!NodeFS.existsSync(dir)) {
    console.log(`\n[${suite}] directory not found: ${dir}`);
    return { exact: 0, diff: 0, errors: 0 };
  }
  const files = NodeFS.readdirSync(dir)
    .filter((f) => f.endsWith(".json"))
    .sort();
  let exact = 0;
  let diff = 0;
  let errors = 0;
  console.log(`\n=== Exact parity: ${suite} (${files.length} captures) ===`);
  for (const file of files) {
    const name = file.replace(/\.json$/, "");
    const capture = JSON.parse(NodeFS.readFileSync(NodePath.join(dir, file), "utf8")) as {
      events: unknown[];
      host?: unknown[];
      capturedAtMs: number;
      transcriptPath?: string;
    };
    const hostPath = NodePath.join(dir, `${name}.host.json`);
    NodeFS.writeFileSync(hostPath, JSON.stringify(capture.host ?? []));
    try {
      const appThreadWorktree = (
        capture.events as Array<{ appThread?: { worktreePath?: string } }>
      ).find((e) => typeof e.appThread?.worktreePath === "string")?.appThread?.worktreePath;
      const cmdArgs =
        suite === "acp"
          ? [
              "live-acp",
              NodePath.join(
                fixturesDir,
                name === "stop_background_work_after_release"
                  ? "stop_background_work_after_failed_turn"
                  : name,
                "registry_transcript.ndjson",
              ),
              hostPath,
            ]
          : appThreadWorktree !== undefined
            ? ["live-antigravity", name, appThreadWorktree]
            : ["live-antigravity", name];
      const raw = NodeChildProcess.execFileSync(probeBin!, cmdArgs, {
        encoding: "utf8",
        maxBuffer: 64 * 1024 * 1024,
        timeout: 30_000,
      });
      const rust = JSON.parse(raw) as { events: unknown[]; error?: string };
      const d = firstDiff(
        "events",
        normalizeValue(capture.events, capture.capturedAtMs, { forward: new Map() }),
        normalizeValue(rust.events, Date.now(), { forward: new Map() }),
      );
      if (d === null) {
        exact++;
        console.log(`EXACT ${suite}/${name} (${capture.events.length} events)`);
      } else {
        diff++;
        console.log(
          `DIFF  ${suite}/${name} (node=${capture.events.length} rust=${rust.events.length}): ${d.slice(0, 320)}`,
        );
      }
    } catch (err) {
      errors++;
      const msg = err instanceof Error ? err.message : String(err);
      console.log(`ERR   ${suite}/${name}: ${msg.slice(0, 260)}`);
    } finally {
      NodeFS.rmSync(hostPath, { force: true });
    }
  }
  console.log(
    `[${suite}] exact=${exact}, diff=${diff}, errors=${errors}, total=${exact + diff + errors}`,
  );
  return { exact, diff, errors };
}

let totals = { exact: 0, diff: 0, errors: 0 };
for (const s of suiteFilter
  ? [suiteFilter as "acp" | "antigravity"]
  : (["acp", "antigravity"] as const)) {
  const r = runSuite(s);
  totals = {
    exact: totals.exact + r.exact,
    diff: totals.diff + r.diff,
    errors: totals.errors + r.errors,
  };
}
if (totals.diff > 0 || totals.errors > 0) {
  process.exitCode = 1;
}
