//! `CheckpointRollbackService`: rewinds the provider's conversation, puts the
//! files back and records it. A step that fails is reported to the person;
//! nothing here discards a snapshot.

use std::{path::PathBuf, sync::Arc};

use ocean_orchestrator::{RestoreIsolation, State, rewound, state::Table};
use serde_json::{Value, json};

use super::{Effect, Inner, by_id, lock, set, text};
use crate::orchestrator::{SqlState, react, restore};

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
    scope: Value,
    checkpoint: Value,
    target: Value,
    /// The conversation's turns that have not been rewound already.
    turns: Vec<Value>,
    /// Snapshots the rewind makes stale, to be moved out of their names.
    stale_refs: Vec<String>,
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
        let status = text(&checkpoint, "status");
        if !set(&provider_thread, "providerSessionId")
            || set(&scope, "repositoryPath")
            || checkpoint["scopeId"] != scope["id"]
            || !(status == "ready" || (!restore_files && matches!(status, "error" | "missing")))
        {
            return Err(invalid());
        }
        if provider_thread["id"] != thread["activeProviderThreadId"]
            || provider_thread["providerInstanceId"] != thread["modelSelection"]["instanceId"]
        {
            return Err(failure("the thread's active provider changed"));
        }
        // A baseline between two runs belongs to a provider handoff.
        if !set(&checkpoint, "appRunOrdinal")
            && !set(&checkpoint, "runId")
            && checkpoint["ordinalWithinScope"].as_i64() > Some(0)
        {
            return Err(failure(
                "rewinding to a provider handoff is not supported yet",
            ));
        }
        let ordinal = ordinal_of(&checkpoint);
        let attempts = rows(Table::Attempts)?;
        let turns = rows(Table::ProviderTurns)?;
        let target = if ordinal == 0 {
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
        let stale_refs = checkpoints
            .iter()
            .filter(|candidate| {
                candidate["scopeId"] == scope["id"]
                    && !matches!(text(candidate, "status"), "stale" | "missing")
                    && ordinal_of(candidate) > ordinal
            })
            .map(|candidate| text(candidate, "ref").to_string())
            .collect();
        let session = by_id(
            rows(Table::ProviderSessions)?,
            &provider_thread["providerSessionId"],
        );
        Ok(Some(Rewind {
            thread,
            provider_thread,
            session,
            scope,
            checkpoint,
            target,
            turns: kept_turns,
            stale_refs,
            anything_to_rewind: discards_runs && !never_started,
        }))
    }

    async fn try_rewind(self: &Arc<Self>, effect: &Effect) -> Result<(), Failure> {
        let Some(rewind) = self.rewind_target(effect)? else {
            return Ok(());
        };
        let thread_id = effect.thread_id.as_str();
        let restore_files = effect.payload["restoreFiles"] != false;
        let cwd = PathBuf::from(text(&rewind.scope, "cwd"));
        let selection = rewind.thread["modelSelection"].clone();
        let policy = self.policy(&rewind.thread).map_err(failure)?;
        let opened = self
            .open_session(
                thread_id,
                &selection,
                &rewind.provider_thread,
                rewind.session.as_ref(),
                &policy,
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
        if restore_files && text(&rewind.checkpoint, "status") == "ready" {
            let (folder, name, request) = (
                cwd.clone(),
                text(&rewind.checkpoint, "ref").to_string(),
                effect.command_id.clone(),
            );
            tokio::task::spawn_blocking(move || restore::restore_files(&folder, &name, &request))
                .await
                .map_err(failure)?
                .map_err(failure)?;
        }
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
        let (refs, request) = (rewind.stale_refs, effect.command_id.clone());
        if !refs.is_empty() {
            let kept = tokio::task::spawn_blocking(move || {
                let names: Vec<&str> = refs.iter().map(String::as_str).collect();
                restore::keep_stale_refs(&cwd, &names, &request)
            })
            .await;
            match kept {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("keeping stale snapshots failed: {error}"),
                Err(error) => eprintln!("keeping stale snapshots failed: {error}"),
            }
        }
        Ok(())
    }
}
