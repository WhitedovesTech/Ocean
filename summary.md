# SHORT RUN: 7 scripts

branch=`ci/rust-claude-gaps` | commit=`64a549e3017` | run=#134 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53115559540)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 60 | 0 | 0 |  | 1m 38s |
| compare-claude-notices-socket.ts | 16 | 0 | 0 |  | 24s |
| compare-codex-wake-socket.ts | 5 | 0 | 0 |  | 22s |
| compare-thread-search-socket.ts | 13 | 0 | 0 |  | 8s |
| compare-turns.ts (1/3) (FAIL: exit code 1, retried once (8m 32s + 8m 25s)) | 28 | 1 | 0 | retried | 16m 57s |
| compare-turns.ts (2/3) (FAIL: exit code 1, retried once (11m 54s + 11m 42s)) | 27 | 1 | 0 | retried | 23m 36s |
| compare-turns.ts (3/3) | 28 | 0 | 0 |  | 6m 47s |
| **Total** | **177** | **2** | **0** | **0** | **49m 53s** |

**Failed (2):** compare-turns.ts (1/3), compare-turns.ts (2/3)

## Failure details

### compare-turns.ts (1/3)

- DIFFER delegated_parent_stop -> orchestration_command_receipts row 6 (node 10, rust 10): .command_id: node="command:effect:checkpoint.capture:run:thread:thread%3Aturns:ordinal:1" rust="effect:cmd:stop:stop:thread:delegated-task:cmd%3Adelegate:provider-turn.interrupt:provider-turn:provider:claudeAgent:native-turn:turn%3Arun-attempt%3AMt1agaZ7KsshC62Xd6Z_ZJ%3A1:background-work-settled"

### compare-turns.ts (2/3)

- DIFFER delegated_wake_steered -> orchestration_command_receipts row 5 (node 10, rust 10): .result_sequence: node="63" rust="64"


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
antigravity_starts_on_open_and_leaves_no_process: thread 'antigravity_starts_on_open_and_leaves_no_process' (5608) panicked at ocean-providers\tests\processes.rs:782:5: | assertion `left == right` failed
```
