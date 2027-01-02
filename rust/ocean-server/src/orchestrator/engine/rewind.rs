//! `CheckpointRollbackService`: rewinds the provider's conversation, puts the
//! files back and records it. A step that fails is reported to the person;
//! nothing here discards a snapshot.

use std::{path::PathBuf, sync::Arc};

use ocean_orchestrator::{
    RestoreIsolation, State, repository_rewind_checkpoint, rewind_handoff, rewound, state::Table,
};
use serde_json::{Value, json};

use super::{Effect, Inner, by_id, lock, set, text};
use crate::orchestrator::{SqlState, react, restore, snapshots};

/// What a failed rewind tells the person.
const FAILED: &str = "The provider could not roll back this conversation. Try again; if it keeps failing, check the provider and server logs.";
const INDEX_LOCKED: &str =
    "Git's index is locked. Wait for other Git operations to finish, then try again.";

/// Why a rewind did not happen, for the log, and what the person is told.
struct Failure {
    detail: String,
    message: &'static str,
}

fn failure(detail: impl std::fmt::Display) -> Failure {
    let detail = detail.to_string();
    let message = if detail.contains("index.lock") {
        INDEX_LOCKED
    } else {
        FAILED
    };
    Failure { detail, message }
}

/// The run ordinal a checkpoint stands after.
fn ordinal_of(checkpoint: &Value) -> i64 {
    checkpoint["appRunOrdinal"]
        .as_i64()
        .or_else(|| checkpoint["ordinalWithinScope"].as_i64())
        .unwrap_or(0)
}

/// What the rewind reads before it reaches the provider.
struct Rewind {
    thread: Value,
    provider_thread: Value,
    session: Option<Value>,
    target: Value,
    /// The conversation's turns that have not been rewound already.
    turns: Vec<Value>,
    /// Snapshots the rewind makes stale, grouped by folder cwd.
    stale_refs: Vec<(PathBuf, Vec<String>)>,
    /// Folders and checkpoint refs to restore together.
    restore_targets: Vec<restore::RestoreTarget>,
    anything_to_rewind: bool,
}

impl Inner {
    pub(super) async fn rewind(
        self: &Arc<Self>,
        effect: &Effect,
        will_retry: bool,
    ) -> Result<(), String> {
        let Err(failure) = self.try_rewind(effect).await else {
            return Ok(());
        };
        if !will_retry {
            let command = json!({
                "type": "checkpoint.rollback.fail",
                "commandId": format!("{}:rollback-failed", effect.command_id),
                "threadId": effect.thread_id,
                "requestId": effect.command_id,
                "message": failure.message,
            });
            if let Err(error) = self.dispatch(command) {
                eprintln!("recording a failed rewind failed: {error}");
            }
        }
        Err(failure.detail)
    }

    fn rewind_target(&self, effect: &Effect) -> Result<Option<Rewind>, Failure> {
        let reader = self.reader();
        let state = SqlState(&reader);
        let thread_id = effect.thread_id.as_str();
        let payload = &effect.payload;
        let rows = |table: Table| state.rows(thread_id, table).map_err(failure);
        let Some(thread) = state.thread(thread_id).map_err(failure)? else {
            return Err(failure("the thread was not found"));
        };
        if set(&thread, "deletedAt") {
            return Ok(None);
        }
        let runs = rows(Table::Runs)?;
        if runs
            .iter()
            .any(|run| matches!(text(run, "status"), "running" | "waiting"))
        {
            return Err(failure("a run is active"));
        }
        let invalid = || failure("the rollback target is incomplete or invalid");
        let provider_thread = by_id(rows(Table::ProviderThreads)?, &payload["providerThreadId"])
            .ok_or_else(invalid)?;
        let checkpoints = rows(Table::Checkpoints)?;
        let checkpoint =
            by_id(checkpoints.clone(), &payload["checkpointId"]).ok_or_else(invalid)?;
        let scopes = rows(Table::CheckpointScopes)?;
        let scope = by_id(scopes.clone(), &payload["scopeId"]).ok_or_else(invalid)?;
        let restore_files = payload["restoreFiles"] != false;
        let in_task_folder = thread["worktreePath"]
            .as_str()
            .map(|path| state.in_task_folder(path))
            .transpose()
            .map_err(failure)?
            .unwrap_or(false);
        let ordinal = ordinal_of(&checkpoint);
        let repo_scopes: Vec<&Value> = scopes
            .iter()
            .filter(|candidate| set(candidate, "repositoryPath"))
            .collect();
        let repo_targets: Vec<(&Value, &Value)> = if restore_files && in_task_folder {
            repo_scopes
                .iter()
                .filter_map(|candidate| {
                    let target =
                        repository_rewind_checkpoint(&checkpoints, text(candidate, "id"), ordinal)?;
                    Some((*candidate, target))
                })
                .collect()
        } else {
            Vec::new()
        };
        let status = text(&checkpoint, "status");
        if !set(&provider_thread, "providerSessionId")
            || set(&scope, "repositoryPath")
            || checkpoint["scopeId"] != scope["id"]
            || !(status == "ready"
                || (!restore_files && matches!(status, "error" | "missing"))
                || (restore_files && status == "missing" && !repo_targets.is_empty()))
        {
            return Err(invalid());
        }
        if provider_thread["id"] != thread["activeProviderThreadId"]
            || provider_thread["providerInstanceId"] != thread["modelSelection"]["instanceId"]
        {
            return Err(failure("the thread's active provider changed"));
        }
        // A baseline between two runs stands where another provider took over.
        let intermediate = !set(&checkpoint, "appRunOrdinal")
            && !set(&checkpoint, "runId")
            && checkpoint["ordinalWithinScope"].as_i64() > Some(0);
        if intermediate
            && (restore_files
                || rewind_handoff(&state, thread_id, &provider_thread, &scope, &checkpoint)
                    .map_err(failure)?
                    .is_none())
        {
            return Err(invalid());
        }
        let attempts = rows(Table::Attempts)?;
        let turns = rows(Table::ProviderTurns)?;
        let target = if ordinal == 0 || intermediate {
            json!({ "type": "thread_start", "checkpointId": checkpoint["id"], "appRunOrdinal": 0 })
        } else {
            let unavailable = || failure("the target's provider turn is unavailable");
            let run = runs
                .iter()
                .find(|run| {
                    run["ordinal"].as_i64() == Some(ordinal) && text(run, "status") != "rolled_back"
                })
                .ok_or_else(unavailable)?;
            let attempt =
                by_id(attempts.clone(), &run["activeAttemptId"]).ok_or_else(unavailable)?;
            let turn = turns
                .iter()
                .filter(|turn| turn["runAttemptId"] == attempt["id"])
                .max_by_key(|turn| turn["ordinal"].as_i64())
                .or_else(|| {
                    turns
                        .iter()
                        .find(|turn| turn["id"] == attempt["providerTurnId"])
                })
                .filter(|turn| turn["providerThreadId"] == provider_thread["id"])
                .ok_or_else(unavailable)?;
            let mut target = json!({
                "type": "provider_turn",
                "checkpointId": checkpoint["id"],
                "appRunOrdinal": ordinal,
                "providerTurn": turn,
            });
            if let Some(message) = by_id(rows(Table::Messages)?, &run["userMessageId"]) {
                target["message"] = message;
            }
            target
        };
        if restore_files
            && !matches!(
                state
                    .restore_isolation(thread_id, text(&scope, "cwd"))
                    .map_err(failure)?,
                RestoreIsolation::Isolated
            )
        {
            return Err(failure("the workspace is shared"));
        }
        let rolled_back: Vec<&Value> = runs
            .iter()
            .filter(|run| text(run, "status") == "rolled_back")
            .collect();
        let gone: Vec<&Value> = attempts
            .iter()
            .filter(|attempt| rolled_back.iter().any(|run| run["id"] == attempt["runId"]))
            .map(|attempt| &attempt["id"])
            .collect();
        let kept_turns = turns
            .iter()
            .filter(|turn| {
                turn["providerThreadId"] == provider_thread["id"]
                    && (turn["runAttemptId"].is_null() || !gone.contains(&&turn["runAttemptId"]))
            })
            .cloned()
            .collect::<Vec<_>>();
        let discards_runs = runs.iter().any(|run| {
            run["ordinal"].as_i64() > Some(ordinal)
                && matches!(
                    text(run, "status"),
                    "completed" | "interrupted" | "failed" | "cancelled"
                )
        });
        // A prompt stopped before the provider started left nothing to rewind.
        let never_started =
            provider_thread["nativeThreadRef"]["nativeId"].is_null() && kept_turns.is_empty();
        let mut stale_refs: Vec<(PathBuf, Vec<String>)> = Vec::new();
        let root_stale: Vec<String> = checkpoints
            .iter()
            .filter(|candidate| {
                candidate["scopeId"] == scope["id"]
                    && !matches!(text(candidate, "status"), "stale" | "missing")
                    && ordinal_of(candidate) > ordinal
            })
            .map(|candidate| text(candidate, "ref").to_string())
            .collect();
        if !root_stale.is_empty() {
            stale_refs.push((PathBuf::from(text(&scope, "cwd")), root_stale));
        }
        for repo in &repo_scopes {
            let repo_stale: Vec<String> = checkpoints
                .iter()
                .filter(|candidate| {
                    candidate["scopeId"] == repo["id"]
                        && !matches!(text(candidate, "status"), "stale" | "missing")
                        && candidate["ordinalWithinScope"].as_i64() > Some(ordinal)
                })
                .map(|candidate| text(candidate, "ref").to_string())
                .collect();
            if !repo_stale.is_empty() {
                stale_refs.push((PathBuf::from(text(repo, "cwd")), repo_stale));
            }
        }
        let restore_targets = if restore_files {
            let mut owned_scopes: Vec<(String, String)> = vec![(
                text(&scope, "id").to_string(),
                text(&scope, "cwd").to_string(),
            )];
            for repo in &repo_scopes {
                owned_scopes.push((text(repo, "id").to_string(), text(repo, "cwd").to_string()));
            }
            // Also exclude live nested repositories added after the last checkpoint (M5).
            let worktree = thread["worktreePath"].as_str();
            for folder in crate::workspace_folders::for_thread_conn(&reader, worktree) {
                let id = format!("live:{}", folder.path);
                if !owned_scopes.iter().any(|(_, cwd)| cwd == &folder.path) {
                    owned_scopes.push((id, folder.path));
                }
            }
            let all_scopes: Vec<(&str, &str)> = owned_scopes
                .iter()
                .map(|(id, cwd)| (id.as_str(), cwd.as_str()))
                .collect();
            let nested = snapshots::nested_scope_paths(&all_scopes);
            let exclude_for = |id: &str| -> Vec<String> {
                nested
                    .iter()
                    .find(|(scope_id, _)| scope_id == id)
                    .map_or_else(Vec::new, |(_, paths)| paths.clone())
            };
            let mut targets = Vec::new();
            if status == "ready" {
                targets.push(restore::RestoreTarget {
                    cwd: PathBuf::from(text(&scope, "cwd")),
                    checkpoint_ref: text(&checkpoint, "ref").to_string(),
                    exclude_paths: exclude_for(text(&scope, "id")),
                });
            }
            for (repo_scope, repo_checkpoint) in repo_targets {
                targets.push(restore::RestoreTarget {
                    cwd: PathBuf::from(text(repo_scope, "cwd")),
                    checkpoint_ref: text(repo_checkpoint, "ref").to_string(),
                    exclude_paths: exclude_for(text(repo_scope, "id")),
                });
            }
            targets
        } else {
            Vec::new()
        };
        let session = by_id(
            rows(Table::ProviderSessions)?,
            &provider_thread["providerSessionId"],
        );
        Ok(Some(Rewind {
            thread,
            provider_thread,
            session,
            target,
            turns: kept_turns,
            stale_refs,
            restore_targets,
            anything_to_rewind: discards_runs && !never_started,
        }))
    }

    async fn try_rewind(self: &Arc<Self>, effect: &Effect) -> Result<(), Failure> {
        let Some(rewind) = self.rewind_target(effect)? else {
            return Ok(());
        };
        let thread_id = effect.thread_id.as_str();
        let restore_files = effect.payload["restoreFiles"] != false;
        // Asked first: history cut from the provider does not come back if the
        // files cannot.
        let targets = rewind.restore_targets.clone();
        tokio::task::spawn_blocking(move || restore::verify_restorable(&targets))
            .await
            .map_err(failure)?
            .map_err(failure)?;
        let selection = rewind.thread["modelSelection"].clone();
        let policy = self.policy(&rewind.thread).map_err(failure)?;
        let opened = self
            .open_session(
                thread_id,
                &selection,
                &rewind.provider_thread,
                rewind.session.as_ref(),
                &policy,
                false,
            )
            .await
            .map_err(failure)?;
        let mut snapshot = None;
        if rewind.anything_to_rewind {
            let input = json!({
                "providerThread": rewind.provider_thread,
                "target": rewind.target,
                "providerThreadTurns": rewind.turns,
            });
            let answered = opened
                .session
                .rollback_thread(&input)
                .await
                .map_err(failure)?;
            snapshot = Some(answered["providerThread"].clone());
        }
        // Held across the file restore, the commit and the stale-ref renaming,
        // never during the provider call above.
        let worktree = rewind.thread["worktreePath"]
            .as_str()
            .filter(|_| restore_files)
            .map(str::to_string);
        let lease = restore::take_lease(worktree).await;
        let targets = if restore_files {
            // The provider call took its time: the thread may be gone, have run
            // again or no longer be alone in the folder.
            let Some(now) = self.rewind_target(effect)? else {
                return Ok(());
            };
            if turn_ids(&now.turns) != turn_ids(&rewind.turns) {
                return Err(failure("the thread changed during the rewind"));
            }
            now.restore_targets
        } else {
            Vec::new()
        };
        let _lease = restore::restore_holding(lease, targets, effect.command_id.clone())
            .await
            .map_err(failure)?;
        {
            let reader = self.reader();
            let mut input = effect.payload.clone();
            input["threadId"] = json!(thread_id);
            let (plan, now) = {
                let mut host = lock(&self.host);
                let mut env = host.env();
                let plan = rewound(&SqlState(&reader), &input, snapshot.as_ref(), &mut env)
                    .map_err(failure)?;
                (plan, env.now_iso())
            };
            if plan.events.is_empty() {
                return Ok(());
            }
            let events = plan.events.clone();
            self.writer.write(plan, now).map_err(failure)?;
            react(&self.writer, &reader, &events, &self.host).map_err(failure)?;
        }
        // Stale snapshots leave their ordinal names to the turns that come next.
        let (stale_groups, request) = (rewind.stale_refs, effect.command_id.clone());
        if !stale_groups.is_empty() {
            let kept = tokio::task::spawn_blocking(move || {
                for (folder, refs) in stale_groups {
                    let names: Vec<&str> = refs.iter().map(String::as_str).collect();
                    restore::keep_stale_refs(&folder, &names, &request)?;
                }
                Ok::<_, restore::RestoreError>(())
            })
            .await;
            match kept {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("keeping stale snapshots failed: {error}"),
                Err(error) => eprintln!("keeping stale snapshots failed: {error}"),
            }
        }
        Ok(())
    }
}

fn turn_ids(turns: &[Value]) -> Vec<&str> {
    turns.iter().map(|turn| text(turn, "id")).collect()
}
