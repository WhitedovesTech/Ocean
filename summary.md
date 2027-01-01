# SHORT RUN: 17 scripts

branch=`ci/rust-extras2` | commit=`2dd311b5bc6` | run=#135 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53117029881)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 66 | 0 | 0 |  | 1m 19s |
| compare-delete-socket.ts | 6 | 0 | 0 |  | 30s |
| compare-descriptor-socket.ts | 128 | 0 | 0 |  | 6s |
| compare-antigravity-socket.ts | 116 | 0 | 0 |  | 1m 35s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 38s |
| compare-compact-socket.ts | 6 | 0 | 0 |  | 38s |
| compare-limit-resume-socket.ts | 3 | 0 | 0 |  | 55s |
| compare-linked-threads-socket.ts | 10 | 0 | 0 |  | 55s |
| compare-mcp-signin-socket.ts | 19 | 0 | 0 |  | 10s |
| compare-outbox-prune-socket.ts | 1 | 0 | 0 |  | 13s |
| compare-resume-socket.ts | 16 | 0 | 0 |  | 7m 49s |
| compare-steer-model-socket.ts | 6 | 0 | 0 |  | 21s |
| compare-switch-provider-socket.ts | 3 | 0 | 0 |  | 17s |
| compare-thread-view-socket.ts | 4 | 0 | 0 |  | 16s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (10m 30s + 10m 18s)) | 15 | 14 | 0 | retried | 20m 48s |
| compare-turns.ts (2/3) (FAIL: exit code 1, retried once (13m 46s + 13m 32s)) | 12 | 17 | 0 | retried | 27m 19s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (14m 15s + 13m 44s)) | 16 | 12 | 0 | retried | 27m 59s |
| **Total** | **484** | **43** | **0** | **0** | **91m 49s** |

**Failed (3):** compare-turns.ts (1/3), compare-turns.ts (2/3), compare-turns.ts (3/3)

## Failure details

### compare-turns.ts (1/3)

- DIFFER claude/subagent_threads -> orchestration_events row 17 (node 67, rust 67): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/agent_feedback -> orchestration_events row 19 (node 39, rust 39): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-21>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/simple -> orchestration_events row 17 (node 37, rust 37): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/command_output_streaming -> orchestration_events row 17 (node 48, rust 48): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/tool_call_read_only_on_request -> orchestration_events row 17 (node 48, rust 48): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/message_steering -> orchestration_events row 17 (node 41, rust 41): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/imported_thread -> orchestration_events row 26 (node 46, rust 46): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-23>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER switch_to_claude -> orchestration_events row 53 (node 74, rust 74): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1:sent:<uuid-59>" rust="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1"
- DIFFER restart_to_claude -> orchestration_events row 49 (node 71, rust 71): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:2:sent:<uuid-56>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:2"
- DIFFER switch_and_back -> orchestration_events row 53 (node 109, rust 109): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1:sent:<uuid-59>" rust="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1"
- DIFFER merge_back -> orchestration_events row 56 (node 108, rust 108): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1:sent:<uuid-62>" rust="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1"
- DIFFER claude/thread_interrupt_call -> orchestration_events row 17 (node 34, rust 34): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER delegated_cancel -> orchestration_events row 43 (node 78, rust 78): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-48>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"
- DIFFER delegated_two -> orchestration_events row 43 (node 122, rust 122): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-49>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"

### compare-turns.ts (2/3)

- DIFFER claude/subagent_stop -> orchestration_command_receipts row 3 (node 5, rust 5): .result_sequence: node="61" rust="58"
- DIFFER claude/provider_dies -> orchestration_events row 17 (node 37, rust 37): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/thread_rollback -> orchestration_events row 17 (node 102, rust 102): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/turn_interrupt_restart -> orchestration_events row 17 (node 71, rust 71): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/multi_turn -> orchestration_events row 17 (node 64, rust 64): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/tool_call_read_only -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="47" rust="48"
- DIFFER claude/tool_call_restricted_granular -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="46" rust="47"
- DIFFER claude/turn_interrupt -> orchestration_events row 17 (node 34, rust 34): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER switch_then_prompt_dropped -> orchestration_events row 53 (node 106, rust 106): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1:sent:<uuid-59>" rust="turn:run-attempt:tC2voke5lX0mjuXeuznYup:1"
- DIFFER switch_to_codex -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER fork_to_claude -> orchestration_events row 56 (node 77, rust 77): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1:sent:<uuid-62>" rust="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1"
- DIFFER queued_switch -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="72" rust="73"
- DIFFER side_chat_on_claude -> orchestration_events row 56 (node 106, rust 106): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1:sent:<uuid-63>" rust="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1"
- DIFFER claude/effort_mid_turn -> orchestration_events row 17 (node 65, rust 65): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER delegated_task -> orchestration_command_receipts row 4 (node 6, rust 6): .result_sequence: node="66" rust="67"
- DIFFER delegated_parent_stop -> orchestration_command_receipts row 6 (node 10, rust 10): .result_sequence: node="56" rust="57"
- DIFFER delegated_wake -> orchestration_command_receipts row 6 (node 8, rust 8): .result_sequence: node="88" rust="89"

### compare-turns.ts (3/3)

- DIFFER claude/moved_worktree -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER claude/restart_active -> orchestration_command_receipts row 3 (node 6, rust 6): .result_sequence: node="43" rust="40"
- DIFFER claude/web_search -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="45" rust="46"
- DIFFER claude/tool_call_workspace_never -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="40" rust="41"
- DIFFER claude/queued_turn -> orchestration_events row 22 (node 65, rust 65): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-24>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/turn_interrupt_mid_tool -> orchestration_events row 17 (node 40, rust 40): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER injection_fails_then_recovers -> orchestration_command_receipts row 2 (node 7, rust 7): .result_sequence: node="35" rust="36"
- DIFFER switch_to_codex_without_injection -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER claude/model_mid_turn -> orchestration_events row 17 (node 65, rust 65): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER delegated_status -> orchestration_command_receipts row 5 (node 7, rust 7): .result_sequence: node="67" rust="68"
- DIFFER delegated_failed -> orchestration_events row 43 (node 80, rust 80): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-49>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"
- DIFFER delegated_wake_steered -> orchestration_command_receipts row 5 (node 10, rust 10): .result_sequence: node="63" rust="64"


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models ... FAILED
Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
error: test failed, to rerun pass `-p ocean-providers --test opencode_live`
error: 1 target failed:
live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models: could not list OpenCode agents; their path rules are skipped | Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
```
