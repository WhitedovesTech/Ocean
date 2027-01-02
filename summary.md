# SHORT RUN: 9 scripts

branch=`ci/rust-beta3` | commit=`e28cc53af87` | run=#148 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/53256554906)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-assets-socket.ts | 267 | 0 | 0 |  | 16s |
| compare-devices-socket.ts | 135 | 0 | 0 |  | 1m 48s |
| compare-mcp-devices-socket.ts | 36 | 0 | 0 |  | 1m 26s |
| compare-mcp-oauth-socket.ts | 8 | 0 | 0 |  | 5s |
| compare-mcp-signin-socket.ts | 19 | 0 | 0 |  | 11s |
| compare-preview-socket.ts | 85 | 0 | 0 |  | 15s |
| compare-provider-auth-socket.ts | 91 | 0 | 0 | yes | 1m 41s |
| compare-voice-socket.ts | 293 | 0 | 3 |  | 31s |
| compare-browser-socket.ts | 83 | 0 | 0 |  | 52s |
| **Total** | **1017** | **0** | **3** | **1** | **7m 3s** |

**Unstable (1):** compare-provider-auth-socket.ts

## Failure details

### compare-provider-auth-socket.ts

- DIFFER  claude: code twice -> .error.operation: node="complete" rust="respond"

