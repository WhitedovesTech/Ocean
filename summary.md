# SHORT RUN: 11 scripts

branch=`ci/rust-extras3` | commit=`586bf22a77e` | run=#138 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53168124536)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 66 | 0 | 0 |  | 1m 31s |
| compare-antigravity-socket.ts (FAIL: exit code 1, retried once (2m 29s + 2m 28s)) | 157 | 1 | 0 | retried | 4m 57s |
| compare-between-turns-socket.ts | 49 | 0 | 0 |  | 3m 12s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 39s |
| compare-claude-notices-socket.ts | 27 | 0 | 0 |  | 10s |
| compare-limit-resume-socket.ts | 3 | 0 | 0 | yes | 1m 50s |
| compare-resume-socket.ts | 16 | 0 | 0 |  | 7m 52s |
| compare-thread-view-socket.ts | 4 | 0 | 0 |  | 18s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (12m 37s + 12m 4s)) | 28 | 1 | 0 | retried | 24m 42s |
| compare-turns.ts (2/3) | 29 | 0 | 0 | yes | 14m 0s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (9m 3s + 8m 18s)) | 28 | 1 | 0 | retried | 17m 21s |
| **Total** | **464** | **3** | **0** | **2** | **76m 31s** |

**Failed (3):** compare-antigravity-socket.ts, compare-turns.ts (1/3), compare-turns.ts (3/3)

**Unstable (2):** compare-limit-resume-socket.ts, compare-turns.ts (2/3)

## Failure details

### compare-antigravity-socket.ts

- FAIL the subagent's chat: items -> $.2.outputOmitted: node=true rust=undefined

### compare-limit-resume-socket.ts

- FAIL resumed -> $.rows.5: node="checkpoint" rust=undefined

### compare-turns.ts (1/3)

- DIFFER delegated_wake_steered -> orchestration_command_receipts row 5 (node 10, rust 10): .result_sequence: node="63" rust="64"

### compare-turns.ts (2/3)

- DIFFER delegated_restart -> orchestration_command_receipts row 7 (node 10, rust 10): .result_sequence: node="101" rust="84"

### compare-turns.ts (3/3)

- DIFFER claude/thread_rollback (only where session updates sit among the events) -> orchestration_command_receipts row 7 (node 8, rust 8): .result_sequence: node="100" rust="101"


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models ... FAILED
Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
error: test failed, to rerun pass `-p ocean-providers --test opencode_live`
test antigravity_starts_on_open_and_leaves_no_process ... FAILED
error: test failed, to rerun pass `-p ocean-providers --test processes`
error: 2 targets failed:
live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models: could not list OpenCode agents; their path rules are skipped | Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
antigravity_starts_on_open_and_leaves_no_process: thread 'antigravity_starts_on_open_and_leaves_no_process' (8260) panicked at ocean-providers\tests\processes.rs:782:5: | assertion `left == right` failed
```
