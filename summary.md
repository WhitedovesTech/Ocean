# SHORT RUN: 11 scripts

branch=`ci/rust-between-turns` | commit=`5024ed1bee1` | run=#117 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53024416956)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| exact-acp-antigravity.ts | 27 | 0 | 0 |  | 4s |
| exact-opencode-acp.ts | 16 | 0 | 0 |  | 25s |
| compare-descriptor-socket.ts | 127 | 0 | 0 |  | 4s |
| compare-unsigned.ts | 234 | 0 | 6 |  | 6s |
| compare-between-turns-socket.ts | 43 | 0 | 0 |  | 2m 59s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 37s |
| compare-opencode-rules-socket.ts | 11 | 0 | 0 |  | 49s |
| compare-opencode-status-socket.ts | 687 | 0 | 0 |  | 2m 18s |
| compare-turns.ts (1/3) | 28 | 0 | 0 |  | 10m 49s |
| compare-turns.ts (2/3) | 28 | 0 | 0 | yes | 14m 8s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (8m 14s + 7m 45s)) | 27 | 1 | 0 | retried | 15m 59s |
| **Total** | **1285** | **1** | **6** | **1** | **48m 18s** |

**Failed (1):** compare-turns.ts (3/3)

**Unstable (1):** compare-turns.ts (2/3)

## Failure details

### compare-turns.ts (2/3)

- DIFFER delegated_restart -> orchestration_command_receipts row 7 (node 10, rust 10): .result_sequence: node="101" rust="84"

### compare-turns.ts (3/3)

- DIFFER delegated_parent_stop (only where session updates sit among the events) -> orchestration_command_receipts row 6 (node 10, rust 10): .result_sequence: node="56" rust="57"


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models ... FAILED
Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
error: test failed, to rerun pass `-p ocean-providers --test opencode_live`
error: 1 target failed:
live_opencode_lifecycle_tools_approvals_questions_interrupt_and_models: could not list OpenCode agents; their path rules are skipped | Error: Invalid("OpenCode HTTP 404: {\"error\":\"/api/session/ses_fake_1/model\"}")
```
