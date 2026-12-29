# SHORT RUN: 25 scripts

branch=`ci/rust-join2` | commit=`7f316643d36` | run=#36 | [view](https://github.com/WhitedovesTech/Ocean/actions/runs/52621852501)

Jobs: check=`success`, build=`success`

| Script | Passed | Failed | Known differences | Unstable | Time |
| --- | ---: | ---: | ---: | ---: | ---: |
| compare-agent-tools.ts | 75 | 0 | 94 |  | 2m 7s |
| compare-projections.ts | 64 | 0 | 0 |  | 3m 13s |
| compare-orchestrator.ts | 54 | 0 | 0 |  | 53s |
| compare-commands-socket.ts | 57 | 0 | 0 |  | 18s |
| compare-descriptor-socket.ts | 121 | 0 | 0 |  | 4s |
| compare-settings-socket.ts | 48 | 0 | 0 |  | 8s |
| compare-chat-socket.ts | 57 | 0 | 0 |  | 40s |
| compare-diagnostics-socket.ts | 20 | 0 | 4 |  | 17s |
| compare-mcp-socket.ts | 200 | 0 | 0 |  | 45s |
| compare-opencode-status-socket.ts | 687 | 0 | 0 |  | 2m 18s |
| compare-provider-signout-socket.ts | 15 | 0 | 0 |  | 54s |
| compare-provider-status-socket.ts | 116 | 0 | 0 |  | 19s |
| compare-diffs-socket.ts | 12 | 0 | 0 |  | 17s |
| compare-git-socket.ts (FAIL: exit code 1, retried once (1m 25s + 1m 24s)) | 91 | 3 | 0 | retried | 2m 48s |
| compare-launch-socket.ts | 65 | 0 | 0 |  | 1m 38s |
| compare-worktrees-socket.ts | 72 | 0 | 0 |  | 44s |
| compare-stacked-action-socket.ts | 129 | 0 | 77 |  | 3m 56s |
| compare-pull-checkout-socket.ts | 48 | 0 | 32 |  | 5m 2s |
| compare-data-loss-socket.ts (FAIL: exit code 1, retried once (3m 39s + 3m 28s)) | 16 | 2 | 0 | retried | 7m 7s |
| compare-review-guide-socket.ts | 17 | 0 | 7 |  | 18s |
| compare-agent-tools.ts (over MCP) | 75 | 0 | 114 |  | 2m 12s |
| compare-agent-tools.ts (over MCP) | 75 | 0 | 114 |  | 1m 31s |
| compare-mcp-calls-socket.ts (FAIL: exit code 1, retried once (49s + 50s)) | 36 | 1 | 0 | retried | 1m 38s |
| compare-mcp-delegation-socket.ts (FAIL: exit code 1, retried once (50s + 50s)) | 59 | 8 | 0 | retried | 1m 39s |
| compare-mcp-projects-socket.ts | 106 | 0 | 0 |  | 1m 55s |
| compare-mcp-pulls-socket.ts (FAIL: exit code 1, retried once (21s + 22s)) | 67 | 1 | 34 | retried | 43s |
| **Total** | **2382** | **15** | **476** | **0** | **43m 25s** |

**Failed (5):** compare-git-socket.ts, compare-data-loss-socket.ts, compare-mcp-calls-socket.ts, compare-mcp-delegation-socket.ts, compare-mcp-pulls-socket.ts

## Failure details

### compare-git-socket.ts

- FAIL git for-each-ref --format=%(upstream:remotename) refs/heads/remote-only
- FAIL git rev-parse --symbolic-full-name remote-only@{upstream} refs/remotes/origin/HEAD
- FAIL git rev-list --left-right --count refs/heads/remote-only...remote-only@{upstream}

### compare-data-loss-socket.ts

- FAIL its packs are indexed
- FAIL the index leaves the running repack's pack out

### compare-mcp-calls-socket.ts

- FAIL read the stopped thread

### compare-mcp-delegation-socket.ts

- FAIL capabilities
- FAIL capabilities from a finished chat
- FAIL capabilities searched by model
- FAIL capabilities searched by provider
- FAIL capabilities searched by part of a provider
- FAIL capabilities refreshed
- FAIL delegate and wait
- FAIL the list with them

### compare-mcp-pulls-socket.ts

- ONLY RUST request {"method":"POST","url":"/graphql","headers":{"accept":"application/graphql-response+json, application/json","authorization":"Bearer gh-active-token","content-type":"application/json","x-github-api-version":"2022-11-28"},"body":{"operationName":"PullRequestSummaryWithStacks","query":"query PullRequestSummaryWithStacks($_0_owner:String!$_0_name:String!$_0_number:Int!){rateLimit{cost} _0_repository:repository(owner:$_0_owner name:$_0_name){pullRequest(number:$_0_number){...PullReq

