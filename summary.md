# SHORT RUN: 25 scripts

branch=`ci/rust-beta4` | commit=`925d26fce8b` | run=#151 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53272806798)

Jobs: check=`failure`, build=`failure`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-claude-catalog.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-skills.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-codex-audio.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-orchestrator.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-thread-workspace-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-antigravity-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-between-turns-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-blank-id-repair-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-chat-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-fresh-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-goal-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-memory-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-monitor-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-notices-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-claude-plan-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-codex-items-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-codex-wake-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-opencode-turns-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-resume-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-thread-search-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-thread-view-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-turns.ts (1/3) (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-data-loss-socket.ts (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-turns.ts (2/3) (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| compare-turns.ts (3/3) (not run: short-run shard cancelled or did not report) | - | - | - |  | - |
| **Total** | **0** | **0** | **0** | **0** | **0s** |

**Not run (25):** compare-claude-catalog.ts, compare-claude-skills.ts, compare-codex-audio.ts, compare-orchestrator.ts, compare-thread-workspace-socket.ts, compare-antigravity-socket.ts, compare-between-turns-socket.ts, compare-blank-id-repair-socket.ts, compare-chat-socket.ts, compare-claude-fresh-socket.ts, compare-claude-goal-socket.ts, compare-claude-memory-socket.ts, compare-claude-monitor-socket.ts, compare-claude-notices-socket.ts, compare-claude-plan-socket.ts, compare-codex-items-socket.ts, compare-codex-wake-socket.ts, compare-opencode-turns-socket.ts, compare-resume-socket.ts, compare-thread-search-socket.ts, compare-thread-view-socket.ts, compare-turns.ts (1/3), compare-data-loss-socket.ts, compare-turns.ts (2/3), compare-turns.ts (3/3)

## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
error[E0308]: mismatched types
error: could not compile `ocean-server` (lib) due to 2 previous errors
error: could not compile `ocean-server` (lib test) due to 2 previous errors
```
