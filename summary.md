# SHORT RUN: 4 scripts

branch=`ci/rust-review-fixes` | commit=`bf4e69898ac` | run=#97 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52883184993)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-task-folder-launch-socket.ts | 11 | 0 | 0 |  | 36s |
| compare-worktrees-socket.ts | 72 | 0 | 0 |  | 58s |
| compare-data-loss-socket.ts | 18 | 0 | 0 |  | 3m 36s |
| compare-worktree-cleanup-socket.ts | 94 | 0 | 0 |  | 3m 35s |
| **Total** | **195** | **0** | **0** | **0** | **8m 45s** |

## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test lease_race_tests::storage_cleanup_keeps_what_a_rewind_is_putting_back ... FAILED
error: test failed, to rerun pass `-p ocean-server --lib`
error: 1 target failed:
lease_race_tests::storage_cleanup_keeps_what_a_rewind_is_putting_back: thread 'lease_race_tests::storage_cleanup_keeps_what_a_rewind_is_putting_back' (7644) panicked at ocean-server\src\lease_race_tests.rs:235:5: | cleanup never removes it: {"trigger":"manual","startedAt":"2026-12-31T02:12:16.716Z","finishedAt":"2026-12-31T02:12:16.750Z","entries":[{"kind":"worktree","outcome":"kept","reason":"Settled moments ago","path":"C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\ocean-lease-f74b936d-c7bd-4e7c-bcfa-ac25f11c2197\\worktrees\\project\\feature","projectPath":"C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\ocean-lease-f74b936d-c7bd-4e7c-bcfa-ac25f11c2197\\project","threadId":"t","threadTitle":"t","bytes":null,"files":null}],"counts":{"removed":0,"kept":1,"failed":0},"bytesFreed":0,"omittedCount":0}
```
