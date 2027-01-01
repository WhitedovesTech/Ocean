# SHORT RUN: 2 scripts

branch=`ci/rust-antig-apps` | commit=`e4817beaf54` | run=#140 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53178519280)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-antigravity-socket.ts (FAIL: exit code 1, retried once (4m 47s + 4m 45s)) | 199 | 4 | 0 | retried | 9m 32s |
| compare-mcp-apps-socket.ts | 51 | 0 | 0 |  | 25s |
| **Total** | **250** | **4** | **0** | **0** | **9m 57s** |

**Failed (1):** compare-antigravity-socket.ts

## Failure details

### compare-antigravity-socket.ts

- FAIL the subagent's chat: items -> $.2.outputOmitted: node=true rust=undefined
- FAIL rewind: told the agent -> $.7.method at 8: node="session/set_config_option" rust="session/prompt"
- FAIL rewind again: told the agent -> $.1.method at 8: node="session/set_config_option" rust="session/prompt"
- FAIL a server restart in mid-turn: told the agent -> $.8.method at 8: node="session/set_config_option" rust="session/cancel"

