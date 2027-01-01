# SHORT RUN: 16 scripts

branch=`ci/rust-beta1-full` | commit=`c977c73748f` | run=#142 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53181008319)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 69 | 0 | 0 |  | 1m 34s |
| compare-delete-socket.ts | 6 | 0 | 0 |  | 30s |
| compare-between-turns-socket.ts | 49 | 0 | 0 |  | 3m 12s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 39s |
| compare-claude-goal-socket.ts | 32 | 0 | 0 |  | 21s |
| compare-claude-memory-socket.ts | 3 | 0 | 0 |  | 19s |
| compare-claude-monitor-socket.ts | 2 | 0 | 0 |  | 14s |
| compare-claude-notices-socket.ts | 27 | 0 | 0 |  | 12s |
| compare-claude-plan-socket.ts | 5 | 0 | 0 |  | 7s |
| compare-codex-items-socket.ts | 60 | 0 | 0 |  | 32s |
| compare-codex-wake-socket.ts | 7 | 0 | 0 |  | 25s |
| compare-limit-resume-socket.ts | 3 | 0 | 0 |  | 57s |
| compare-thread-view-socket.ts | 4 | 0 | 0 |  | 18s |
| compare-turns.ts (1/3) | 29 | 0 | 0 |  | 10m 39s |
| compare-turns.ts (2/3) | 29 | 0 | 0 |  | 7m 42s |
| compare-turns.ts (3/3) (FAIL: exit code 1, retried once (8m 52s + 8m 55s)) | 28 | 1 | 0 | retried | 17m 47s |
| **Total** | **410** | **1** | **0** | **0** | **45m 26s** |

**Failed (1):** compare-turns.ts (3/3)

## Failure details

### compare-turns.ts (3/3)

- DIFFER delegated_parent_stop -> orchestration_command_receipts row 6 (node 10, rust 10): .command_id: node="command:effect:checkpoint.capture:run:thread:thread%3Aturns:ordinal:1" rust="effect:cmd:stop:stop:thread:delegated-task:cmd%3Adelegate:provider-turn.interrupt:provider-turn:provider:claudeAgent:native-turn:turn%3Arun-attempt%3AMt1agaZ7KsshC62Xd6Z_ZJ%3A1:background-work-settled"

