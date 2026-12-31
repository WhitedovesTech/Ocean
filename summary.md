# Rust Compare Summary

branch=`ci/rust-rust-joined8` | commit=`2488093793f` | run=#105 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52969071455)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-agent-tools.ts | 75 | 0 | 94 |  | 1m 46s |
| compare-claude-catalog.ts | 3615 | 0 | 0 |  | 7s |
| compare-claude-skills.ts | 140 | 0 | 0 |  | 2s |
| compare-codex-audio.ts | 297 | 0 | 0 |  | 2s |
| compare-effects.ts | 342 | 0 | 0 |  | 6s |
| compare-idle-compaction.ts | 34 | 0 | 0 |  | 1s |
| compare-projections.ts | 64 | 0 | 0 |  | 3m 13s |
| compare-provider-auto-update.ts | 18 | 0 | 0 |  | 0s |
| compare-providers.ts | 66 | 0 | 0 |  | 1m 49s |
| compare-pull-commands.ts | 20000 | 0 | 0 |  | 7s |
| compare-schedule.ts | 40000 | 0 | 0 |  | 8s |
| compare-search.ts | 15 | 0 | 0 |  | 3s |
| compare-settlement.ts | 12 | 0 | 0 |  | 1s |
| compare-streaming.ts | 4000 | 0 | 0 |  | 6s |
| compare-terminal.ts | 62 | 0 | 0 |  | 2s |
| compare-titles.ts | 17 | 0 | 0 |  | 3s |
| compare-watch.ts | 20000 | 0 | 0 |  | 15s |
| compare-webhooks.ts | 20000 | 0 | 0 |  | 3s |
| exact-acp-antigravity.ts (FAIL: dump-parity.ts failed (exit 1): chError: OpenCode replay frame mismatch at cursor 46 in scenario opencode2_adapter.     at OpenCodeReplayController.expectOutbound (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCodeAdapter.testkit.ts:195:15)     at try (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCode2Adapter.testkit.ts:192:26)     at MixedScheduler.<anonymous> (file:///<repo>/node_modules/.pnpm/effect@4.2.0_patch_hash=d4e_77763934b9b9cb78f3884d260b46da30/node_modules/effect/dist/internal/effect.js:874:7)     at dumpOpenCodeFork (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:963:26)     at dumpOpenCodeFork (definition) (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:749:33)) | 0 | 1 | 0 |  | 0s |
| exact-opencode-acp.ts (FAIL: dump-parity.ts failed (exit 1): chError: OpenCode replay frame mismatch at cursor 46 in scenario opencode2_adapter.     at OpenCodeReplayController.expectOutbound (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCodeAdapter.testkit.ts:195:15)     at try (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCode2Adapter.testkit.ts:192:26)     at MixedScheduler.<anonymous> (file:///<repo>/node_modules/.pnpm/effect@4.2.0_patch_hash=d4e_77763934b9b9cb78f3884d260b46da30/node_modules/effect/dist/internal/effect.js:874:7)     at dumpOpenCodeFork (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:963:26)     at dumpOpenCodeFork (definition) (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:749:33)) | 0 | 1 | 0 |  | 0s |
| compare-git.ts | 64 | 0 | 0 |  | 1m 5s |
| compare-orchestrator.ts | 56 | 0 | 0 |  | 1m 49s |
| compare-writes.ts | 62 | 0 | 0 |  | 10s |
| compare-access-socket.ts | 14 | 0 | 0 |  | 30s |
| compare-assets-socket.ts | 267 | 0 | 0 |  | 12s |
| compare-attachments-socket.ts | 36 | 0 | 0 |  | 5s |
| compare-commands-socket.ts | 57 | 0 | 0 |  | 16s |
| compare-database-storage-socket.ts | 3 | 0 | 0 |  | 7s |
| compare-delete-socket.ts | 6 | 0 | 0 |  | 29s |
| compare-descriptor-socket.ts | 127 | 0 | 0 |  | 4s |
| compare-desktop-data.ts | 83 | 0 | 0 |  | 47s |
| compare-desktop-update.ts | 35 | 0 | 0 |  | 25s |
| compare-startup-socket.ts | 15 | 0 | 0 |  | 9s |
| compare-thread-workspace-socket.ts | 54 | 0 | 0 |  | 1m 1s |
| compare-unsigned.ts (FAIL: exit code 1, retried once (3s + 3s)) | 234 | 6 | 0 | retried | 7s |
| compare-web-client.ts | 72 | 0 | 0 |  | 6s |
| compare-agent-mcp-socket.ts | 100 | 0 | 0 |  | 6s |
| compare-files-socket.ts | 173 | 0 | 2 |  | 13s |
| compare-host-power.ts | 6 | 0 | 0 |  | 4m 15s |
| compare-keybindings-socket.ts | 142 | 0 | 0 |  | 47s |
| compare-local-servers-socket.ts | 63 | 0 | 0 |  | 1m 31s |
| compare-managed-folders-socket.ts | 28 | 0 | 0 |  | 9s |
| compare-mcp-gateway-socket.ts | 4 | 0 | 0 |  | 5s |
| compare-path-socket.ts | 80 | 0 | 0 |  | 7s |
| compare-project-files-socket.ts | 88 | 0 | 0 |  | 11s |
| compare-project-search-socket.ts | 110 | 0 | 0 |  | 1m 29s |
| compare-provider-settings-socket.ts | 6 | 0 | 0 |  | 11s |
| compare-settings-file-socket.ts | 34 | 0 | 0 |  | 20s |
| compare-settings-fold-socket.ts | 4 | 0 | 0 |  | 8s |
| compare-settings-socket.ts | 48 | 0 | 0 |  | 8s |
| compare-settings-write-socket.ts | 234 | 0 | 0 |  | 11s |
| compare-settlement-socket.ts | 21 | 0 | 0 |  | 2m 35s |
| compare-agent-sessions-socket.ts | 8 | 0 | 0 |  | 8s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 40s |
| compare-cleanup-socket.ts | 29 | 0 | 0 |  | 11s |
| compare-command-output-socket.ts | 8 | 0 | 0 |  | 16s |
| compare-desktop-processes.ts | 1 | 0 | 0 |  | 10s |
| compare-devices-socket.ts | 131 | 0 | 0 |  | 1m 46s |
| compare-diagnostics-socket.ts | 20 | 0 | 4 |  | 20s |
| compare-host-resources-socket.ts | 2 | 0 | 0 |  | 6s |
| compare-mcp-attachments-socket.ts | 44 | 0 | 0 |  | 33s |
| compare-mcp-devices-socket.ts | 36 | 0 | 0 |  | 1m 24s |
| compare-mcp-isolation-socket.ts | 20 | 0 | 0 |  | 1m 44s |
| compare-mcp-oauth-socket.ts | 8 | 0 | 0 |  | 8s |
| compare-mcp-push-hooks-socket.ts | 35 | 0 | 0 |  | 1m 44s |
| compare-mcp-socket.ts | 200 | 0 | 0 |  | 49s |
| compare-network-socket.ts | 21 | 0 | 0 |  | 48s |
| compare-opencode-status-socket.ts | 687 | 0 | 0 |  | 2m 18s |
| compare-preview-socket.ts | 85 | 0 | 0 |  | 15s |
| compare-provider-auth-socket.ts | 88 | 0 | 0 | yes | 1m 34s |
| compare-provider-install-socket.ts | 31 | 0 | 0 |  | 17s |
| compare-provider-rows-socket.ts | 80 | 0 | 0 |  | 12s |
| compare-provider-signout-socket.ts | 15 | 0 | 0 |  | 57s |
| compare-provider-status-socket.ts | 139 | 0 | 0 |  | 24s |
| compare-reset-credit-socket.ts | 8 | 0 | 0 |  | 21s |
| compare-terminal-socket.ts | 62 | 0 | 0 |  | 53s |
| compare-thread-search-socket.ts | 13 | 0 | 0 |  | 9s |
| compare-tools-list-socket.ts | 10 | 0 | 0 |  | 10s |
| compare-upload-feedback-socket.ts | 3 | 0 | 0 |  | 9s |
| compare-usage-socket.ts | 12146 | 0 | 0 |  | 23s |
| compare-clones-socket.ts | 27 | 0 | 0 |  | 12s |
| compare-diffs-socket.ts | 12 | 0 | 0 |  | 20s |
| compare-editors-socket.ts | 34 | 0 | 0 |  | 6s |
| compare-git-socket.ts | 91 | 0 | 0 |  | 1m 10s |
| compare-launch-socket.ts | 65 | 0 | 0 |  | 1m 23s |
| compare-layout-commands-socket.ts | 16 | 0 | 0 |  | 5s |
| compare-project-folders-socket.ts | 23 | 0 | 0 |  | 1m 20s |
| compare-review-socket.ts | 131 | 0 | 0 |  | 1m 21s |
| compare-task-folder-checkpoints-socket.ts | 8 | 0 | 0 |  | 53s |
| compare-task-folder-launch-socket.ts | 11 | 0 | 0 |  | 29s |
| compare-task-folders-socket.ts | 26 | 0 | 0 |  | 15s |
| compare-workspace-folders-socket.ts | 15 | 0 | 0 |  | 8s |
| compare-worktrees-socket.ts | 72 | 0 | 0 |  | 47s |
| compare-issues-socket.ts | 57 | 0 | 21 |  | 27s |
| compare-malformed-socket.ts | 1909 | 0 | 7 |  | 3m 34s |
| compare-pull-requests-socket.ts | 151 | 0 | 22 |  | 1m 5s |
| compare-rate-limits-socket.ts | 74 | 0 | 9 |  | 50s |
| compare-speed-socket.ts | 65 | 0 | 16 |  | 28s |
| compare-stacked-action-socket.ts (FAIL: exit code 1, retried once (3m 14s + 3m 10s)) | 129 | 1 | 84 | retried | 6m 24s |
| compare-tracker-writes-socket.ts | 1845 | 0 | 22 |  | 1m 10s |
| compare-trackers-socket.ts | 154 | 0 | 13 |  | 41s |
| compare-tracking-socket.ts | 59 | 0 | 19 |  | 16s |
| compare-recovery.ts (codex 1/2) | 534 | 0 | 0 |  | 11m 4s |
| compare-runs.ts (codex 1/2) | 12 | 0 | 0 |  | 45s |
| compare-recovery.ts (codex 2/2) | 443 | 0 | 0 |  | 10m 41s |
| compare-runs.ts (codex 2/2) | 12 | 0 | 0 |  | 40s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (10m 40s + 10m 42s)) | 27 | 1 | 0 | retried | 21m 22s |
| compare-bounded-flags-socket.ts | 6 | 0 | 0 |  | 9s |
| compare-branch-pr-socket.ts | 36 | 0 | 38 |  | 3m 11s |
| compare-discovery-socket.ts | 28 | 0 | 0 |  | 15s |
| compare-http-entrypoints-socket.ts | 21 | 0 | 0 |  | 12s |
| compare-pull-checkout-socket.ts | 48 | 0 | 35 |  | 5m 20s |
| compare-pull-writes-socket.ts | 256 | 0 | 21 |  | 2m 32s |
| compare-secret-tokens-socket.ts | 56 | 0 | 12 |  | 59s |
| compare-settlement-pull-socket.ts | 3 | 0 | 0 |  | 2m 21s |
| compare-source-control-socket.ts | 114 | 0 | 49 |  | 1m 40s |
| compare-cleanup-merged-socket.ts | 29 | 0 | 0 |  | 4m 43s |
| compare-cleanup-recovery-socket.ts | 8 | 0 | 0 |  | 1m 17s |
| compare-cleanup-recreate-socket.ts | 9 | 0 | 0 |  | 1m 35s |
| compare-data-loss-socket.ts | 19 | 0 | 0 |  | 3m 33s |
| compare-filler-socket.ts | 9 | 0 | 0 |  | 35s |
| compare-provider-update-socket.ts | 45 | 0 | 0 |  | 1m 17s |
| compare-review-guide-socket.ts | 17 | 0 | 7 |  | 19s |
| compare-secrets-socket.ts | 17 | 0 | 2 |  | 6s |
| compare-storage-cleanup-socket.ts | 12 | 0 | 0 |  | 31s |
| compare-task-folder-removal-socket.ts | 13 | 0 | 0 |  | 3m 3s |
| compare-voice-socket.ts | 293 | 0 | 3 |  | 31s |
| compare-worktree-cleanup-socket.ts | 94 | 0 | 0 |  | 2m 54s |
| compare-recovery.ts (claude 1/4) | 399 | 0 | 0 |  | 9m 9s |
| compare-runs.ts (claude 1/4) | 10 | 0 | 0 |  | 31s |
| compare-recovery.ts (claude 2/4) | 637 | 0 | 0 |  | 14m 4s |
| compare-runs.ts (claude 2/4) | 9 | 0 | 0 |  | 39s |
| compare-agent-tools.ts (over MCP) (FAIL: exit code 1, retried once (2m 27s + 2m 26s)) | 74 | 1 | 121 | retried | 4m 52s |
| compare-mcp-calls-socket.ts | 45 | 0 | 0 |  | 1m 15s |
| compare-mcp-delegation-socket.ts | 79 | 0 | 1 |  | 1m 0s |
| compare-mcp-issues-socket.ts | 53 | 0 | 36 |  | 25s |
| compare-mcp-projects-socket.ts | 106 | 0 | 0 |  | 2m 1s |
| compare-mcp-pulls-socket.ts | 67 | 0 | 40 |  | 27s |
| compare-mcp-schedules-socket.ts | 39 | 0 | 1 |  | 30s |
| compare-mcp-secret-requests-socket.ts | 47 | 0 | 0 |  | 21s |
| compare-watch-socket.ts | 90 | 0 | 79 |  | 1m 2s |
| compare-browser-socket.ts | 83 | 0 | 0 |  | 40s |
| compare-guest-socket.ts | 31 | 0 | 0 |  | 3s |
| compare-pull-sync-socket.ts | 21 | 0 | 7 |  | 1m 29s |
| compare-scheduled-tasks-socket.ts | 90 | 0 | 3 |  | 1m 38s |
| compare-triage-socket.ts | 12 | 0 | 0 |  | 4s |
| compare-tunnel-socket.ts | 22 | 0 | 0 |  | 10s |
| compare-recovery.ts (claude 3/4) | 487 | 0 | 0 |  | 8m 56s |
| compare-runs.ts (claude 3/4) | 10 | 0 | 0 |  | 36s |
| compare-recovery.ts (claude 4/4) | 300 | 0 | 0 |  | 5m 36s |
| compare-runs.ts (claude 4/4) | 10 | 0 | 0 |  | 34s |
| compare-turns.ts (2/3) | 28 | 0 | 0 | yes | 13m 54s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (9m 14s + 8m 10s)) | 27 | 1 | 0 | retried | 17m 24s |
| **Total** | **134981** | **12** | **768** | **2** | **238m 44s** |

**Failed (7):** exact-acp-antigravity.ts, exact-opencode-acp.ts, compare-unsigned.ts, compare-stacked-action-socket.ts, compare-turns.ts (1/3), compare-agent-tools.ts (over MCP), compare-turns.ts (3/3)

**Unstable (2):** compare-provider-auth-socket.ts, compare-turns.ts (2/3)

## Failure details

### exact-acp-antigravity.ts

- dump-parity.ts failed (exit 1): chError: OpenCode replay frame mismatch at cursor 46 in scenario opencode2_adapter.
    at OpenCodeReplayController.expectOutbound (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCodeAdapter.testkit.ts:195:15)
    at try (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCode2Adapter.testkit.ts:192:26)
    at MixedScheduler.<anonymous> (file:///<repo>/node_modules/.pnpm/effect@4.2.0_patch_hash=d4e_77763934b9b9cb78f3884d260b46da30/node_modules/effect/dist/internal/effect.js:874:7)
    at dumpOpenCodeFork (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:963:26)
    at dumpOpenCodeFork (definition) (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:749:33)

### exact-opencode-acp.ts

- dump-parity.ts failed (exit 1): chError: OpenCode replay frame mismatch at cursor 46 in scenario opencode2_adapter.
    at OpenCodeReplayController.expectOutbound (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCodeAdapter.testkit.ts:195:15)
    at try (file:///<repo>/apps/server/src/orchestration-v2/Adapters/OpenCode2Adapter.testkit.ts:192:26)
    at MixedScheduler.<anonymous> (file:///<repo>/node_modules/.pnpm/effect@4.2.0_patch_hash=d4e_77763934b9b9cb78f3884d260b46da30/node_modules/effect/dist/internal/effect.js:874:7)
    at dumpOpenCodeFork (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:963:26)
    at dumpOpenCodeFork (definition) (file:///<repo>/apps/server/src/orchestration-v2/Adapters/dump-parity-fixtures.ts:749:33)

### compare-unsigned.ts

- GET /.well-known/ocean/environment by a made-up cookie
- node {"body":{"capabilities":{"accessTokenRenewal":true,"agentFeedback":true,"agentMcpServerUpdates":true,"attachmentUploads":true,"cloudMintKeyManifests":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environme
- rust {"body":{"capabilities":{"accessTokenRenewal":true,"attachmentUploads":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environmentName":true,"fileAttachments":{"maxUploadBytes":52428800},"gitLabIssueSummarie
- GET /.well-known/ocean/environment by nobody, forwarded
- node {"body":{"capabilities":{"accessTokenRenewal":true,"agentFeedback":true,"agentMcpServerUpdates":true,"attachmentUploads":true,"cloudMintKeyManifests":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environme
- rust {"body":{"capabilities":{"accessTokenRenewal":true,"attachmentUploads":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environmentName":true,"fileAttachments":{"maxUploadBytes":52428800},"gitLabIssueSummarie
- GET /.well-known/ocean/environment by a made-up token, forwarded
- node {"body":{"capabilities":{"accessTokenRenewal":true,"agentFeedback":true,"agentMcpServerUpdates":true,"attachmentUploads":true,"cloudMintKeyManifests":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environme
- rust {"body":{"capabilities":{"accessTokenRenewal":true,"attachmentUploads":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environmentName":true,"fileAttachments":{"maxUploadBytes":52428800},"gitLabIssueSummarie
- GET /.well-known/ocean/environment by a made-up cookie, forwarded
- node {"body":{"capabilities":{"accessTokenRenewal":true,"agentFeedback":true,"agentMcpServerUpdates":true,"attachmentUploads":true,"cloudMintKeyManifests":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environme
- rust {"body":{"capabilities":{"accessTokenRenewal":true,"attachmentUploads":true,"cloudVoiceTranscription":true,"commandOutputStreaming":true,"connectionProbe":true,"databaseStorage":true,"environmentIcon":true,"environmentName":true,"fileAttachments":{"maxUploadBytes":52428800},"gitLabIssueSummarie

### compare-provider-auth-socket.ts

- DIFFER  claude: code twice -> .error.operation: node="complete" rust="respond"

### compare-stacked-action-socket.ts

- ONLY RUST git -c core.untrackedCache=false diff-index -M --numstat -z 193965065471b62aa6fefd7a8de08b033901e4ae --

### compare-turns.ts (1/3)

- DIFFER claude/restart_active (only where session updates sit among the events) -> orchestration_command_receipts row 3 (node 6, rust 6): .result_sequence: node="43" rust="40"

### compare-agent-tools.ts (over MCP)

- FAIL one already open, made a draft: asked of GitHub -> $.0 at 2: node="[\"GET\",\"/repos/acme/widgets\",null]" rust="[\"POST\",\"ConvertPullRequestToDraft\",{\"pullRequestId\":\"PR_acme/widgets_7\"}]"

### compare-turns.ts (2/3)

- DIFFER server_crash (only where session updates sit among the events) -> Error: timed out waiting for run 2 to be completed

### compare-turns.ts (3/3)

- DIFFER delegated_parent_stop (only where session updates sit among the events) -> orchestration_command_receipts row 6 (node 10, rust 10): .result_sequence: node="56" rust="57"

