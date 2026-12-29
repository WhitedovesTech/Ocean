# SHORT RUN: 14 scripts

branch=`ci/rust-provider-fixes` | commit=`65f8c3f9b77` | run=#31 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52612446183)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-claude-catalog.ts | 3615 | 0 | 0 |  | 2s |
| compare-claude-skills.ts (FAIL: exit code 1, retried once (3s + 3s)) | 137 | 3 | 0 | retried | 6s |
| compare-codex-audio.ts | 297 | 0 | 0 |  | 3s |
| compare-providers.ts (FAIL: 1 provider replay difference(s) or error(s), retried once (2m 47s + 2m 44s)) | 65 | 1 | 0 | retried | 5m 31s |
| exact-acp-antigravity.ts (FAIL: dump-parity.ts failed (exit 1): [00:00:00.000] INFO (#1): Running database migrations [00:00:00.000] INFO (#1): Migrations ran successfully {   migrations: [     '1_OrchestrationEvents',     '2_OrchestrationCommandReceipts',     '3_CheckpointDiffBlobs',     '4_ProviderSessionRuntime',     '5_Projections',     '6_ProjectionThreadSessionRuntimeModeColumns',     '7_ProjectionThreadMessageAttachments',     '8_ProjectionThreadActivit) | 0 | 1 | 0 |  | 0s |
| exact-opencode-acp.ts (FAIL: dump-parity.ts failed (exit 1): [00:00:00.000] INFO (#1): Running database migrations [00:00:00.000] INFO (#1): Migrations ran successfully {   migrations: [     '1_OrchestrationEvents',     '2_OrchestrationCommandReceipts',     '3_CheckpointDiffBlobs',     '4_ProviderSessionRuntime',     '5_Projections',     '6_ProjectionThreadSessionRuntimeModeColumns',     '7_ProjectionThreadMessageAttachments',     '8_ProjectionThreadActivit) | 0 | 1 | 0 |  | 0s |
| compare-provider-status-socket.ts | 116 | 0 | 0 |  | 20s |
| compare-recovery.ts (codex) (FAIL: timed out after 15m, retried once (15m 0s + 15m 0s)) | 0 | 1 | 0 | retried | 30m 0s |
| compare-runs.ts (codex) | 25 | 0 | 0 |  | 59s |
| compare-turns.ts (FAIL: timed out after 18m, retried once (18m 0s + 18m 0s)) | 29 | 28 | 0 | retried | 36m 0s |
| compare-recovery.ts (claude 1/2) (FAIL: timed out after 15m, retried once (15m 0s + 15m 0s)) | 0 | 1 | 0 | retried | 30m 0s |
| compare-runs.ts (claude 1/2) | 20 | 0 | 0 |  | 1m 5s |
| compare-recovery.ts (claude 2/2) (FAIL: timed out after 15m, retried once (15m 0s + 15m 0s)) | 0 | 1 | 0 | retried | 30m 0s |
| compare-runs.ts (claude 2/2) | 19 | 0 | 0 |  | 1m 8s |
| **Total** | **4323** | **37** | **0** | **0** | **135m 14s** |

**Failed (8):** compare-claude-skills.ts, compare-providers.ts, exact-acp-antigravity.ts, exact-opencode-acp.ts, compare-recovery.ts (codex), compare-turns.ts, compare-recovery.ts (claude 1/2), compare-recovery.ts (claude 2/2)

## Failure details

### compare-claude-skills.ts

- DIFF full: names {"rust":["anthropic-skills:cloud","bare","block","bom","colons","crlf","extra","flagged:h","hidden","inline-one:e","local","locked:g","manual","numbers","off-one","one:a","one:b","one
- DIFF no-folder: names {"rust":["anthropic-skills:cloud","bare","block","bom","colons","crlf","hidden","inline-one:e","locked:g","manual","numbers","off-one","one:a","one:b","one:odd-name","only-user",
- DIFF injected-token: names {"rust":["bare","block","bom","colons","crlf","hidden","inline-one:e","local","locked:g","manual","numbers","off-one","one:a","one:b","one:odd-name","only-user","org","plain

### compare-providers.ts

- }
- }
- EQUAL        claudeAgent/web_search: nodeEvents=45 nodeRuns=1 nodeStatus=completed nodeItems=7 rustEvents=11 rustTerm=completed
- Provider replay comparison: equal=62, rust_only_ok=3, different=1, error=0 (driver=all).

### exact-acp-antigravity.ts

- dump-parity.ts failed (exit 1): [00:00:00.000] INFO (#1): Running database migrations
[00:00:00.000] INFO (#1): Migrations ran successfully {
  migrations: [
    '1_OrchestrationEvents',
    '2_OrchestrationCommandReceipts',
    '3_CheckpointDiffBlobs',
    '4_ProviderSessionRuntime',
    '5_Projections',
    '6_ProjectionThreadSessionRuntimeModeColumns',
    '7_ProjectionThreadMessageAttachments',
    '8_ProjectionThreadActivit

### exact-opencode-acp.ts

- dump-parity.ts failed (exit 1): [00:00:00.000] INFO (#1): Running database migrations
[00:00:00.000] INFO (#1): Migrations ran successfully {
  migrations: [
    '1_OrchestrationEvents',
    '2_OrchestrationCommandReceipts',
    '3_CheckpointDiffBlobs',
    '4_ProviderSessionRuntime',
    '5_Projections',
    '6_ProjectionThreadSessionRuntimeModeColumns',
    '7_ProjectionThreadMessageAttachments',
    '8_ProjectionThreadActivit

### compare-recovery.ts (codex)

- '54_ProjectionThreadsAutoSettleDisabledAt',
- '55_OrchestrationV2',
- '56_RemoveRedundantProjectionIndexes',
- '57_Sched

### compare-turns.ts

- DIFFER steer_refused
- DIFFER launch_notice_refused
- DIFFER claude/thread_rollback (only where session updates sit among the events)
- DIFFER unarchive_then_send
- DIFFER claude/turn_interrupt_restart (only where session updates sit among the events)
- DIFFER claude/restart_active (only where session updates sit among the events)
- DIFFER claude/simple (only where session updates sit among the events)
- DIFFER claude/multi_turn (only where session updates sit among the events)
- DIFFER claude/web_search (only where session updates sit among the events)
- DIFFER claude/command_output_streaming (only where session updates sit among the events)

### compare-recovery.ts (claude 1/2)

- '32_AuthPairingProofKeyThumbprint',
- '33_ProjectionThreadsSettled',
- '34_ProjectionThreadsSnoozed',
- '35_ProjectionThreadTitleRegenerat

### compare-recovery.ts (claude 2/2)

- '14_ProjectionThreadProposedPlanImplementation',
- '15_ProjectionTurnsSourceProposedPlan',
- '16_CanonicalizeModelSelections',
- '17_ProjectionThreadsArchivedAt',


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test replays_all_38_claude_recordings_without_panics_or_dropped_unknowns ... FAILED
error: test failed, to rerun pass `-p ocean-providers --test recordings_replay`
error: 1 target failed:
replays_all_38_claude_recordings_without_panics_or_dropped_unknowns: thread 'replays_all_38_claude_recordings_without_panics_or_dropped_unknowns' (7392) panicked at ocean-providers\tests\recordings_replay.rs:103:5: | assertion `left == right` failed: expected 38 Claude recordings
```
