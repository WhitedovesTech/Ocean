# Ocean team and handover

Ocean is an unofficial build. Source lives in `WhitedovesTech/Ocean` (public since 2026-12-23, so GitHub test runs are free). Compiled Windows builds go to `WhitedovesTech/Release_Harness` (public, releases only, no source and no README).

## Who does what

| Role                                                        | Models                                                                                                            |
| ----------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| **Council**: plans, architecture, reviews, merges to `main` | 6.3 Astra (low–high), Opus 5.6 (low–high), Antigravity Carbon, Antigravity Neon                                   |
| **Workers**: build scoped tasks the council hands out       | Sonnet 5.6, OpenCode DeepSeek v4.1 Flash 1214 (free), Haiku 5.5, Terra 6.1, Neon (orchestrator) → Helium (worker) |

A worker does not change the plan it was given. If the plan is wrong, it stops and writes why in the handover note.

## Any model can stop at any moment

Every subscription has a 5-hour and a weekly quota, so any model can be cut off mid-task. Work so that someone else can pick it up at any point:

1. **Work on a branch, not `main`.** A push to `main` runs every test, then publishes a test build (a prerelease). Installed apps update only after the **Ocean Promote Release** workflow is run for it, and only the owner decides that. Test a branch first by pushing it to `ci/<name>`, which publishes nothing. Only the council merges to `main`, and only finished, checked work. Never run `git push` yourself: the public repository has its own clean history, and only the council publishes to it, with the private publish script.
2. **Commit in small steps.** Commit after each step that leaves the code working, with a `wip:` prefix if the task isn't done. Uncommitted work is lost work.
3. **Keep `.ocean/handover.md` current** (gitignored, shared by every model on this machine). Update it before any long command and whenever a step finishes:
   - **Goal**: the task in a sentence, and who assigned it.
   - **Branch / last commit**.
   - **Done**: steps finished and verified.
   - **Next**: the exact next step.
   - **Running**: anything still running (build, server, CI run), with its PID or URL.
   - **Watch out**: anything the next model must not redo or break.
4. **Before you run out**, if you can tell it's coming: finish or undo the current edit, commit, update the note, and stop. Do not start a new step.
5. **Picking up**: read `.ocean/handover.md`, then `git status` and `git log -5`, and trust the code over the note if they disagree. Do not redo finished steps. Start a long-running process again only after you've confirmed the note's PID is no longer running.
6. **Changing device**: ask the owner. Branches on this machine carry private history, so they are not pushed.

## Pause instead of hand over when

- The task needs a council decision and no council model has quota left: pause and write the open question in the note.
- Only a model with less context or capability is free for council work (architecture, security, release, history rewrite): pause.
- A destructive or outward-facing step is half-done (force push, release, repo settings): do not hand it to another model mid-step. Finish it or roll it back first, then hand over.
