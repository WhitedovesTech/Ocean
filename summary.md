# SHORT RUN: 9 scripts

branch=`ci/rust-join3fix` | commit=`84bf3286ee3` | run=#55 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52813321437)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-project-files-socket.ts | 88 | 0 | 0 |  | 11s |
| compare-project-search-socket.ts (FAIL: exit code 1, retried once (1m 34s + 1m 32s)) | 109 | 1 | 0 | retried | 3m 6s |
| compare-devices-socket.ts | 131 | 0 | 0 |  | 1m 42s |
| compare-network-socket.ts | 21 | 0 | 0 |  | 46s |
| compare-usage-socket.ts | 5979 | 0 | 0 |  | 20s |
| compare-data-loss-socket.ts | 18 | 0 | 0 |  | 3m 44s |
| compare-mcp-projects-socket.ts | 106 | 0 | 0 | yes | 4m 34s |
| compare-browser-socket.ts | 83 | 0 | 0 | yes | 1m 28s |
| compare-scheduled-tasks-socket.ts | 90 | 0 | 3 |  | 1m 42s |
| **Total** | **6625** | **1** | **3** | **2** | **17m 33s** |

**Failed (1):** compare-project-search-socket.ts

**Unstable (2):** compare-mcp-projects-socket.ts, compare-browser-socket.ts

## Failure details

### compare-project-search-socket.ts

- FAIL contents limit


## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test project_files::tests::content_search_leaves_the_state_folder_out ... FAILED
test project_files::tests::hidden_files_take_no_room_and_are_not_counted ... FAILED
test project_files::tests::ignored_files_leave_the_state_folder_out ... FAILED
test project_files::tests::listing_leaves_the_state_folder_out ... FAILED
test project_files::tests::name_search_leaves_the_state_folder_out ... FAILED
error: test failed, to rerun pass `-p ocean-server --lib`
error: 1 target failed:
project_files::tests::content_search_leaves_the_state_folder_out: thread 'project_files::tests::content_search_leaves_the_state_folder_out' (7480) panicked at ocean-server\src\project_files.rs:1615:48: | called `Result::unwrap()` on an `Err` value: Os { code: 3, kind: NotFound, message: "The system cannot find the path specified." }
project_files::tests::hidden_files_take_no_room_and_are_not_counted: thread 'project_files::tests::hidden_files_take_no_room_and_are_not_counted' (7056) panicked at ocean-server\src\project_files.rs:1608:16: | Once instance has previously been poisoned
project_files::tests::ignored_files_leave_the_state_folder_out: thread 'project_files::tests::ignored_files_leave_the_state_folder_out' (5456) panicked at ocean-server\src\project_files.rs:1608:16: | Once instance has previously been poisoned
project_files::tests::listing_leaves_the_state_folder_out: thread 'project_files::tests::listing_leaves_the_state_folder_out' (3620) panicked at ocean-server\src\project_files.rs:1608:16: | Once instance has previously been poisoned
project_files::tests::name_search_leaves_the_state_folder_out: thread 'project_files::tests::name_search_leaves_the_state_folder_out' (1908) panicked at ocean-server\src\project_files.rs:1608:16: | Once instance has previously been poisoned
```
