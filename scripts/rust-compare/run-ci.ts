#!/usr/bin/env node
// Runs Ocean's Node-vs-Rust comparison scripts in CI shards, validates that
// every scripts/rust-compare/compare-*.ts file is accounted for, retries a
// failed script once alone (reporting it as "unstable" if the retry passes),
// and writes a single Markdown summary table.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-timers, ocean/no-global-process-runtime -- Standalone CLI CI runner.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

type ArgKind =
  | "rust-bin"
  | "work-dir"
  | "empty-models"
  | "models-dir"
  | "tagger-dir"
  | "speech-wav"
  | "runs-traces"
  | "parity-dir"
  | "parity-opencode-dir"
  | "out-dir"
  | "probe"
  | "rust-probe"
  | "fake";

type Spec = {
  readonly id?: string;
  readonly script: string;
  readonly shard: number;
  readonly timeoutMinutes?: number;
  readonly args: ReadonlyArray<
    | { readonly kind: "flag"; readonly name: string; readonly value: string }
    | { readonly kind: ArgKind; readonly flag: string; readonly binary?: string }
  >;
  readonly needs?: ReadonlyArray<"models" | "tagger" | "speech" | "ffmpeg" | "client" | "openssl">;
  readonly checkSilentFailure?: "providers" | "runs" | "recovery";
  readonly dependsOn?: string;
  readonly dumpParity?: boolean;
  readonly fixtureSlice?:
    | "codex-1/2"
    | "codex-2/2"
    | "claude-1/4"
    | "claude-2/4"
    | "claude-3/4"
    | "claude-4/4";
  readonly turnsSlice?: "1/3" | "2/3" | "3/3";
  readonly ifPresent?: boolean;
};

type ScriptStatus = "passed" | "failed" | "unstable" | "skipped" | "not_run";

type ScriptResult = {
  readonly script: string;
  readonly shard: number;
  readonly status: ScriptStatus;
  readonly passed: number;
  readonly failed: number;
  readonly knownDifferences: number;
  readonly durationMs: number;
  readonly firstDurationMs?: number | undefined;
  readonly retried: boolean;
  readonly reason?: string | undefined;
  readonly failureDetails?: ReadonlyArray<string> | undefined;
};

type ShardReport = {
  readonly shard: number;
  readonly results: ReadonlyArray<ScriptResult>;
};

const COMPARE_DIR = import.meta.dirname;
const REPO_ROOT = NodePath.resolve(COMPARE_DIR, "..", "..");
const DEFAULT_TIMEOUT_MINUTES = 8;
const SHARD_COUNT = 21;
// Superseded by exact-opencode-acp.ts and exact-acp-antigravity.ts.
const SUPERSEDED = new Set(["compare-opencode-acp.ts"]);
const specKey = (spec: Spec) => spec.id ?? spec.script;

const rustBin = { kind: "rust-bin", flag: "--rust-bin", binary: "ocean-server" } as const;
const workDir = { kind: "work-dir", flag: "--work-dir" } as const;
const probe = (binary: string) => ({ kind: "probe", flag: "--probe", binary }) as const;
const fake = (binary: string) => ({ kind: "fake", flag: "--fake", binary }) as const;
const socket = (script: string, shard: number, extra: Partial<Spec> = {}): Spec => {
  const { args: extraArgs = [], ...rest } = extra;
  return {
    script,
    shard,
    ...rest,
    args: [rustBin, workDir, ...extraArgs],
  };
};

// Every scripts/rust-compare/compare-*.ts must appear here; --check fails otherwise.
const MANIFEST: ReadonlyArray<Spec> = [
  // Shard 1: pure probe comparisons (fast, no sockets)
  { script: "compare-claude-catalog.ts", shard: 1, args: [probe("provider_probe")] },
  {
    script: "compare-pull-commands.ts",
    shard: 1,
    ifPresent: true,
    args: [probe("commands_probe")],
  },
  {
    script: "compare-watch.ts",
    shard: 1,
    ifPresent: true,
    args: [probe("watch_probe")],
  },
  {
    script: "compare-webhooks.ts",
    shard: 1,
    ifPresent: true,
    args: [probe("webhook_probe")],
  },
  socket("compare-agent-tools.ts", 1, {
    timeoutMinutes: 12,
    ifPresent: true,
    args: [probe("tools_probe")],
  }),
  // The same calls made of the Rust server's own tools.
  {
    id: "compare-agent-tools.ts (over MCP)",
    script: "compare-agent-tools.ts",
    shard: 16,
    timeoutMinutes: 12,
    ifPresent: true,
    args: [rustBin, workDir, { kind: "flag", name: "--over-mcp", value: "yes" }],
  },
  { script: "compare-claude-skills.ts", shard: 1, args: [probe("provider_probe")] },
  { script: "compare-codex-audio.ts", shard: 1, args: [probe("provider_probe")] },
  {
    script: "exact-opencode-acp.ts",
    shard: 1,
    timeoutMinutes: 10,
    dumpParity: true,
    args: [probe("opencode_acp_probe"), { kind: "parity-opencode-dir", flag: "--node-dir" }],
  },
  {
    script: "exact-acp-antigravity.ts",
    shard: 1,
    timeoutMinutes: 10,
    dumpParity: true,
    args: [probe("opencode_acp_probe"), { kind: "parity-dir", flag: "--node-dir" }],
  },
  {
    script: "compare-providers.ts",
    shard: 1,
    args: [probe("provider_probe")],
    checkSilentFailure: "providers",
  },
  { script: "compare-projections.ts", shard: 1, args: [probe("write_probe")] },
  { script: "compare-effects.ts", shard: 1, args: [probe("write_probe")] },
  { script: "compare-search.ts", shard: 1, args: [probe("write_probe")] },
  { script: "compare-schedule.ts", shard: 1, args: [probe("schedule_probe")] },
  {
    script: "compare-idle-compaction.ts",
    shard: 1,
    ifPresent: true,
    args: [probe("idle_compaction_probe")],
  },
  {
    script: "compare-provider-auto-update.ts",
    shard: 1,
    ifPresent: true,
    args: [probe("auto_update_probe")],
  },
  { script: "compare-settlement.ts", shard: 1, args: [probe("settlement_probe")] },
  socket("compare-settlement-socket.ts", 4),
  { script: "compare-streaming.ts", shard: 1, args: [probe("stream_probe")] },
  { script: "compare-terminal.ts", shard: 1, args: [probe("terminal_probe")] },
  {
    script: "compare-titles.ts",
    shard: 1,
    args: [probe("title_probe"), fake("fake_provider")],
  },

  // Shard 2: git, orchestrator, and write-core probes
  {
    script: "compare-git.ts",
    shard: 2,
    timeoutMinutes: 15,
    args: [probe("git_probe"), { kind: "out-dir", flag: "--out-dir" }],
  },
  {
    script: "compare-orchestrator.ts",
    shard: 2,
    timeoutMinutes: 15,
    args: [probe("orchestrator_probe")],
  },
  {
    script: "compare-writes.ts",
    shard: 2,
    timeoutMinutes: 18,
    args: [
      { kind: "flag", name: "--family", value: "all" },
      { kind: "rust-probe", flag: "--rust-probe", binary: "write_probe" },
      { kind: "out-dir", flag: "--out-dir" },
    ],
  },

  // Review guides.
  socket("compare-review-guide-socket.ts", 13, { timeoutMinutes: 10 }),
  socket("compare-data-loss-socket.ts", 13, { timeoutMinutes: 20, ifPresent: true }),
  socket("compare-storage-cleanup-socket.ts", 13, { timeoutMinutes: 10, ifPresent: true }),
  socket("compare-worktree-cleanup-socket.ts", 13, { timeoutMinutes: 15, ifPresent: true }),
  socket("compare-cleanup-merged-socket.ts", 13, { timeoutMinutes: 15, ifPresent: true }),
  socket("compare-cleanup-recovery-socket.ts", 13, { timeoutMinutes: 15, ifPresent: true }),
  socket("compare-cleanup-recreate-socket.ts", 13, { timeoutMinutes: 15, ifPresent: true }),
  socket("compare-provider-update-socket.ts", 13, { timeoutMinutes: 25, ifPresent: true }),

  // Shard 3: core server socket & HTTP comparisons
  socket("compare-access-socket.ts", 3),
  socket("compare-thread-workspace-socket.ts", 3, { timeoutMinutes: 12 }),
  socket("compare-assets-socket.ts", 3),
  socket("compare-attachments-socket.ts", 3),
  socket("compare-commands-socket.ts", 3),
  socket("compare-delete-socket.ts", 3),
  socket("compare-descriptor-socket.ts", 3),
  socket("compare-database-storage-socket.ts", 3, { ifPresent: true }),
  socket("compare-desktop-data.ts", 3),
  socket("compare-desktop-update.ts", 3),
  socket("compare-startup-socket.ts", 3),
  socket("compare-unsigned.ts", 3),
  socket("compare-web-client.ts", 3, { needs: ["client"] }),

  // Shard 4: settings, files, search, keybindings, and host state sockets
  socket("compare-files-socket.ts", 4),
  socket("compare-host-power.ts", 4),
  socket("compare-keybindings-socket.ts", 4),
  socket("compare-local-servers-socket.ts", 4),
  socket("compare-managed-folders-socket.ts", 4),
  socket("compare-path-socket.ts", 4),
  socket("compare-project-files-socket.ts", 4),
  socket("compare-project-search-socket.ts", 4),
  socket("compare-settings-fold-socket.ts", 4),
  socket("compare-settings-socket.ts", 4),
  socket("compare-settings-write-socket.ts", 4),
  socket("compare-agent-mcp-socket.ts", 4),
  socket("compare-mcp-gateway-socket.ts", 4),
  socket("compare-provider-settings-socket.ts", 4),
  socket("compare-settings-file-socket.ts", 4),

  // Shard 5: chat, MCP, preview, terminal, providers, devices, and thread search sockets
  socket("compare-chat-socket.ts", 5),
  socket("compare-command-output-socket.ts", 5, { ifPresent: true }),
  socket("compare-cleanup-socket.ts", 5, { args: [fake("fake_provider")] }),
  socket("compare-devices-socket.ts", 5),
  socket("compare-mcp-push-hooks-socket.ts", 5),
  socket("compare-mcp-attachments-socket.ts", 5),
  socket("compare-diagnostics-socket.ts", 5, {
    args: [{ kind: "probe", flag: "--monitor", binary: "ocean-resource-monitor" }],
  }),
  socket("compare-desktop-processes.ts", 5, {
    args: [{ kind: "probe", flag: "--monitor", binary: "ocean-resource-monitor" }],
  }),
  socket("compare-host-resources-socket.ts", 5),
  socket("compare-mcp-devices-socket.ts", 5),
  socket("compare-tools-list-socket.ts", 5),
  socket("compare-network-socket.ts", 5, {
    args: [{ kind: "flag", name: "--listen-on-network", value: "yes" }],
  }),
  socket("compare-mcp-isolation-socket.ts", 5),
  socket("compare-mcp-socket.ts", 5),
  socket("compare-preview-socket.ts", 5),
  socket("compare-provider-status-socket.ts", 5, { args: [fake("fake_cli")] }),
  socket("compare-reset-credit-socket.ts", 5),
  socket("compare-upload-feedback-socket.ts", 5),
  socket("compare-agent-sessions-socket.ts", 5),
  socket("compare-mcp-oauth-socket.ts", 5),
  socket("compare-agent-folders-socket.ts", 5),
  socket("compare-compact-socket.ts", 5),
  socket("compare-mcp-signin-socket.ts", 5),
  socket("compare-linked-threads-socket.ts", 5),
  socket("compare-outbox-prune-socket.ts", 5),
  socket("compare-thread-view-socket.ts", 5),
  socket("compare-resume-socket.ts", 5),
  socket("compare-steer-model-socket.ts", 5),
  socket("compare-limit-resume-socket.ts", 5),
  socket("compare-switch-provider-socket.ts", 5),
  socket("compare-provider-auth-socket.ts", 5, { args: [fake("fake_cli")] }),
  socket("compare-provider-signout-socket.ts", 5),
  socket("compare-provider-rows-socket.ts", 5),
  socket("compare-provider-install-socket.ts", 5, { args: [fake("fake_cli")] }),
  socket("compare-between-turns-socket.ts", 5, { timeoutMinutes: 10 }),
  socket("compare-claude-notices-socket.ts", 5),
  socket("compare-claude-goal-socket.ts", 5),
  socket("compare-claude-memory-socket.ts", 5),
  socket("compare-claude-monitor-socket.ts", 5),
  socket("compare-claude-plan-socket.ts", 5),
  socket("compare-claude-fresh-socket.ts", 5),
  socket("compare-retry-preparation-socket.ts", 5),
  socket("compare-answer-files-socket.ts", 5),
  socket("compare-ticket-routes-socket.ts", 5),
  socket("compare-blank-id-repair-socket.ts", 5),
  socket("compare-handoff-socket.ts", 5),
  socket("compare-rewind-handoff-socket.ts", 5),
  socket("compare-codex-items-socket.ts", 5),
  socket("compare-codex-wake-socket.ts", 5),
  socket("compare-antigravity-socket.ts", 5),
  socket("compare-mcp-apps-socket.ts", 5),
  socket("compare-opencode-mcp-socket.ts", 5),
  socket("compare-opencode-rewind-socket.ts", 5),
  socket("compare-opencode-rules-socket.ts", 5),
  socket("compare-opencode-status-socket.ts", 5),
  socket("compare-opencode-text-socket.ts", 5),
  socket("compare-opencode-turns-socket.ts", 5, { timeoutMinutes: 20 }),
  socket("compare-terminal-socket.ts", 5, { timeoutMinutes: 10 }),
  socket("compare-thread-search-socket.ts", 5),
  socket("compare-usage-socket.ts", 5),

  // Shard 6: git, worktrees, clones, diffs, launch, and review sockets
  socket("compare-clones-socket.ts", 6),
  socket("compare-diffs-socket.ts", 6),
  socket("compare-editors-socket.ts", 6),
  socket("compare-git-socket.ts", 6),
  socket("compare-launch-socket.ts", 6, { timeoutMinutes: 10 }),
  socket("compare-project-folders-socket.ts", 6),
  socket("compare-review-socket.ts", 6),
  socket("compare-worktrees-socket.ts", 6),
  socket("compare-workspace-folders-socket.ts", 6),
  socket("compare-task-folders-socket.ts", 6),
  socket("compare-task-folder-launch-socket.ts", 6, { timeoutMinutes: 10 }),
  socket("compare-task-folder-removal-socket.ts", 13, { timeoutMinutes: 15, ifPresent: true }),
  socket("compare-task-folder-checkpoints-socket.ts", 6, { timeoutMinutes: 10 }),
  socket("compare-layout-commands-socket.ts", 6),

  // Shard 7: GitHub reads, malformed responses, rate limits, and issues
  socket("compare-issues-socket.ts", 7),
  socket("compare-malformed-socket.ts", 7, { timeoutMinutes: 12 }),
  socket("compare-pull-requests-socket.ts", 7),
  socket("compare-rate-limits-socket.ts", 7),

  // Shard 8: trackers, stacked action, speed, and tracking sockets
  socket("compare-speed-socket.ts", 8),
  socket("compare-stacked-action-socket.ts", 8, { timeoutMinutes: 12 }),
  socket("compare-trackers-socket.ts", 8, { needs: ["openssl"] }),
  socket("compare-tracker-writes-socket.ts", 8, { needs: ["openssl"] }),
  socket("compare-tracking-socket.ts", 8),

  // Shard 9: codex recorded runs and crash recovery (first half)
  {
    id: "compare-runs.ts (codex 1/2)",
    script: "compare-runs.ts",
    shard: 9,
    timeoutMinutes: 12,
    fixtureSlice: "codex-1/2",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "codex" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (codex 1/2)",
    script: "compare-recovery.ts",
    shard: 9,
    timeoutMinutes: 20,
    fixtureSlice: "codex-1/2",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (codex 1/2)",
  },

  // Shard 10: codex recorded runs and crash recovery (second half)
  {
    id: "compare-runs.ts (codex 2/2)",
    script: "compare-runs.ts",
    shard: 10,
    timeoutMinutes: 12,
    fixtureSlice: "codex-2/2",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "codex" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (codex 2/2)",
    script: "compare-recovery.ts",
    shard: 10,
    timeoutMinutes: 20,
    fixtureSlice: "codex-2/2",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (codex 2/2)",
  },

  // Shards 11, 20, 21: full chat turn probe split by --scenario
  {
    id: "compare-turns.ts (1/3)",
    script: "compare-turns.ts",
    shard: 11,
    timeoutMinutes: 20,
    turnsSlice: "1/3",
    args: [probe("chat_probe"), fake("fake_provider")],
  },
  {
    id: "compare-turns.ts (2/3)",
    script: "compare-turns.ts",
    shard: 20,
    timeoutMinutes: 20,
    turnsSlice: "2/3",
    args: [probe("chat_probe"), fake("fake_provider")],
  },
  {
    id: "compare-turns.ts (3/3)",
    script: "compare-turns.ts",
    shard: 21,
    timeoutMinutes: 20,
    turnsSlice: "3/3",
    args: [probe("chat_probe"), fake("fake_provider")],
  },

  // Shard 12: GitHub writes, branch PRs, pull checkout, source control, and secret tokens
  socket("compare-branch-pr-socket.ts", 12, { timeoutMinutes: 10 }),
  socket("compare-settlement-pull-socket.ts", 12, { timeoutMinutes: 10 }),
  socket("compare-pull-checkout-socket.ts", 12, { timeoutMinutes: 10 }),
  socket("compare-pull-writes-socket.ts", 12, { timeoutMinutes: 12 }),
  socket("compare-secret-tokens-socket.ts", 12),
  socket("compare-discovery-socket.ts", 12),
  socket("compare-http-entrypoints-socket.ts", 12),
  socket("compare-bounded-flags-socket.ts", 12),
  socket("compare-source-control-socket.ts", 12, { timeoutMinutes: 10, needs: ["openssl"] }),

  // Shard 13: voice, filler cleanup, and speech secret sockets (downloads models)
  socket("compare-secrets-socket.ts", 13, {
    args: [{ kind: "empty-models", flag: "--models" }],
  }),
  socket("compare-voice-socket.ts", 13, {
    timeoutMinutes: 12,
    needs: ["models", "speech"],
    args: [
      { kind: "models-dir", flag: "--models" },
      { kind: "speech-wav", flag: "--speech" },
    ],
  }),
  socket("compare-filler-socket.ts", 13, {
    timeoutMinutes: 12,
    needs: ["models", "tagger", "speech", "ffmpeg"],
    args: [
      { kind: "models-dir", flag: "--models" },
      { kind: "tagger-dir", flag: "--tagger" },
      { kind: "speech-wav", flag: "--speech" },
    ],
  }),

  // Shard 14: claude recorded runs and crash recovery (1/4)
  {
    id: "compare-runs.ts (claude 1/4)",
    script: "compare-runs.ts",
    shard: 14,
    timeoutMinutes: 12,
    fixtureSlice: "claude-1/4",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "claudeAgent" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (claude 1/4)",
    script: "compare-recovery.ts",
    shard: 14,
    timeoutMinutes: 25,
    fixtureSlice: "claude-1/4",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (claude 1/4)",
  },

  // Shard 15: claude recorded runs and crash recovery (2/4)
  {
    id: "compare-runs.ts (claude 2/4)",
    script: "compare-runs.ts",
    shard: 15,
    timeoutMinutes: 12,
    fixtureSlice: "claude-2/4",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "claudeAgent" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (claude 2/4)",
    script: "compare-recovery.ts",
    shard: 15,
    timeoutMinutes: 25,
    fixtureSlice: "claude-2/4",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (claude 2/4)",
  },

  // Shard 18: claude recorded runs and crash recovery (3/4)
  {
    id: "compare-runs.ts (claude 3/4)",
    script: "compare-runs.ts",
    shard: 18,
    timeoutMinutes: 12,
    fixtureSlice: "claude-3/4",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "claudeAgent" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (claude 3/4)",
    script: "compare-recovery.ts",
    shard: 18,
    timeoutMinutes: 25,
    fixtureSlice: "claude-3/4",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (claude 3/4)",
  },

  // Shard 19: claude recorded runs and crash recovery (4/4)
  {
    id: "compare-runs.ts (claude 4/4)",
    script: "compare-runs.ts",
    shard: 19,
    timeoutMinutes: 12,
    fixtureSlice: "claude-4/4",
    args: [
      probe("run_probe"),
      { kind: "flag", name: "--driver", value: "claudeAgent" },
      { kind: "runs-traces", flag: "--keep" },
    ],
    checkSilentFailure: "runs",
  },
  {
    id: "compare-recovery.ts (claude 4/4)",
    script: "compare-recovery.ts",
    shard: 19,
    timeoutMinutes: 25,
    fixtureSlice: "claude-4/4",
    args: [probe("recovery_probe"), { kind: "runs-traces", flag: "--traces" }],
    checkSilentFailure: "recovery",
    dependsOn: "compare-runs.ts (claude 4/4)",
  },

  // Shard 16: Ocean's own MCP server and pull request watches
  socket("compare-mcp-calls-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-delegation-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-issues-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-projects-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-pulls-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-schedules-socket.ts", 16, { ifPresent: true }),
  socket("compare-mcp-secret-requests-socket.ts", 16, { ifPresent: true }),
  socket("compare-watch-socket.ts", 16, { ifPresent: true, timeoutMinutes: 12 }),

  // Shard 17: browser, guest links, scheduled tasks, triage and pull request sync
  socket("compare-browser-socket.ts", 17, { ifPresent: true, timeoutMinutes: 15 }),
  socket("compare-guest-socket.ts", 17, { ifPresent: true }),
  socket("compare-pull-sync-socket.ts", 17, { ifPresent: true }),
  socket("compare-scheduled-tasks-socket.ts", 17, { ifPresent: true, timeoutMinutes: 10 }),
  socket("compare-triage-socket.ts", 17, { ifPresent: true }),
  socket("compare-tunnel-socket.ts", 17, { ifPresent: true }),
];

function flagValue(args: ReadonlyArray<string>, name: string): string | undefined {
  const index = args.indexOf(name);
  return index === -1 ? undefined : args[index + 1];
}

function listDiskCompareScripts(): string[] {
  return NodeFS.readdirSync(COMPARE_DIR)
    .filter((name) => /^compare-.*\.ts$/.test(name))
    .sort();
}

function validateManifest(): string[] {
  const errors: string[] = [];
  const onDisk = new Set(listDiskCompareScripts());
  const listed = new Set<string>();
  const keys = new Set<string>();
  for (const spec of MANIFEST) {
    const key = specKey(spec);
    if (keys.has(key)) errors.push(`Duplicate manifest entry: ${key}`);
    keys.add(key);
    listed.add(spec.script);
    if (!spec.ifPresent && !NodeFS.existsSync(NodePath.join(COMPARE_DIR, spec.script))) {
      errors.push(`Manifest entry not found on disk: ${spec.script}`);
    }
    if (!Number.isInteger(spec.shard) || spec.shard < 1 || spec.shard > SHARD_COUNT) {
      errors.push(`Invalid shard ${spec.shard} for ${key} (expected 1..${SHARD_COUNT})`);
    }
    if (
      spec.dependsOn !== undefined &&
      !MANIFEST.some((other) => specKey(other) === spec.dependsOn && other.shard === spec.shard)
    ) {
      errors.push(`Missing same-shard dependsOn target ${spec.dependsOn} for ${key}`);
    }
  }
  for (const script of onDisk) {
    if (!listed.has(script) && !SUPERSEDED.has(script)) {
      errors.push(`Compare script missing from manifest: ${script}`);
    }
  }
  return errors;
}

function fixtureSliceList(slice: NonNullable<Spec["fixtureSlice"]>): string[] {
  const match = slice.match(/^(codex|claude)-(\d+)\/(\d+)$/);
  if (!match) throw new Error(`Invalid fixtureSlice: ${slice}`);
  const transcript = match[1] === "codex" ? "codex_transcript.ndjson" : "claude_transcript.ndjson";
  const part = Number(match[2]);
  const total = Number(match[3]);
  const fixturesDir = NodePath.join(REPO_ROOT, "apps", "server", "testkit", "fixtures");
  const all = NodeFS.readdirSync(fixturesDir)
    .filter((name) => NodeFS.existsSync(NodePath.join(fixturesDir, name, transcript)))
    .sort();
  return all.filter((_, index) => index % total === part - 1);
}

let cachedTurnScenarios: string[] | undefined;
function turnsScenarioSlice(slice: NonNullable<Spec["turnsSlice"]>): string[] {
  const match = slice.match(/^(\d+)\/(\d+)$/);
  if (!match) throw new Error(`Invalid turnsSlice: ${slice}`);
  const part = Number(match[1]);
  const total = Number(match[2]);
  if (!cachedTurnScenarios) {
    const scriptPath = NodePath.join(COMPARE_DIR, "compare-turns.ts");
    const listed = NodeChildProcess.spawnSync(process.execPath, [scriptPath, "--list-scenarios"], {
      cwd: REPO_ROOT,
      encoding: "utf8",
      maxBuffer: 16 * 1024 * 1024,
      timeout: 60_000,
    });
    if (listed.status !== 0) {
      throw new Error(
        `compare-turns.ts --list-scenarios failed (exit ${listed.status}): ${(listed.stderr || listed.stdout || "").trim().slice(-800)}`,
      );
    }
    cachedTurnScenarios = listed.stdout
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line.length > 0);
  }
  return cachedTurnScenarios.filter((_, index) => index % total === part - 1);
}

function sliceDirSuffix(slice: NonNullable<Spec["fixtureSlice"]>): string {
  return slice.replaceAll("/", "-of-");
}

function resolveBinary(binDir: string, name: string): string {
  const exe = process.platform === "win32" ? `${name}.exe` : name;
  const full = NodePath.join(binDir, exe);
  if (!NodeFS.existsSync(full)) {
    throw new Error(`Missing Rust binary '${exe}' in bin directory`);
  }
  return full;
}

function commandOnPath(command: string): boolean {
  const finder = process.platform === "win32" ? "where" : "which";
  const result = NodeChildProcess.spawnSync(finder, [command], { stdio: "ignore" });
  return result.status === 0;
}

function redactText(text: string, workDir: string | undefined): string {
  let out = text;
  const home = process.env.USERPROFILE ?? process.env.HOME;
  for (const [value, label] of [
    [workDir, "<work>"],
    [REPO_ROOT, "<repo>"],
    [home, "<home>"],
    [NodeOS.tmpdir(), "<tmp>"],
  ] as const) {
    if (!value || value.length < 3) continue;
    const normalized = value.replaceAll("\\", "/");
    out = out.replaceAll(value, label).replaceAll(normalized, label);
    out = out.replaceAll(value.replaceAll("\\", "\\\\"), label);
  }
  return out;
}

function sanitizeOutput(text: string, workDir: string | undefined): string {
  return redactText(text, workDir).slice(0, 1024 * 1024);
}

function extractFailureDetails(output: string): string[] {
  const details: string[] = [];
  const seen = new Set<string>();
  const lines = output.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i]!;
    const line = raw.trim();
    if (!/^(?:FAIL|DIFF|DIFFER|ONLY RUST|ERROR|SEARCH DIFF)\b/.test(line)) continue;
    let combined = line;
    // Include the first indented diff line so orchestrator/turns summaries show
    // the first differing field with both Node and Rust values.
    if (/^DIFFER\b/.test(line)) {
      for (let j = i + 1; j < lines.length; j += 1) {
        const nextRaw = lines[j]!;
        const next = nextRaw.trim();
        if (next.length === 0) continue;
        if (nextRaw.startsWith(" ") || nextRaw.startsWith("\t")) {
          combined = `${line} -> ${next}`;
        }
        break;
      }
    }
    if (/^FAIL\b/.test(line)) {
      const left = lines[i + 1]?.trim();
      const right = lines[i + 2]?.trim();
      if (left?.startsWith("node=") && right?.startsWith("rust=")) {
        try {
          const firstDifference = (a: unknown, b: unknown, path: string): string | undefined => {
            if (JSON.stringify(a) === JSON.stringify(b)) return undefined;
            if (a && b && typeof a === "object" && typeof b === "object") {
              const aa = a as Record<string, unknown>;
              const bb = b as Record<string, unknown>;
              for (const key of new Set([...Object.keys(aa), ...Object.keys(bb)])) {
                const found = firstDifference(aa[key], bb[key], `${path}.${key}`);
                if (found) return found;
              }
            }
            if (typeof a === "string" && typeof b === "string") {
              let at = 0;
              while (at < a.length && at < b.length && a[at] === b[at]) at++;
              return `${path} at ${at}: node=${JSON.stringify(a.slice(Math.max(0, at - 40), at + 160))} rust=${JSON.stringify(b.slice(Math.max(0, at - 40), at + 160))}`;
            }
            return `${path}: node=${JSON.stringify(a)} rust=${JSON.stringify(b)}`;
          };
          const expected = JSON.parse(left.slice(5));
          const actual = JSON.parse(right.slice(5));
          combined += ` -> ${firstDifference(expected, actual, "$")}`;
          if (
            line.startsWith("FAIL capabilities") &&
            expected?.value?.providers &&
            actual?.value?.providers
          ) {
            const names = (providers: Array<{ providerInstanceId: string }>) =>
              providers.map((p) => p.providerInstanceId).join(",");
            combined += `; provider ids node=${names(expected.value.providers)} rust=${names(actual.value.providers)}`;
          }
        } catch {
          // Keep the failure name when output is not JSON.
        }
      }
    }
    const clipped = combined.slice(0, 500);
    if (seen.has(clipped)) continue;
    seen.add(clipped);
    details.push(clipped);
    if (details.length >= 20) break;
  }
  if (details.length === 0) {
    const tail = lines
      .map((line) => line.trim())
      .filter((line) => line.length > 0)
      .slice(-12);
    for (const line of tail) details.push(line.slice(0, 300));
  }
  return details;
}

function parseCounts(
  spec: Spec,
  output: string,
): {
  passed: number;
  failed: number;
  knownDifferences: number;
  silentFailReason?: string | undefined;
} {
  let knownDifferences = 0;
  for (const match of output.matchAll(/KNOWN DIFFERENCE \((\d+)\):/g)) {
    knownDifferences += Number(match[1]);
  }
  const knownLineMatches = output.match(/^KNOWN /gm);
  if (knownLineMatches) knownDifferences += knownLineMatches.length;

  let silentFailReason: string | undefined;
  let passed = 0;
  let failed = 0;

  if (spec.checkSilentFailure === "providers") {
    const match = output.match(
      /Provider replay comparison:\s*equal=(\d+),\s*rust_only_ok=(\d+),\s*different=(\d+),\s*error=(\d+)/,
    );
    if (match) {
      passed = Number(match[1]) + Number(match[2]);
      failed = Number(match[3]) + Number(match[4]);
      if (failed > 0) silentFailReason = `${failed} provider replay difference(s) or error(s)`;
      return { passed, failed, knownDifferences, silentFailReason };
    }
    return {
      passed: 0,
      failed: 1,
      knownDifferences,
      silentFailReason: "missing provider replay summary line",
    };
  }

  if (spec.checkSilentFailure === "runs") {
    const match = output.match(/(\d+)\/(\d+)\s+recordings exact/);
    if (match) {
      passed = Number(match[1]);
      failed = Number(match[2]) - passed;
      if (failed > 0) silentFailReason = `${failed} recording(s) differed`;
      return { passed, failed, knownDifferences, silentFailReason };
    }
    return {
      passed: 0,
      failed: 1,
      knownDifferences,
      silentFailReason: "missing recordings summary line",
    };
  }

  if (spec.checkSilentFailure === "recovery") {
    const match = output.match(/(\d+)\/(\d+)\s+crash points exact/);
    if (match) {
      passed = Number(match[1]);
      failed = Number(match[2]) - passed;
      if (failed > 0) silentFailReason = `${failed} crash point(s) differed`;
      return { passed, failed, knownDifferences, silentFailReason };
    }
    return {
      passed: 0,
      failed: 1,
      knownDifferences,
      silentFailReason: "missing crash points summary line",
    };
  }

  const lines = output.split(/\r?\n/).reverse();
  let matched = false;
  for (const line of lines) {
    const voice = line.match(
      /Voice comparison:\s*(\d+)\s+passed,\s*(\d+)\s+differ only by the new Gemini flag,\s*(\d+)\s+failed\b/,
    );
    if (voice) {
      passed = Number(voice[1]);
      knownDifferences += Number(voice[2]);
      failed = Number(voice[3]);
      matched = true;
      break;
    }
    const secretsKnown = line.match(
      /^\s*(\d+)\s+identical,\s*(\d+)\s+known,\s*(\d+)\s+different\b/,
    );
    if (secretsKnown) {
      passed = Number(secretsKnown[1]);
      knownDifferences = Math.max(knownDifferences, Number(secretsKnown[2]));
      failed = Number(secretsKnown[3]);
      matched = true;
      break;
    }
    const exactParity = line.match(
      /Exact parity summary:\s*exact=(\d+),\s*diff=(\d+),\s*total=(\d+)/,
    );
    if (exactParity) {
      passed = Number(exactParity[1]);
      failed = Math.max(Number(exactParity[2]), Number(exactParity[3]) - Number(exactParity[1]));
      matched = true;
      break;
    }
    const unsigned = line.match(
      /^\s*(\d+)\s+identical,\s*(\d+)\s+differ only by features Rust does not offer yet,\s*(\d+)\s+sockets refused both ways,\s*(\d+)\s+different\b/,
    );
    if (unsigned) {
      passed = Number(unsigned[1]) + Number(unsigned[3]);
      knownDifferences += Number(unsigned[2]);
      failed = Number(unsigned[4]);
      matched = true;
      break;
    }
    const desktop = line.match(
      /^\s*(\d+)\s+identical,\s*(\d+)\s+checks held,\s*(\d+)\s+different\b/,
    );
    if (desktop) {
      passed = Number(desktop[1]) + Number(desktop[2]);
      failed = Number(desktop[3]);
      matched = true;
      break;
    }
    const passFail = line.match(/:\s*(\d+)\s+passed,\s*(\d+)\s+failed\b/);
    if (passFail) {
      passed = Number(passFail[1]);
      failed = Number(passFail[2]);
      const extraOnlyRust = line.match(/Commands or requests only Rust made:\s*(\d+)/);
      if (extraOnlyRust) failed += Number(extraOnlyRust[1]);
      matched = true;
      break;
    }
    const identicalDiff = line.match(/^\s*(\d+)\s+identical,\s*(\d+)\s+different\b/);
    if (identicalDiff) {
      passed = Number(identicalDiff[1]);
      failed = Number(identicalDiff[2]);
      matched = true;
      break;
    }
    const exactTotal = line.match(
      /^\s*(\d+)\/(\d+)\s+(?:title cases|chat scenarios|streams) exact\b/,
    );
    if (exactTotal) {
      passed = Number(exactTotal[1]);
      failed = Number(exactTotal[2]) - passed;
      matched = true;
      break;
    }
    const effectParity = line.match(
      /Effect parity:\s*(\d+)\/(\d+)\s+operations exact,\s*(\d+)\s+differ\b/,
    );
    if (effectParity) {
      passed = Number(effectParity[1]);
      failed = Math.max(Number(effectParity[2]) - Number(effectParity[1]), Number(effectParity[3]));
      matched = true;
      break;
    }
    const codexAudio = line.match(
      /^\s*(\d+)\s+files,\s*\d+\s+taken as audio by Node,\s*(\d+)\s+differ\b/,
    );
    if (codexAudio) {
      const total = Number(codexAudio[1]);
      failed = Number(codexAudio[2]);
      passed = total - failed;
      matched = true;
      break;
    }
    const passedDiffered = line.match(/Summary:\s*(\d+)\s+passed,\s*(\d+)\s+differed\b/);
    if (passedDiffered) {
      passed = Number(passedDiffered[1]);
      failed = Number(passedDiffered[2]);
      matched = true;
      break;
    }
    const eqDiff = line.match(/\bpassed=(\d+),\s*failed=(\d+)\b/);
    if (eqDiff) {
      passed = Number(eqDiff[1]);
      failed = Number(eqDiff[2]);
      matched = true;
      break;
    }
    const proj = line.match(/\bexact=(\d+),\s*diff=(\d+),\s*error=(\d+)\b/);
    if (proj) {
      passed = Number(proj[1]);
      failed = Number(proj[2]) + Number(proj[3]);
      matched = true;
      break;
    }
  }

  if (!matched) {
    const exactSuites = [
      ...output.matchAll(
        /^\[(?:acp|antigravity)\]\s*exact=(\d+),\s*diff=(\d+),\s*errors=(\d+),\s*total=(\d+)/gm,
      ),
    ];
    if (exactSuites.length > 0) {
      for (const m of exactSuites) {
        passed += Number(m[1]);
        failed += Number(m[2]) + Number(m[3]);
      }
      matched = true;
    }
  }

  if (!matched) {
    const skillSummaries = [
      ...output.matchAll(/:\s*(\d+)\s+skills and (\d+)\s+prompts,\s*(\d+)\s+differ\b/g),
    ];
    if (skillSummaries.length > 0) {
      for (const m of skillSummaries) {
        const total = Number(m[1]) + Number(m[2]);
        const diff = Number(m[3]);
        passed += total - diff;
        failed += diff;
      }
      matched = true;
    }
  }

  if (!matched) {
    const searchText = output.match(/search-text parity:\s*total=(\d+)[^,\r\n]*,\s*diff=(\d+)/);
    const searchFts = output.match(/FTS5 search parity:\s*queries=(\d+),\s*diff=(\d+)/);
    if (searchText || searchFts) {
      if (searchText) {
        passed += Number(searchText[1]) - Number(searchText[2]);
        failed += Number(searchText[2]);
      }
      if (searchFts) {
        passed += Number(searchFts[1]) - Number(searchFts[2]);
        failed += Number(searchFts[2]);
      }
      matched = true;
    }
  }

  if (!matched) {
    const caseSummaries = [...output.matchAll(/:\s*(\d+)\s+cases,\s*(\d+)\s+differ\b/g)];
    if (caseSummaries.length > 0) {
      for (const m of caseSummaries) {
        const total = Number(m[1]);
        const diff = Number(m[2]);
        passed += total - diff;
        failed += diff;
      }
      matched = true;
    }
  }

  if (!matched) {
    const passLines = output.match(/^(?:PASS|exact) /gm)?.length ?? 0;
    const failLines = output.match(/^(?:FAIL|DIFF|DIFFER|ERROR) /gm)?.length ?? 0;
    passed = passLines;
    failed = failLines;
  }

  return { passed, failed, knownDifferences, silentFailReason };
}

type RunContext = {
  readonly binDir: string;
  readonly workDir: string;
  readonly modelsDir?: string | undefined;
  readonly taggerDir?: string | undefined;
  readonly speechWav?: string | undefined;
  readonly tracesDir: string;
  readonly parityDir: string;
};

function missingPrerequisite(spec: Spec, ctx: RunContext): string | undefined {
  for (const need of spec.needs ?? []) {
    if (need === "models" && (!ctx.modelsDir || !NodeFS.existsSync(ctx.modelsDir))) {
      return "speech models directory not provided";
    }
    if (need === "tagger" && (!ctx.taggerDir || !NodeFS.existsSync(ctx.taggerDir))) {
      return "cleanup tagger directory not provided";
    }
    if (need === "speech" && (!ctx.speechWav || !NodeFS.existsSync(ctx.speechWav))) {
      return "speech WAV file not provided";
    }
    if (need === "ffmpeg" && !commandOnPath("ffmpeg")) {
      return "ffmpeg not found on PATH";
    }
    if (need === "openssl" && !commandOnPath("openssl")) {
      return "openssl not found on PATH";
    }
    if (need === "client") {
      const clientIndex = NodePath.join(
        REPO_ROOT,
        "apps",
        "server",
        "dist",
        "client",
        "index.html",
      );
      if (!NodeFS.existsSync(clientIndex)) {
        return "apps/server/dist/client/index.html missing";
      }
    }
  }
  return undefined;
}

function buildArgs(spec: Spec, ctx: RunContext, attemptTag: string): string[] {
  const argv: string[] = [];
  for (const entry of spec.args) {
    if (entry.kind === "flag") {
      argv.push(entry.name, entry.value);
      continue;
    }
    switch (entry.kind) {
      case "rust-bin":
      case "probe":
      case "rust-probe":
      case "fake":
        argv.push(entry.flag, resolveBinary(ctx.binDir, entry.binary!));
        break;
      case "work-dir": {
        const dir = NodePath.join(ctx.workDir, `${spec.script.replace(/\.ts$/, "")}-${attemptTag}`);
        NodeFS.mkdirSync(dir, { recursive: true });
        argv.push(entry.flag, dir);
        break;
      }
      case "out-dir": {
        const dir = NodePath.join(
          ctx.workDir,
          `${spec.script.replace(/\.ts$/, "")}-out-${attemptTag}`,
        );
        NodeFS.mkdirSync(dir, { recursive: true });
        argv.push(entry.flag, dir);
        break;
      }
      case "empty-models": {
        const dir = NodePath.join(ctx.workDir, "empty-models");
        NodeFS.mkdirSync(dir, { recursive: true });
        argv.push(entry.flag, dir);
        break;
      }
      case "models-dir":
        argv.push(entry.flag, NodePath.resolve(ctx.modelsDir!));
        break;
      case "tagger-dir":
        argv.push(entry.flag, NodePath.resolve(ctx.taggerDir!));
        break;
      case "speech-wav":
        argv.push(entry.flag, NodePath.resolve(ctx.speechWav!));
        break;
      case "runs-traces": {
        const dir = spec.fixtureSlice
          ? `${ctx.tracesDir}-${sliceDirSuffix(spec.fixtureSlice)}`
          : ctx.tracesDir;
        if (entry.flag === "--keep") {
          NodeFS.rmSync(dir, { recursive: true, force: true });
        }
        NodeFS.mkdirSync(dir, { recursive: true });
        argv.push(entry.flag, dir);
        break;
      }
      case "parity-dir":
        argv.push(entry.flag, ctx.parityDir);
        break;
      case "parity-opencode-dir":
        argv.push(entry.flag, NodePath.join(ctx.parityDir, "opencode"));
        break;
    }
  }
  if (spec.fixtureSlice) {
    argv.push("--fixture", fixtureSliceList(spec.fixtureSlice).join(","));
  }
  if (spec.turnsSlice) {
    argv.push("--scenario", turnsScenarioSlice(spec.turnsSlice).join(","));
  }
  return argv;
}

function killProcessTree(pid: number): void {
  if (process.platform === "win32") {
    NodeChildProcess.spawnSync("taskkill", ["/T", "/F", "/PID", String(pid)], {
      stdio: "ignore",
    });
    return;
  }
  try {
    process.kill(pid, "SIGKILL");
  } catch {
    // Already exited.
  }
}

async function runOnce(
  spec: Spec,
  ctx: RunContext,
  attemptTag: string,
): Promise<{
  ok: boolean;
  exitCode: number | null;
  timedOut: boolean;
  durationMs: number;
  output: string;
  passed: number;
  failed: number;
  knownDifferences: number;
  reason?: string | undefined;
  failureDetails: string[];
}> {
  const scriptPath = NodePath.join(COMPARE_DIR, spec.script);
  const scriptArgs = buildArgs(spec, ctx, attemptTag);
  const timeoutMs = (spec.timeoutMinutes ?? DEFAULT_TIMEOUT_MINUTES) * 60_000;
  const startedAt = Date.now();

  return await new Promise((resolve) => {
    const chunks: Buffer[] = [];
    let timedOut = false;
    const child = NodeChildProcess.spawn(process.execPath, [scriptPath, ...scriptArgs], {
      cwd: REPO_ROOT,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });
    const timer = setTimeout(() => {
      timedOut = true;
      if (child.pid !== undefined) killProcessTree(child.pid);
    }, timeoutMs);
    timer.unref();

    const push = (chunk: Buffer) => {
      chunks.push(chunk);
    };
    child.stdout?.on("data", push);
    child.stderr?.on("data", push);

    const finish = (exitCode: number | null, spawnError?: Error) => {
      clearTimeout(timer);
      const durationMs = Date.now() - startedAt;
      const rawOutput =
        Buffer.concat(chunks).toString("utf8") +
        (spawnError ? `\n[runner spawn error] ${spawnError.message}\n` : "");
      const output = sanitizeOutput(rawOutput, ctx.workDir);
      const counts = parseCounts(spec, rawOutput);
      let ok = exitCode === 0 && !timedOut && spawnError === undefined;
      let reason: string | undefined;
      if (spawnError) reason = `spawn error: ${spawnError.message}`;
      else if (timedOut) {
        reason = `timed out after ${spec.timeoutMinutes ?? DEFAULT_TIMEOUT_MINUTES}m`;
      } else if (exitCode !== 0) reason = `exit code ${exitCode}`;
      else if (counts.silentFailReason) {
        ok = false;
        reason = counts.silentFailReason;
      } else if (counts.passed === 0 && counts.failed === 0) {
        ok = false;
        reason = "parsed 0 checks from output";
      }
      resolve({
        ok,
        exitCode,
        timedOut,
        durationMs,
        output,
        passed: counts.passed,
        failed: ok ? counts.failed : Math.max(1, counts.failed),
        knownDifferences: counts.knownDifferences,
        reason: reason ? redactText(reason, ctx.workDir) : undefined,
        failureDetails: ok ? [] : extractFailureDetails(output),
      });
    };

    child.on("error", (error) => finish(null, error));
    child.on("close", (code) => finish(code));
  });
}

function writeLog(file: string, content: string): void {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, content, "utf8");
}

function formatDuration(ms: number): string {
  const totalSeconds = Math.round(ms / 1000);
  if (totalSeconds < 60) return `${totalSeconds}s`;
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${seconds}s`;
}

function escapeMarkdown(text: string): string {
  return text.replaceAll("|", "\\|").replaceAll("\r", " ").replaceAll("\n", " ");
}

function scriptExists(spec: Spec): boolean {
  return NodeFS.existsSync(NodePath.join(COMPARE_DIR, spec.script));
}

function needsVoiceAssets(spec: Spec): boolean {
  return (
    spec.needs?.some(
      (item) => item === "models" || item === "tagger" || item === "speech" || item === "ffmpeg",
    ) ?? false
  );
}

function parseOnlyList(raw: string): Spec[] {
  const names = raw
    .split(",")
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
  if (names.length === 0) {
    throw new Error("No scripts specified in --only / only: list.");
  }
  const picked: Spec[] = [];
  const seen = new Set<string>();
  for (const name of names) {
    const matches = MANIFEST.filter(
      (entry) => (specKey(entry) === name || entry.script === name) && scriptExists(entry),
    );
    if (matches.length === 0) {
      throw new Error(`Unknown compare script: ${name}`);
    }
    for (const match of matches) {
      // Include a dependency slice (e.g. compare-runs.ts) when its consumer is selected alone.
      if (match.dependsOn !== undefined) {
        const dep = MANIFEST.find(
          (entry) => specKey(entry) === match.dependsOn && scriptExists(entry),
        );
        if (dep && !seen.has(specKey(dep))) {
          seen.add(specKey(dep));
          picked.push(dep);
        }
      }
      const key = specKey(match);
      if (!seen.has(key)) {
        seen.add(key);
        picked.push(match);
      }
    }
  }
  return picked;
}

function parseDirectiveLine(message: string, label: string): string {
  const match = message.match(new RegExp(`^${label}:\\s*(.+)$`, "im"));
  return match?.[1]?.trim() ?? "";
}

function planRun(args: ReadonlyArray<string>): void {
  const manifestErrors = validateManifest();
  if (manifestErrors.length > 0) {
    for (const err of manifestErrors) console.error(`ERROR: ${err}`);
    process.exitCode = 1;
    return;
  }

  const msgFile = flagValue(args, "--commit-message-file");
  const message = msgFile && NodeFS.existsSync(msgFile) ? NodeFS.readFileSync(msgFile, "utf8") : "";
  const onlyInput = flagValue(args, "--only-input")?.trim() ?? "";
  const testsInput = flagValue(args, "--tests-input")?.trim() ?? "";
  const onlyRaw = onlyInput || parseDirectiveLine(message, "only");
  const testsRaw = testsInput || parseDirectiveLine(message, "tests");

  const crates = testsRaw
    .split(",")
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
  for (const crate of crates) {
    if (!/^[a-z0-9_-]+$/.test(crate)) {
      throw new Error(`Invalid crate name in tests: '${crate}'`);
    }
    if (!NodeFS.existsSync(NodePath.join(REPO_ROOT, "rust", crate, "Cargo.toml"))) {
      throw new Error(`Unknown Rust crate in tests: '${crate}' (missing rust/${crate}/Cargo.toml)`);
    }
  }

  const isShort = onlyRaw.length > 0 || crates.length > 0;
  let onlyScripts: Spec[] = [];
  let matrixInclude: Array<{
    shard: number;
    id: string;
    scripts: string;
    needs_voice: boolean;
  }> = [];

  if (isShort) {
    if (onlyRaw.length > 0) {
      onlyScripts = parseOnlyList(onlyRaw);
      // Group each dependsOn chain into one bucket so both stay on the same machine.
      const buckets: Spec[][] = [];
      const bucketOf = new Map<string, Spec[]>();
      for (const spec of onlyScripts) {
        const key = specKey(spec);
        const parent = spec.dependsOn ? bucketOf.get(spec.dependsOn) : undefined;
        if (parent) {
          parent.push(spec);
          bucketOf.set(key, parent);
        } else {
          const bucket = [spec];
          buckets.push(bucket);
          bucketOf.set(key, bucket);
        }
      }
      const machineCount = Math.min(4, buckets.length);
      const assigned: Spec[][] = Array.from({ length: machineCount }, () => []);
      for (let i = 0; i < buckets.length; i++) {
        // First one per machine, then round-robin to spread load evenly.
        assigned[i % machineCount]!.push(...buckets[i]!);
      }
      matrixInclude = assigned.map((group, index) => ({
        shard: index + 1,
        id: `short-${index + 1}`,
        scripts: group.map(specKey).join(","),
        needs_voice: group.some(needsVoiceAssets),
      }));
    }
  } else {
    for (let shard = 1; shard <= SHARD_COUNT; shard++) {
      const present = MANIFEST.filter((entry) => entry.shard === shard && scriptExists(entry));
      if (present.length === 0) continue;
      matrixInclude.push({
        shard,
        id: String(shard),
        scripts: "",
        needs_voice: present.some(needsVoiceAssets),
      });
    }
  }

  const outputs = {
    is_short: isShort ? "true" : "false",
    run_check: !isShort || crates.length > 0 ? "true" : "false",
    run_compare: !isShort || onlyScripts.length > 0 ? "true" : "false",
    only_scripts: onlyScripts.map(specKey).join(","),
    test_crates: crates.join(" "),
    matrix: JSON.stringify({ include: matrixInclude }),
  };

  console.log(
    isShort
      ? `Plan: SHORT RUN (${onlyScripts.length} script(s), ${matrixInclude.length} shard(s), test crates: ${crates.length > 0 ? crates.join(", ") : "none"})`
      : `Plan: FULL RUN (${SHARD_COUNT} shards, workspace cargo test & clippy)`,
  );
  if (onlyScripts.length > 0) {
    for (const item of matrixInclude) {
      console.log(`  ${item.id}: ${item.scripts}`);
    }
  }

  const outputFile = flagValue(args, "--github-output");
  if (outputFile) {
    const lines = Object.entries(outputs).map(([key, value]) => `${key}=${value}`);
    NodeFS.appendFileSync(outputFile, `${lines.join("\n")}\n`, "utf8");
  }
}

function buildSummaryMarkdown(
  reports: ReadonlyArray<ShardReport>,
  extra: {
    readonly checkResult?: string | undefined;
    readonly buildResult?: string | undefined;
    readonly onlyScripts?: ReadonlyArray<string> | undefined;
    readonly checkDetails?: string | undefined;
    readonly commitSha?: string | undefined;
    readonly branch?: string | undefined;
    readonly runUrl?: string | undefined;
    readonly runNumber?: string | undefined;
  },
): {
  markdown: string;
  failedScripts: string[];
  unstableScripts: string[];
  notRunScripts: string[];
} {
  const isShort = extra.onlyScripts !== undefined;
  const reported = reports.flatMap((report) => report.results);
  const seenScripts = new Set(reported.map((row) => row.script));
  const missingResults: ScriptResult[] = [];
  if (extra.checkResult !== undefined || extra.buildResult !== undefined) {
    const expected = isShort
      ? extra
          .onlyScripts!.map((name) => MANIFEST.find((spec) => specKey(spec) === name))
          .filter((spec): spec is Spec => spec !== undefined)
      : MANIFEST.filter(scriptExists);
    for (const spec of expected) {
      const key = specKey(spec);
      if (seenScripts.has(key)) continue;
      missingResults.push({
        script: key,
        shard: spec.shard,
        status: "not_run",
        passed: 0,
        failed: 0,
        knownDifferences: 0,
        durationMs: 0,
        retried: false,
        reason: isShort
          ? "short-run shard cancelled or did not report"
          : `shard ${spec.shard} cancelled or did not report`,
      });
    }
  }

  const allResults = [...reported, ...missingResults].toSorted(
    (a, b) => a.shard - b.shard || a.script.localeCompare(b.script),
  );

  let totalPassed = 0;
  let totalFailed = 0;
  let totalKnown = 0;
  let totalUnstable = 0;
  let totalNotRun = 0;
  let totalDurationMs = 0;
  const failedScripts: string[] = [];
  const unstableScripts: string[] = [];
  const notRunScripts: string[] = [];

  const title = isShort
    ? `# SHORT RUN: ${extra.onlyScripts!.length} scripts`
    : "# Rust Compare Summary";
  const lines: string[] = [title, ""];
  if (extra.commitSha || extra.branch || extra.runUrl) {
    const parts: string[] = [];
    if (extra.branch) parts.push(`branch=\`${extra.branch}\``);
    if (extra.commitSha) parts.push(`commit=\`${extra.commitSha.slice(0, 11)}\``);
    if (extra.runNumber) parts.push(`run=#${extra.runNumber}`);
    if (extra.runUrl) parts.push(`[view](${extra.runUrl})`);
    lines.push(parts.join(" | "), "");
  }
  if (extra.checkResult || extra.buildResult) {
    lines.push(
      `Jobs: check=\`${extra.checkResult ?? "unknown"}\`, build=\`${extra.buildResult ?? "unknown"}\``,
      "",
    );
  }
  if (allResults.length > 0) {
    lines.push(
      "| Script | Passed | Failed | Known differences | Unstable | Time |",
      "| --- | ---: | ---: | ---: | ---: | ---: |",
    );
  } else {
    lines.push("_No comparison scripts selected._");
  }

  for (const row of allResults) {
    totalPassed += row.passed;
    totalFailed += row.status === "failed" ? Math.max(1, row.failed) : row.failed;
    totalKnown += row.knownDifferences;
    totalDurationMs += row.durationMs;
    const isUnstable = row.status === "unstable";
    if (isUnstable) {
      totalUnstable += 1;
      unstableScripts.push(row.script);
    }
    if (row.status === "failed") failedScripts.push(row.script);
    if (row.status === "not_run") {
      totalNotRun += 1;
      notRunScripts.push(row.script);
    }
    const retryNote =
      row.retried && row.status === "failed" && row.firstDurationMs !== undefined
        ? `, retried once (${formatDuration(row.firstDurationMs)} + ${formatDuration(row.durationMs - row.firstDurationMs)})`
        : row.retried && row.status === "failed"
          ? ", retried once"
          : "";
    const label =
      row.status === "not_run"
        ? `${row.script} (not run: ${escapeMarkdown(row.reason ?? "missing shard")})`
        : row.status === "skipped"
          ? `${row.script} (skipped: ${escapeMarkdown(row.reason ?? "missing prerequisite")})`
          : row.status === "failed"
            ? `${row.script} (FAIL: ${escapeMarkdown(row.reason ?? "failed")}${retryNote})`
            : row.script;
    const countCell = (value: number) => (row.status === "not_run" ? "-" : String(value));
    const timeCell = row.status === "not_run" ? "-" : formatDuration(row.durationMs);
    lines.push(
      `| ${label} | ${countCell(row.passed)} | ${countCell(row.failed)} | ${countCell(row.knownDifferences)} | ${isUnstable ? "yes" : row.retried ? "retried" : ""} | ${timeCell} |`,
    );
  }

  if (allResults.length > 0) {
    lines.push(
      `| **Total** | **${totalPassed}** | **${totalFailed}** | **${totalKnown}** | **${totalUnstable}** | **${formatDuration(totalDurationMs)}** |`,
    );
  }

  if (failedScripts.length > 0) {
    lines.push("", `**Failed (${failedScripts.length}):** ${failedScripts.join(", ")}`);
  }
  if (unstableScripts.length > 0) {
    lines.push("", `**Unstable (${unstableScripts.length}):** ${unstableScripts.join(", ")}`);
  }
  if (notRunScripts.length > 0) {
    lines.push("", `**Not run (${totalNotRun}):** ${notRunScripts.join(", ")}`);
  }

  const detailedFailures = allResults.filter(
    // An unstable script shows what its first attempt said.
    (row) =>
      (row.status === "failed" || row.status === "unstable") &&
      row.failureDetails &&
      row.failureDetails.length > 0,
  );
  if (detailedFailures.length > 0) {
    lines.push("", "## Failure details", "");
    for (const row of detailedFailures) {
      lines.push(`### ${row.script}`, "");
      for (const detail of row.failureDetails!) {
        lines.push(`- ${detail.replaceAll("`", "'")}`);
      }
      lines.push("");
    }
  }

  if (extra.checkDetails && extra.checkDetails.trim().length > 0) {
    lines.push(
      "",
      "## Rust test & clippy details",
      "",
      "```text",
      extra.checkDetails.trim(),
      "```",
    );
  }

  return { markdown: lines.join("\n") + "\n", failedScripts, unstableScripts, notRunScripts };
}

function escapeAnnotation(text: string): string {
  return text.replaceAll("%", "%25").replaceAll("\r", "%0D").replaceAll("\n", "%0A");
}

function emitShardAnnotations(report: ShardReport): void {
  if (!process.env.GITHUB_ACTIONS) return;
  const compact = report.results.map((r) => [
    r.script,
    r.status === "not_run" ? "n" : r.status[0],
    r.passed,
    r.failed,
    r.knownDifferences,
    r.durationMs,
    r.reason ? r.reason.slice(0, 80) : "",
    r.retried ? 1 : 0,
    r.firstDurationMs ?? 0,
  ]);
  console.log(
    `::notice title=rust-compare-shard-${report.shard}::${escapeAnnotation(JSON.stringify(compact))}`,
  );
  for (const r of report.results) {
    if (r.status === "failed") {
      const retryNote = r.retried ? " [retried once]" : "";
      const detail =
        r.failureDetails && r.failureDetails.length > 0
          ? ` | ${r.failureDetails.join(" ;; ")}`
          : "";
      console.log(
        `::error title=rust-compare-failed::${escapeAnnotation(`${r.script}: ${r.reason ?? "failed"}${retryNote}${detail}`.slice(0, 4000))}`,
      );
    } else if (r.status === "unstable") {
      console.log(
        `::warning title=rust-compare-unstable::${escapeAnnotation(`${r.script}: passed on retry (${r.reason ?? "first run failed"})`)}`,
      );
    }
  }
}

async function runShard(args: ReadonlyArray<string>): Promise<void> {
  const manifestErrors = validateManifest();
  if (manifestErrors.length > 0) {
    for (const err of manifestErrors) console.error(`ERROR: ${err}`);
    process.exitCode = 1;
    return;
  }

  const only = flagValue(args, "--only");
  const shardRaw = flagValue(args, "--shard");
  const binDir = flagValue(args, "--bin-dir");
  const workDir = flagValue(args, "--work-dir");
  const resultsDir = flagValue(args, "--results-dir");
  if (!binDir || !workDir || !resultsDir) {
    throw new Error("Pass --bin-dir <dir> --work-dir <dir> --results-dir <dir>");
  }
  const shard = shardRaw ? Number(shardRaw) : undefined;
  if (!only && (!shard || !Number.isInteger(shard) || shard < 1 || shard > SHARD_COUNT)) {
    throw new Error(`Pass --shard <1..${SHARD_COUNT}> or --only <compare-*.ts>`);
  }

  let selected: ReadonlyArray<Spec>;
  if (only) {
    selected = parseOnlyList(only);
  } else {
    selected = MANIFEST.filter((entry) => entry.shard === shard && scriptExists(entry));
  }

  NodeFS.mkdirSync(workDir, { recursive: true });
  NodeFS.mkdirSync(resultsDir, { recursive: true });
  const logsDir = NodePath.join(resultsDir, "logs");
  const failedLogsDir = NodePath.join(resultsDir, "failed-logs");
  const reportShard = shard ?? selected[0]?.shard ?? 0;
  const reportFile = NodePath.join(resultsDir, `shard-${reportShard}.json`);

  const ctx: RunContext = {
    binDir: NodePath.resolve(binDir),
    workDir: NodePath.resolve(workDir),
    modelsDir: flagValue(args, "--models-dir"),
    taggerDir: flagValue(args, "--tagger-dir"),
    speechWav: flagValue(args, "--speech-wav"),
    tracesDir: NodePath.join(NodePath.resolve(workDir), "runs-traces"),
    parityDir: NodePath.join(NodePath.resolve(workDir), "parity-dumps"),
  };

  let parityDumped = false;
  let parityDumpError: string | undefined;
  const ensureParityDumps = (): string | undefined => {
    if (parityDumped) return parityDumpError;
    parityDumped = true;
    NodeFS.rmSync(ctx.parityDir, { recursive: true, force: true });
    NodeFS.mkdirSync(ctx.parityDir, { recursive: true });
    console.log("RUN  dump-parity.ts --suite all");
    const dumped = NodeChildProcess.spawnSync(
      process.execPath,
      [NodePath.join(COMPARE_DIR, "dump-parity.ts"), "--out", ctx.parityDir, "--suite", "all"],
      { cwd: REPO_ROOT, encoding: "utf8", maxBuffer: 64 * 1024 * 1024, timeout: 5 * 60_000 },
    );
    if (dumped.status !== 0) {
      parityDumpError = `dump-parity.ts failed (exit ${dumped.status}): ${(dumped.stderr || dumped.stdout || "").trim().slice(-800)}`;
      console.error(`ERROR: ${parityDumpError}`);
    }
    return parityDumpError;
  };

  const results: ScriptResult[] = [];
  const flushReport = () => {
    NodeFS.writeFileSync(
      reportFile,
      JSON.stringify({ shard: reportShard, results }, null, 2),
      "utf8",
    );
  };

  for (const spec of selected) {
    const label = specKey(spec);
    const missing = missingPrerequisite(spec, ctx);
    if (missing) {
      console.log(`SKIP ${label}: ${missing}`);
      results.push({
        script: label,
        shard: spec.shard,
        status: "skipped",
        passed: 0,
        failed: 0,
        knownDifferences: 0,
        durationMs: 0,
        retried: false,
        reason: missing,
      });
      flushReport();
      continue;
    }

    if (spec.dumpParity) {
      const dumpErr = ensureParityDumps();
      if (dumpErr) {
        results.push({
          script: label,
          shard: spec.shard,
          status: "failed",
          passed: 0,
          failed: 1,
          knownDifferences: 0,
          durationMs: 0,
          retried: false,
          reason: redactText(dumpErr, ctx.workDir),
          failureDetails: [redactText(dumpErr, ctx.workDir)],
        });
        flushReport();
        continue;
      }
    }

    if (spec.dependsOn) {
      const prior = results.find((entry) => entry.script === spec.dependsOn);
      const tracesDir = spec.fixtureSlice
        ? `${ctx.tracesDir}-${sliceDirSuffix(spec.fixtureSlice)}`
        : ctx.tracesDir;
      if (prior && !NodeFS.existsSync(tracesDir)) {
        results.push({
          script: label,
          shard: spec.shard,
          status: "skipped",
          passed: 0,
          failed: 0,
          knownDifferences: 0,
          durationMs: 0,
          retried: false,
          reason: `dependency ${spec.dependsOn} did not produce traces`,
        });
        flushReport();
        continue;
      }
    }

    const logStem = label.replaceAll(/[^A-Za-z0-9._-]/g, "_");
    console.log(`RUN  ${label} (shard ${spec.shard})`);
    const first = await runOnce(spec, ctx, "try1");
    writeLog(NodePath.join(logsDir, `${logStem}.log`), first.output);

    if (first.ok) {
      console.log(
        `PASS ${label}: passed=${first.passed} failed=${first.failed} known=${first.knownDifferences} (${formatDuration(first.durationMs)})`,
      );
      results.push({
        script: label,
        shard: spec.shard,
        status: "passed",
        passed: first.passed,
        failed: first.failed,
        knownDifferences: first.knownDifferences,
        durationMs: first.durationMs,
        retried: false,
      });
      flushReport();
      continue;
    }

    if (first.timedOut) {
      // Do not burn another full timeout window retrying a script that already timed out.
      console.log(`FAIL ${label}: ${first.reason ?? "timed out"} (not retried)`);
      writeLog(NodePath.join(failedLogsDir, `${logStem}.log`), first.output);
      results.push({
        script: label,
        shard: spec.shard,
        status: "failed",
        passed: first.passed,
        failed: Math.max(1, first.failed),
        knownDifferences: first.knownDifferences,
        durationMs: first.durationMs,
        retried: false,
        reason: first.reason,
        failureDetails: first.failureDetails,
      });
      flushReport();
      continue;
    }

    // Retry once alone to expose flakiness as "unstable" rather than hiding it.
    console.log(
      `RETRY ${label}: first attempt failed (${first.reason ?? "failed"}); running once more alone`,
    );
    writeLog(NodePath.join(failedLogsDir, `${logStem}.log`), first.output);
    const second = await runOnce(spec, ctx, "try2");
    writeLog(NodePath.join(logsDir, `${logStem}.retry.log`), second.output);
    writeLog(NodePath.join(failedLogsDir, `${logStem}.retry.log`), second.output);

    const status: ScriptStatus = second.ok ? "unstable" : "failed";
    console.log(
      `${status.toUpperCase()} ${label}: passed=${second.passed} failed=${second.failed} known=${second.knownDifferences} retried=true (${formatDuration(first.durationMs)} + ${formatDuration(second.durationMs)})`,
    );
    results.push({
      script: label,
      shard: spec.shard,
      status,
      passed: second.passed,
      failed: second.failed,
      knownDifferences: second.knownDifferences,
      durationMs: first.durationMs + second.durationMs,
      firstDurationMs: first.durationMs,
      retried: true,
      reason: second.ok ? first.reason : (second.reason ?? first.reason),
      failureDetails: second.ok ? first.failureDetails : second.failureDetails,
    });
    flushReport();
  }

  emitShardAnnotations({ shard: reportShard, results });

  if (results.some((entry) => entry.status === "failed")) {
    process.exitCode = 1;
  }
}

function summarize(args: ReadonlyArray<string>): void {
  const resultsDir = flagValue(args, "--results-dir");
  if (!resultsDir || !NodeFS.existsSync(resultsDir)) {
    throw new Error("Pass --results-dir <dir>");
  }
  const summaryFile = flagValue(args, "--summary-file");
  const checkResult = flagValue(args, "--check-result");
  const buildResult = flagValue(args, "--build-result");
  const onlyRaw = flagValue(args, "--only-scripts");
  const isShortFlag = flagValue(args, "--is-short") === "true";
  const onlyScripts =
    isShortFlag || (onlyRaw !== undefined && onlyRaw.trim().length > 0)
      ? (onlyRaw ?? "")
          .split(",")
          .map((item) => item.trim())
          .filter((item) => item.length > 0)
      : undefined;
  const checkDetailsFile = flagValue(args, "--check-details-file");
  const checkDetails =
    checkDetailsFile && NodeFS.existsSync(checkDetailsFile)
      ? redactText(NodeFS.readFileSync(checkDetailsFile, "utf8"), undefined).slice(0, 64 * 1024)
      : undefined;
  const commitSha = flagValue(args, "--commit-sha") ?? process.env.GITHUB_SHA;
  const branch = flagValue(args, "--branch") ?? process.env.GITHUB_REF_NAME;
  const runId = flagValue(args, "--run-id") ?? process.env.GITHUB_RUN_ID;
  const runNumber = flagValue(args, "--run-number") ?? process.env.GITHUB_RUN_NUMBER;
  const runUrl = flagValue(args, "--run-url");
  const writeResultsDir = flagValue(args, "--write-results-dir");

  const files = NodeFS.readdirSync(resultsDir, { recursive: true })
    .map(String)
    .filter((file) => /(?:^|[\\/])shard-\d+\.json$/.test(file))
    .sort();

  const reports = files.map(
    (file) =>
      JSON.parse(NodeFS.readFileSync(NodePath.join(resultsDir, file), "utf8")) as ShardReport,
  );
  const { markdown, failedScripts, unstableScripts, notRunScripts } = buildSummaryMarkdown(
    reports,
    {
      checkResult,
      buildResult,
      onlyScripts,
      checkDetails,
      commitSha,
      branch,
      runUrl,
      runNumber,
    },
  );

  const checkFailed =
    checkResult !== undefined && checkResult !== "success" && checkResult !== "skipped";
  const buildFailed =
    buildResult !== undefined && buildResult !== "success" && buildResult !== "skipped";
  const status =
    failedScripts.length > 0 || notRunScripts.length > 0 || buildFailed || checkFailed
      ? "failed"
      : "passed";

  if (summaryFile) {
    NodeFS.appendFileSync(summaryFile, markdown, "utf8");
  }
  if (writeResultsDir) {
    NodeFS.mkdirSync(writeResultsDir, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(writeResultsDir, "summary.md"), markdown, "utf8");
    NodeFS.writeFileSync(
      NodePath.join(writeResultsDir, "meta.json"),
      JSON.stringify(
        {
          sourceCommit: commitSha ?? "",
          branch: branch ?? "",
          runId: runId ?? "",
          runNumber: runNumber ?? "",
          url: runUrl ?? "",
          shortRun: onlyScripts !== undefined,
          scriptCount: onlyScripts?.length ?? reports.reduce((n, r) => n + r.results.length, 0),
          checkResult: checkResult ?? "unknown",
          buildResult: buildResult ?? "unknown",
          status,
          failedScripts,
          unstableScripts,
          notRunScripts,
          finishedAt: new Date().toISOString(),
        },
        null,
        2,
      ) + "\n",
      "utf8",
    );
  }
  console.log(markdown);

  if (process.env.GITHUB_ACTIONS) {
    console.log(
      `::notice title=rust-compare-summary::${escapeAnnotation(
        `status=${status} short=${onlyScripts !== undefined} failed=${failedScripts.length} unstable=${unstableScripts.length} not_run=${notRunScripts.length} shards=${reports.length}/${onlyScripts !== undefined ? "short" : SHARD_COUNT}`,
      )}`,
    );
    if (notRunScripts.length > 0) {
      console.log(
        `::error title=rust-compare-not-run::${escapeAnnotation(notRunScripts.join(", ").slice(0, 2000))}`,
      );
    }
  }

  if (status === "failed") {
    process.exitCode = 1;
  }
}

function checkOnly(): void {
  const errors = validateManifest();
  if (errors.length > 0) {
    for (const err of errors) console.error(`ERROR: ${err}`);
    process.exitCode = 1;
    return;
  }
  let presentCount = 0;
  let optionalMissing = 0;
  for (let shard = 1; shard <= SHARD_COUNT; shard++) {
    const specs = MANIFEST.filter((entry) => entry.shard === shard);
    const present = specs.filter(scriptExists).map(specKey);
    const missing = specs.filter((entry) => !scriptExists(entry)).map(specKey);
    presentCount += present.length;
    optionalMissing += missing.length;
    const suffix = missing.length > 0 ? ` [not on this branch: ${missing.join(", ")}]` : "";
    console.log(`Shard ${shard} (${present.length}): ${present.join(", ")}${suffix}`);
  }
  console.log(
    `OK: ${presentCount} present entries (${optionalMissing} optional absent on this branch) mapped across ${SHARD_COUNT} shards (${SUPERSEDED.size} superseded: ${[...SUPERSEDED].join(", ")}).`,
  );
}

const args = process.argv.slice(2);
if (args.includes("--check")) {
  checkOnly();
} else if (args.includes("--plan")) {
  planRun(args);
} else if (args.includes("--summarize")) {
  summarize(args);
} else {
  await runShard(args);
}
