# SHORT RUN: 4 scripts

branch=`ci/rust-antig-queue` | commit=`3d4b38c7ed0` | run=#144 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53183497119)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 70 | 0 | 0 |  | 1m 31s |
| compare-antigravity-socket.ts (FAIL: exit code 1, retried once (4m 53s + 5m 1s)) | 202 | 1 | 0 | retried | 9m 55s |
| compare-mcp-apps-socket.ts | 51 | 0 | 0 |  | 24s |
| compare-provider-auth-socket.ts | 91 | 0 | 0 |  | 52s |
| **Total** | **414** | **1** | **0** | **0** | **12m 41s** |

**Failed (1):** compare-antigravity-socket.ts

## Failure details

### compare-antigravity-socket.ts

- FAIL the subagent's chat: items -> $.2.outputOmitted: node=true rust=undefined

