# SHORT RUN: 4 scripts

branch=`ci/rust-antig-rows` | commit=`1def369502e` | run=#146 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53186320753)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-orchestrator.ts | 70 | 0 | 0 |  | 1m 10s |
| compare-antigravity-socket.ts (FAIL: exit code 1, retried once (5m 5s + 5m 14s)) | 208 | 2 | 0 | retried | 10m 19s |
| compare-mcp-apps-socket.ts | 51 | 0 | 0 |  | 23s |
| compare-provider-auth-socket.ts | 91 | 0 | 0 | yes | 1m 39s |
| **Total** | **420** | **2** | **0** | **1** | **13m 31s** |

**Failed (1):** compare-antigravity-socket.ts

**Unstable (1):** compare-provider-auth-socket.ts

## Failure details

### compare-antigravity-socket.ts

- FAIL a read agy marks failed: items -> $.2.output.isError: node=true rust=undefined
- FAIL the subagent's chat: items -> $.2.outputOmitted: node=true rust=undefined

### compare-provider-auth-socket.ts

- DIFFER  claude: code twice -> .error.operation: node="complete" rust="respond"

