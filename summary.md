# SHORT RUN: 14 scripts

branch=`ci/rust-extras` | commit=`41dbc2bebec` | run=#131 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53052551386)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 63 | 0 | 0 |  | 2m 1s |
| compare-antigravity-socket.ts (FAIL: exit code 1, retried once (1m 37s + 1m 37s)) | 104 | 5 | 0 | retried | 3m 14s |
| compare-between-turns-socket.ts | 45 | 0 | 0 |  | 3m 4s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 39s |
| compare-compact-socket.ts | 6 | 0 | 0 |  | 40s |
| compare-linked-threads-socket.ts | 10 | 0 | 0 |  | 56s |
| compare-mcp-signin-socket.ts | 19 | 0 | 0 |  | 10s |
| compare-opencode-turns-socket.ts | 25 | 0 | 0 |  | 7m 57s |
| compare-outbox-prune-socket.ts | 1 | 0 | 0 |  | 16s |
| compare-resume-socket.ts | 16 | 0 | 0 |  | 7m 52s |
| compare-thread-view-socket.ts | 4 | 0 | 0 |  | 18s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (11m 28s + 11m 6s)) | 15 | 14 | 0 | retried | 22m 34s |
| compare-turns.ts (2/3) (FAIL: exit code 1, retried once (14m 29s + 14m 9s)) | 12 | 17 | 0 | retried | 28m 38s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (14m 12s + 13m 38s)) | 16 | 12 | 0 | retried | 27m 51s |
| **Total** | **393** | **48** | **0** | **0** | **106m 8s** |

**Failed (4):** compare-antigravity-socket.ts, compare-turns.ts (1/3), compare-turns.ts (2/3), compare-turns.ts (3/3)

## Failure details

### compare-antigravity-socket.ts

- FAIL rewind: runs -> $.1.ordinal: node=3 rust=2
- FAIL rewind: messages -> $.2.text at 1: node="three" rust="two"
- FAIL rewind: items -> $.3.fromModelSelections: node=[{"model":"gemini-test-low"}] rust=undefined
- FAIL rewind: turns -> $.2: node=undefined rust={"status":"completed","usage":{"cachedInputTokens":20,"hasSubagents":false,"inputTokens":120,"outputTokens":40,"reasoningTokens":30,"usageScope":"main_agent","usageStatus":"complete"}}
- FAIL rewind: told the agent -> $.6.params.prompt.0.text at 6688: node=".\n</ocean_instructions>\n\n<user_request>\nContext handoff (full_thread_summary):\nProvider context handoff. Thread: rewind. Covered app runs: 1-1.\nSource item range: turn-item:message:message-40 through " rust=".\n</ocean_instructions>\n\n<user_request>\nthree\n</user_request>"

### compare-turns.ts (1/3)

- DIFFER claude/subagent_threads -> orchestration_events row 17 (node 67, rust 67): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/agent_feedback -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="37" rust="38"
- DIFFER claude/simple -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="35" rust="36"
- DIFFER claude/command_output_streaming -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="46" rust="47"
- DIFFER claude/tool_call_read_only_on_request -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="46" rust="47"
- DIFFER claude/message_steering -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="39" rust="40"
- DIFFER claude/imported_thread -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="44" rust="45"
- DIFFER switch_to_claude -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="70" rust="71"
- DIFFER restart_to_claude -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="67" rust="68"
- DIFFER switch_and_back -> orchestration_command_receipts row 4 (node 7, rust 7): .result_sequence: node="70" rust="71"
- DIFFER merge_back -> orchestration_command_receipts row 5 (node 9, rust 9): .result_sequence: node="74" rust="75"
- DIFFER claude/thread_interrupt_call -> orchestration_events row 17 (node 34, rust 34): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER delegated_cancel -> orchestration_events row 43 (node 78, rust 78): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-48>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"
- DIFFER delegated_two -> orchestration_command_receipts row 5 (node 9, rust 9): .result_sequence: node="93" rust="94"

### compare-turns.ts (2/3)

- DIFFER claude/subagent_stop -> orchestration_command_receipts row 3 (node 5, rust 5): .result_sequence: node="61" rust="58"
- DIFFER claude/provider_dies -> orchestration_events row 17 (node 37, rust 37): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/thread_rollback -> orchestration_command_receipts row 4 (node 8, rust 8): .result_sequence: node="62" rust="63"
- DIFFER claude/turn_interrupt_restart -> orchestration_command_receipts row 6 (node 7, rust 7): .result_sequence: node="69" rust="70"
- DIFFER claude/multi_turn -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="62" rust="63"
- DIFFER claude/tool_call_read_only -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="47" rust="48"
- DIFFER claude/tool_call_restricted_granular -> orchestration_command_receipts row 3 (node 4, rust 4): .result_sequence: node="46" rust="47"
- DIFFER claude/turn_interrupt -> orchestration_events row 17 (node 34, rust 34): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER switch_then_prompt_dropped -> orchestration_command_receipts row 8 (node 9, rust 9): .result_sequence: node="102" rust="103"
- DIFFER switch_to_codex -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER fork_to_claude -> orchestration_command_receipts row 5 (node 6, rust 6): .result_sequence: node="74" rust="75"
- DIFFER queued_switch -> orchestration_command_receipts row 4 (node 5, rust 5): .result_sequence: node="72" rust="73"
- DIFFER side_chat_on_claude -> orchestration_events row 56 (node 106, rust 106): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1:sent:<uuid-63>" rust="turn:run-attempt:4tL7hS8HyIcyBAyu4sfN5n:1"
- DIFFER claude/effort_mid_turn -> orchestration_command_receipts row 5 (node 6, rust 6): .result_sequence: node="63" rust="64"
- DIFFER delegated_task -> orchestration_command_receipts row 4 (node 6, rust 6): .result_sequence: node="66" rust="67"
- DIFFER delegated_parent_stop -> orchestration_command_receipts row 6 (node 10, rust 10): .command_id: node="command:effect:checkpoint.capture:run:thread:thread%3Aturns:ordinal:1" rust="effect:cmd:stop:stop:thread:delegated-task:cmd%3Adelegate:provider-turn.interrupt:provider-turn:provider:claudeAgent:native-turn:turn%3Arun-attempt%3AMt1agaZ7KsshC62Xd6Z_ZJ%3A1:background-work-settled"
- DIFFER delegated_wake -> orchestration_command_receipts row 6 (node 8, rust 8): .result_sequence: node="88" rust="89"

### compare-turns.ts (3/3)

- DIFFER claude/moved_worktree -> orchestration_command_receipts row 2 (node 5, rust 5): .result_sequence: node="35" rust="36"
- DIFFER claude/restart_active -> orchestration_command_receipts row 3 (node 6, rust 6): .result_sequence: node="43" rust="40"
- DIFFER claude/web_search -> orchestration_command_receipts row 2 (node 3, rust 3): .result_sequence: node="45" rust="46"
- DIFFER claude/tool_call_workspace_never -> orchestration_events row 17 (node 42, rust 42): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/queued_turn -> orchestration_events row 22 (node 65, rust 65): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-24>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/turn_interrupt_mid_tool -> orchestration_events row 17 (node 40, rust 40): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER injection_fails_then_recovers -> orchestration_events row 17 (node 101, rust 101): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER switch_to_codex_without_injection -> orchestration_events row 17 (node 74, rust 74): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER claude/model_mid_turn -> orchestration_events row 17 (node 65, rust 65): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1:sent:<uuid-19>" rust="turn:run-attempt:bDtqCOnLJlc6c8_WfHriCm:1"
- DIFFER delegated_status -> orchestration_events row 43 (node 80, rust 80): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-49>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"
- DIFFER delegated_failed -> orchestration_events row 43 (node 80, rust 80): .payload_json.nativeTurnRef.nativeId: node="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1:sent:<uuid-49>" rust="turn:run-attempt:Mt1agaZ7KsshC62Xd6Z_ZJ:1"
- DIFFER delegated_wake_steered -> orchestration_command_receipts row 5 (node 10, rust 10): .result_sequence: node="63" rust="64"


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models ... FAILED
Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
error: test failed, to rerun pass `-p ocean-providers --test opencode_live`
test a_ping_does_not_cut_a_reply_that_is_being_written ... FAILED
error: test failed, to rerun pass `-p ocean-server --test protocol_replay`
error: 2 targets failed:
live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models: could not list OpenCode agents; their path rules are skipped | Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
a_ping_does_not_cut_a_reply_that_is_being_written: thread 'a_ping_does_not_cut_a_reply_that_is_being_written' (7728) panicked at ocean-server\tests\protocol_replay.rs:2016:5: | the reply was not split
```
