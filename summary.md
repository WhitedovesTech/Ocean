# SHORT RUN: 7 scripts

branch=`ci/rust-orch-settle` | commit=`6ac49da8c93` | run=#101 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52890647444)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-settlement.ts | 12 | 0 | 0 |  | 2s |
| compare-orchestrator.ts | 56 | 0 | 0 |  | 1m 8s |
| compare-settlement-socket.ts | 21 | 0 | 0 |  | 2m 35s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 37s |
| compare-settlement-pull-socket.ts | 3 | 0 | 0 |  | 2m 21s |
| compare-mcp-calls-socket.ts | 45 | 0 | 0 |  | 1m 17s |
| compare-mcp-delegation-socket.ts | 79 | 0 | 1 |  | 1m 0s |
| **Total** | **273** | **0** | **1** | **0** | **9m 0s** |
