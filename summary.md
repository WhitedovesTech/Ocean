# SHORT RUN: 1 scripts

branch=`ci/rust-pulls` | commit=`f41d3b965b7` | run=#143 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53182196126)

Jobs: check=`failure`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-descriptor-socket.ts | 128 | 0 | 0 |  | 12s |
| **Total** | **128** | **0** | **0** | **0** | **12s** |

## Rust test & clippy details

```text
=== cargo test failed (exit 101) ===
test setup_script::tests::zz_typed_before_the_prompt_arrives ... FAILED
error: test failed, to rerun pass `-p ocean-server --lib`
error: 1 target failed:
setup_script::tests::zz_typed_before_the_prompt_arrives: thread 'setup_script::tests::zz_typed_before_the_prompt_arrives' (6504) panicked at ocean-server\src\setup_script.rs:570:9: | REPORT 0:started=true typed=8ms done=1713ms ps=7.6.11 | 1:started=true typed=8ms done=1613ms ps=7.6.11 | 2:started=true typed=8ms done=1613ms ps=7.6.11 | 3:started=true typed=6ms done=1613ms ps=7.6.11 | 4:started=true typed=6ms done=1612ms ps=7.6.11 | 5:started=true typed=6ms done=1611ms ps=7.6.11 | 6:started=true typed=8ms done=1620ms ps=7.6.11 | 7:started=true typed=8ms done=1715ms ps=7.6.11 | 8:started=true typed=6ms done=1613ms ps=7.6.11 | 9:started=true typed=6ms done=1718ms ps=7.6.11 | 10:started=true typed=7ms done=1729ms ps=7.6.11 | 11:started=true typed=6ms done=1835ms ps=7.6.11
```
