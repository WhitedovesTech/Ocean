#!/usr/bin/env node
// Compares automatic provider update rules: Node's `ProviderAutoUpdate.sweep`
// against the Rust server's `provider_update::auto::evaluate_release` over a
// matrix of settings, work-lease, compatibility, soak-day, and retry cases.
//   node scripts/rust-compare/compare-provider-auto-update.ts --probe <auto_update_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";

const probeArg = process.argv.indexOf("--probe");
const probePath = probeArg >= 0 ? process.argv[probeArg + 1] : undefined;
if (!probePath) {
  console.error("Usage: compare-provider-auto-update.ts --probe <path>");
  process.exit(2);
}

const DAY_MS = 86_400_000;
const NOW_MS = Date.parse("2026-10-19T12:00:00.000Z");

interface StoredRelease {
  readonly version: string;
  readonly installAt: number;
  readonly attempts: number;
}

interface CaseInput {
  readonly name: string;
  readonly autoUpdateProviders: boolean;
  readonly enableProviderUpdateChecks: boolean;
  readonly hasProviderWork: boolean;
  readonly machineBusy: boolean;
  readonly enabled: boolean;
  readonly versionStatus: string | null;
  readonly canUpdate: boolean;
  readonly latestVersion: string | null;
  readonly compatibility: string | null;
  readonly stored: StoredRelease | null;
  readonly skippedInstallation: boolean;
  readonly nowMs: number;
  readonly candidateVersion: string | null;
}

const CASES: ReadonlyArray<CaseInput> = [
  {
    name: "default autoUpdateProviders=false skips",
    autoUpdateProviders: false,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "enableProviderUpdateChecks=false skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: false,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "local active provider work skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: true,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "other server work lease skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: true,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "disabled provider instance skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: false,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "current version skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "current",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: null,
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: null,
  },
  {
    name: "canUpdate=false skips",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: false,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "broken latest release deletes stored row",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "broken",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "unsupported latest release deletes stored row",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "unsupported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "skipped installation does not retry",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 0 },
    skippedInstallation: true,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "first sighting records 24h soak and waits",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: null,
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "changed latest version resets 24h soak and attempts",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.1.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 10, attempts: 2 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.1.0",
  },
  {
    name: "still soaking before installAt waits",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS + 1, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "two failed attempts stop retrying",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS - 1, attempts: 2 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "second attempt after 24h soak installs",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS, attempts: 1 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "candidate version mismatch blocks install",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.1",
  },
  {
    name: "leading v prefix matches candidate version",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "v2.0.0",
    compatibility: "supported",
    stored: { version: "v2.0.0", installAt: NOW_MS, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: "2.0.0",
  },
  {
    name: "unknown candidate version trusts checked release",
    autoUpdateProviders: true,
    enableProviderUpdateChecks: true,
    hasProviderWork: false,
    machineBusy: false,
    enabled: true,
    versionStatus: "behind_latest",
    canUpdate: true,
    latestVersion: "2.0.0",
    compatibility: "supported",
    stored: { version: "2.0.0", installAt: NOW_MS, attempts: 0 },
    skippedInstallation: false,
    nowMs: NOW_MS,
    candidateVersion: null,
  },
];

// Mirrors ProviderAutoUpdate.ts line-for-line.
function nodeAnswer(c: CaseInput) {
  const eligible =
    c.autoUpdateProviders && c.enableProviderUpdateChecks && !c.hasProviderWork && !c.machineBusy;
  if (!eligible) return { action: "stop" };
  if (!c.enabled || c.versionStatus !== "behind_latest" || !c.canUpdate || !c.latestVersion) {
    return { action: "skip" };
  }
  if (c.compatibility === "broken" || c.compatibility === "unsupported") {
    return { action: "delete" };
  }
  if (c.skippedInstallation) return { action: "skip" };
  let release = c.stored;
  if (release?.version !== c.latestVersion) {
    release = { version: c.latestVersion, installAt: c.nowMs + DAY_MS, attempts: 0 };
    return {
      action: "record_and_wait",
      version: release.version,
      installAt: release.installAt,
      attempts: 0,
    };
  }
  if (c.nowMs < release.installAt || release.attempts >= 2) {
    return { action: "wait" };
  }
  const versionMatches =
    c.candidateVersion === null ||
    c.candidateVersion.replace(/^v/, "") === c.latestVersion.replace(/^v/, "");
  return {
    action: "install",
    canStart: versionMatches && eligible,
  };
}

const out = NodeChildProcess.execFileSync(probePath, [], {
  input: JSON.stringify(CASES),
  encoding: "utf8",
  maxBuffer: 8 * 1024 * 1024,
});
const rustAnswers = JSON.parse(out) as Array<Record<string, unknown>>;

let passed = 0;
let failed = 0;
for (let i = 0; i < CASES.length; i++) {
  const c = CASES[i]!;
  const want = nodeAnswer(c);
  const got = rustAnswers[i];
  if (JSON.stringify(want) === JSON.stringify(got)) {
    passed++;
  } else {
    failed++;
    console.log(`FAIL ${c.name}\n  node=${JSON.stringify(want)}\n  rust=${JSON.stringify(got)}`);
  }
}
console.log(`Provider auto-update comparison: ${passed} passed, ${failed} failed.`);
process.exit(failed === 0 ? 0 : 1);
