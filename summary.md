# Rust Compare Summary

branch=`ci/rust-compare` | commit=`72c4155c93a` | run=#21 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52589030016)

Jobs: check=`cancelled`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-agent-tools.ts (FAIL: exit code 1, retried once (0s + 0s)) | 0 | 1 | 0 | retried | 0s |
| compare-claude-catalog.ts | 3615 | 0 | 0 |  | 4s |
| compare-claude-skills.ts | 140 | 0 | 0 |  | 4s |
| compare-codex-audio.ts | 297 | 0 | 0 |  | 4s |
| compare-effects.ts | 342 | 0 | 0 |  | 9s |
| compare-projections.ts | 62 | 0 | 0 |  | 4m 16s |
| compare-providers.ts | 64 | 0 | 0 |  | 2m 38s |
| compare-pull-commands.ts | 20000 | 0 | 0 |  | 13s |
| compare-schedule.ts | 40000 | 0 | 0 |  | 13s |
| compare-search.ts | 15 | 0 | 0 |  | 5s |
| compare-streaming.ts | 4000 | 0 | 0 |  | 8s |
| compare-terminal.ts | 62 | 0 | 0 |  | 3s |
| compare-titles.ts | 17 | 0 | 0 |  | 5s |
| compare-watch.ts | 20000 | 0 | 0 |  | 22s |
| compare-webhooks.ts | 20000 | 0 | 0 |  | 5s |
| exact-acp-antigravity.ts | 27 | 0 | 0 |  | 5s |
| exact-opencode-acp.ts | 16 | 0 | 0 |  | 25s |
| compare-git.ts | 64 | 0 | 0 |  | 47s |
| compare-orchestrator.ts (FAIL: exit code 1, retried once (1m 21s + 49s)) | 40 | 11 | 0 | retried | 2m 9s |
| compare-writes.ts | 62 | 0 | 0 |  | 6s |
| compare-access-socket.ts | 14 | 0 | 0 |  | 29s |
| compare-assets-socket.ts | 267 | 0 | 0 |  | 16s |
| compare-attachments-socket.ts | 36 | 0 | 0 |  | 7s |
| compare-commands-socket.ts | 57 | 0 | 0 |  | 18s |
| compare-delete-socket.ts | 6 | 0 | 0 |  | 32s |
| compare-descriptor-socket.ts (FAIL: exit code 1, retried once (6s + 6s)) | 120 | 1 | 0 | retried | 13s |
| compare-desktop-data.ts | 83 | 0 | 0 |  | 1m 8s |
| compare-startup-socket.ts | 15 | 0 | 0 |  | 13s |
| compare-unsigned.ts | 234 | 0 | 6 |  | 6s |
| compare-web-client.ts | 72 | 0 | 0 |  | 9s |
| compare-files-socket.ts | 22 | 0 | 0 |  | 6s |
| compare-host-power.ts | 6 | 0 | 0 |  | 4m 13s |
| compare-keybindings-socket.ts | 142 | 0 | 0 |  | 37s |
| compare-local-servers-socket.ts | 63 | 0 | 0 |  | 1m 30s |
| compare-managed-folders-socket.ts | 28 | 0 | 0 |  | 7s |
| compare-path-socket.ts | 80 | 0 | 0 |  | 6s |
| compare-project-files-socket.ts | 88 | 0 | 0 |  | 9s |
| compare-project-search-socket.ts | 84 | 0 | 0 |  | 34s |
| compare-settings-fold-socket.ts | 4 | 0 | 0 |  | 6s |
| compare-settings-socket.ts | 48 | 0 | 0 |  | 5s |
| compare-settings-write-socket.ts | 234 | 0 | 0 |  | 8s |
| compare-chat-socket.ts | 9 | 0 | 0 |  | 21s |
| compare-cleanup-socket.ts | 29 | 0 | 0 |  | 6s |
| compare-devices-socket.ts | 131 | 0 | 0 |  | 1m 38s |
| compare-mcp-socket.ts | 197 | 0 | 0 |  | 42s |
| compare-preview-socket.ts | 85 | 0 | 0 |  | 13s |
| compare-provider-status-socket.ts | 62 | 0 | 0 |  | 17s |
| compare-terminal-socket.ts | 62 | 0 | 0 |  | 47s |
| compare-thread-search-socket.ts | 13 | 0 | 0 |  | 5s |
| compare-clones-socket.ts | 27 | 0 | 0 |  | 10s |
| compare-diffs-socket.ts | 12 | 0 | 0 |  | 18s |
| compare-git-socket.ts | 91 | 0 | 0 |  | 1m 4s |
| compare-launch-socket.ts | 65 | 0 | 0 |  | 1m 10s |
| compare-project-folders-socket.ts | 23 | 0 | 0 |  | 1m 19s |
| compare-review-socket.ts | 131 | 0 | 0 |  | 1m 10s |
| compare-worktrees-socket.ts | 72 | 0 | 0 |  | 36s |
| compare-issues-socket.ts | 57 | 0 | 21 |  | 20s |
| compare-malformed-socket.ts | 1897 | 0 | 7 |  | 3m 28s |
| compare-pull-requests-socket.ts | 151 | 0 | 22 |  | 1m 7s |
| compare-rate-limits-socket.ts | 74 | 0 | 9 |  | 53s |
| compare-speed-socket.ts | 65 | 0 | 18 |  | 36s |
| compare-stacked-action-socket.ts | 129 | 0 | 77 |  | 3m 57s |
| compare-tracker-writes-socket.ts | 1845 | 0 | 22 |  | 1m 10s |
| compare-trackers-socket.ts | 154 | 0 | 13 |  | 45s |
| compare-tracking-socket.ts | 59 | 0 | 17 |  | 17s |
| compare-recovery.ts (codex 1/2) | 534 | 0 | 0 |  | 10m 7s |
| compare-runs.ts (codex 1/2) | 12 | 0 | 0 |  | 44s |
| compare-recovery.ts (codex 2/2) | 443 | 0 | 0 |  | 8m 43s |
| compare-runs.ts (codex 2/2) | 12 | 0 | 0 |  | 40s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (19m 29s + 19m 18s)) | 15 | 10 | 0 | retried | 38m 47s |
| compare-branch-pr-socket.ts | 36 | 0 | 34 |  | 3m 17s |
| compare-pull-checkout-socket.ts | 46 | 0 | 32 |  | 5m 17s |
| compare-pull-writes-socket.ts | 256 | 0 | 21 |  | 2m 34s |
| compare-secret-tokens-socket.ts | 56 | 0 | 12 |  | 1m 1s |
| compare-source-control-socket.ts (FAIL: exit code 1, retried once (1m 26s + 1m 25s)) | 114 | 2 | 45 | retried | 2m 52s |
| compare-filler-socket.ts | 9 | 0 | 0 |  | 42s |
| compare-review-guide-socket.ts (FAIL: exit code 1, retried once (21s + 19s)) | 14 | 3 | 7 | retried | 41s |
| compare-secrets-socket.ts | 17 | 0 | 2 |  | 7s |
| compare-voice-socket.ts | 293 | 0 | 3 |  | 33s |
| compare-recovery.ts (claude 1/4) | 626 | 0 | 0 |  | 9m 12s |
| compare-runs.ts (claude 1/4) | 10 | 0 | 0 |  | 28s |
| compare-recovery.ts (claude 2/4) | 442 | 0 | 0 |  | 8m 33s |
| compare-runs.ts (claude 2/4) | 10 | 0 | 0 |  | 37s |
| compare-mcp-calls-socket.ts (FAIL: exit code 1, retried once (50s + 48s)) | 36 | 1 | 0 | retried | 1m 38s |
| compare-mcp-delegation-socket.ts (FAIL: exit code 1, retried once (29s + 29s)) | 23 | 1 | 0 | retried | 58s |
| compare-mcp-issues-socket.ts | 53 | 0 | 37 |  | 21s |
| compare-mcp-projects-socket.ts | 104 | 0 | 0 |  | 1m 35s |
| compare-mcp-pulls-socket.ts | 36 | 0 | 33 |  | 17s |
| compare-mcp-schedules-socket.ts | 39 | 0 | 1 |  | 29s |
| compare-mcp-secret-requests-socket.ts | 47 | 0 | 0 |  | 21s |
| compare-watch-socket.ts | 90 | 0 | 83 |  | 1m 3s |
| compare-browser-socket.ts | 69 | 0 | 0 |  | 35s |
| compare-guest-socket.ts | 31 | 0 | 0 |  | 4s |
| compare-pull-sync-socket.ts | 21 | 0 | 7 |  | 1m 31s |
| compare-scheduled-tasks-socket.ts | 90 | 0 | 3 |  | 1m 39s |
| compare-triage-socket.ts | 12 | 0 | 0 |  | 4s |
| compare-recovery.ts (claude 3/4) | 335 | 0 | 0 |  | 7m 14s |
| compare-runs.ts (claude 3/4) | 9 | 0 | 0 |  | 28s |
| compare-recovery.ts (claude 4/4) | 341 | 0 | 0 |  | 6m 49s |
| compare-runs.ts (claude 4/4) | 8 | 0 | 0 |  | 29s |
| compare-turns.ts (2/3) (FAIL: exit code 1, retried once (18m 38s + 18m 45s)) | 11 | 14 | 0 | retried | 37m 22s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (9m 6s + 7m 9s)) | 24 | 1 | 0 | retried | 16m 15s |
| **Total** | **120290** | **45** | **532** | **0** | **219m 52s** |

**Failed (10):** compare-agent-tools.ts, compare-orchestrator.ts, compare-descriptor-socket.ts, compare-turns.ts (1/3), compare-source-control-socket.ts, compare-review-guide-socket.ts, compare-mcp-calls-socket.ts, compare-mcp-delegation-socket.ts, compare-turns.ts (2/3), compare-turns.ts (3/3)

## Failure details

### compare-agent-tools.ts

- at ModuleJobSync.run (node:internal/modules/esm/module_job:679:46)
- at node:internal/modules/run_main:199:19
- at async asyncRunEntryPointWithESMLoader (node:internal/modules/run_main:105:5)
- Node.js v26.15.1

### compare-orchestrator.ts

- DIFFER busy-thread-state: 9 steps, 15 events, 2 refused -> orchestration_v2_message_search_data row 0 (node 5, rust 5): .block: node="AQo=" rust="AhQ="
- DIFFER queue-editing: 18 steps, 37 events, 5 refused -> orchestration_v2_message_search_data row 0 (node 12, rust 12): .block: node="BCs=" rust="Bz0="
- DIFFER delete-subagent-parent: 8 steps, 22 events, 0 refused -> orchestration_v2_message_search_data row 0 (node 4, rust 4): .block: node="AAA=" rust="AQY="
- DIFFER fork: 29 steps, 38 events, 12 refused -> orchestration_v2_message_search_data row 0 (node 6, rust 6): .block: node="AAA=" rust="AgQ="
- DIFFER fork-attachments: 7 steps, 27 events, 0 refused -> orchestration_v2_message_search_data row 0 (node 6, rust 6): .block: node="AAA=" rust="Agc="
- DIFFER switch-provider: 35 steps, 38 events, 5 refused -> orchestration_v2_message_search_data row 0 (node 4, rust 4): .block: node="AAA=" rust="AQI="
- DIFFER thread-move: 20 steps, 22 events, 8 refused -> orchestration_v2_message_search_data row 0 (node 6, rust 6): .block: node="AAA=" rust="AgQ="
- DIFFER prepared-run: 24 steps, 71 events, 7 refused -> orchestration_v2_message_search_data row 0 (node 7, rust 7): .block: node="AwY=" rust="BAg="
- DIFFER delete: 11 steps, 25 events, 3 refused -> orchestration_v2_message_search_data row 0 (node 6, rust 6): .block: node="AAA=" rust="AgY="
- DIFFER delete-live: 21 steps, 34 events, 0 refused -> orchestration_v2_message_search_data row 0 (node 4, rust 4): .block: node="AAA=" rust="AQI="
- DIFFER delete-finished: 4 steps, 14 events, 0 refused -> orchestration_v2_message_search_data row 0 (node 4, rust 4): .block: node="AAA=" rust="AQI="

### compare-descriptor-socket.ts

- FAIL capability voiceTranscription without a speech runtime

### compare-turns.ts (1/3)

- DIFFER claude/restart_active (only where session updates sit among the events) -> orchestration_command_receipts row 5 (node 6, rust 6): .result_sequence: node="70" rust="71"
- DIFFER claude/web_search (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="45" rust="46"
- DIFFER claude/tool_call_workspace_never (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="40" rust="41"
- DIFFER claude/queued_turn (only where session updates sit among the events) -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="63" rust="64"
- DIFFER claude/turn_interrupt_mid_tool (only where session updates sit among the events) -> orchestration_events row 26 (node 40, rust 40): .event_type: node="provider-session.updated" rust="turn-item.updated"
- DIFFER injection_fails_then_recovers (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 7, rust 7): .result_sequence: node="35" rust="36"
- DIFFER switch_to_codex_without_injection (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER resume_fails_then_recovers -> orchestration_v2_message_search_data row 0 (node 10, rust 10): .block: node="BIES" rust="BoFa"
- DIFFER claude/model_mid_turn (only where session updates sit among the events) -> orchestration_command_receipts row 5 (node 6, rust 6): .result_sequence: node="63" rust="64"
- DIFFER delegated_two -> orchestration_command_receipts row 5 (node 9, rust 9): .result_sequence: node="93" rust="94"

### compare-source-control-socket.ts

- ONLY RUST git config --get-regexp ^remote\..*\.url$
- ONLY RUST request {"method":"POST","url":"/graphql","headers":{"accept":"application/graphql-response+json, application/json","authorization":"Bearer saved-token","content-type":"application/json","x-github-api-version":"2022-11-28"},"body":{"operationName":"PullRequestsByHead","query":"query PullRequestsByHead($_0_owner:String!$_0_name:String!$_0_head:String!$_0_states:[PullRequestState!]$_0_first:Int!){rateLimit{cost} _0_repository:repository(owner:$_0_owner name:$_0_name){pullRequests(headRef

### compare-review-guide-socket.ts

- FAIL codex was run with
- FAIL written by claude
- FAIL claude was run with

### compare-mcp-calls-socket.ts

- FAIL read the stopped thread

### compare-mcp-delegation-socket.ts

- FAIL delegate and wait

### compare-turns.ts (2/3)

- DIFFER unarchive_then_send -> orchestration_v2_message_search_data row 0 (node 10, rust 10): .block: node="BIES" rust="BoFa"
- DIFFER claude/simple (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="35" rust="36"
- DIFFER claude/command_output_streaming (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="46" rust="47"
- DIFFER claude/tool_call_read_only_on_request (only where session updates sit among the events) -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="46" rust="47"
- DIFFER claude/message_steering (only where session updates sit among the events) -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="39" rust="40"
- DIFFER claude/imported_thread (only where session updates sit among the events) -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="44" rust="45"
- DIFFER switch_to_claude (only where session updates sit among the events) -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="70" rust="71"
- DIFFER restart_to_claude (only where session updates sit among the events) -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="67" rust="68"
- DIFFER switch_and_back (only where session updates sit among the events) -> orchestration_command_receipts row 4 (node 7, rust 7): .result_sequence: node="70" rust="71"
- DIFFER merge_back (only where session updates sit among the events) -> orchestration_command_receipts row 5 (node 9, rust 9): .result_sequence: node="74" rust="75"
- DIFFER resume_answers_nothing_then_recovers -> orchestration_v2_message_search_data row 0 (node 10, rust 10): .block: node="BIES" rust="BoFa"
- DIFFER delegated_task -> orchestration_command_receipts row 4 (node 6, rust 6): .result_sequence: node="66" rust="67"
- DIFFER delegated_parent_stop -> orchestration_command_receipts row 6 (node 10, rust 10): .command_id: node="command:effect:checkpoint.capture:run:thread:thread%3Aturns:ordinal:1" rust="effect:cmd:stop:stop:thread:delegated-task:cmd%3Adelegate:provider-turn.interrupt:provider-turn:provider:claudeAgent:native-turn:turn%3Arun-attempt%3AMt1agaZ7KsshC62Xd6Z_ZJ%3A1:background-work-settled"
- DIFFER delegated_wake -> orchestration_command_receipts row 6 (node 8, rust 8): .result_sequence: node="88" rust="89"

### compare-turns.ts (3/3)

- DIFFER claude/tool_call_restricted_granular (only where session updates sit among the events) -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="46" rust="47"

