//! A turn that starts a fork the provider is to make itself
//! (`nativeForkTransfer`), and the history told to a new session when it
//! cannot.

use serde_json::{Value, json};

use crate::{
    Env, PendingEvent, State, StateError, fork_history,
    handoff::{self, ProviderHandoff},
    ids,
    rules::*,
    state::Table,
};

/// The fork a run is to take up, and what the provider is asked for.
pub struct NativeFork {
    pub transfer: Value,
    /// `forkThread`'s input, but for the model and runtime policy, or nothing
    /// when the source can no longer be forked as it is.
    pub request: Option<Value>,
}

struct Source {
    thread: Value,
    runs: Vec<Value>,
    attempts: Vec<Value>,
    run: Value,
    provider_thread: Value,
}

fn source(state: &dyn State, transfer: &Value) -> Result<Option<Source>, StateError> {
    let source_id = text(transfer, "sourceThreadId");
    let Some(thread) = state.thread(source_id)? else {
        return Ok(None);
    };
    let runs = state.rows(source_id, Table::Runs)?;
    let attempts = state.rows(source_id, Table::Attempts)?;
    let run_id = opt_text(&transfer["sourcePoint"], "runId");
    let Some(run) = runs
        .iter()
        .find(|run| Some(text(run, "id")) == run_id)
        .cloned()
    else {
        return Ok(None);
    };
    let provider_thread = state
        .rows(source_id, Table::ProviderThreads)?
        .into_iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"]);
    Ok(provider_thread.map(|provider_thread| Source {
        thread,
        runs,
        attempts,
        run,
        provider_thread,
    }))
}

/// The pending native fork of this run. `capabilities` are the open session's.
pub fn native_fork(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    capabilities: &Value,
) -> Result<Option<NativeFork>, StateError> {
    let Some(transfer) = state
        .rows(thread_id, Table::ContextTransfers)?
        .into_iter()
        .find(|transfer| {
            text(transfer, "type") == "fork"
                && text(transfer, "targetThreadId") == thread_id
                && text(transfer, "targetRunId") == run_id
                && text(transfer, "status") == "pending"
                && transfer["resolution"].is_null()
        })
    else {
        return Ok(None);
    };
    let Some(source) = source(state, &transfer)? else {
        return Err(StateError(format!(
            "Native fork transfer {} has no source provider execution.",
            text(&transfer, "id")
        )));
    };
    let source_id = text(&source.thread, "id");
    let turns = state.rows(source_id, Table::ProviderTurns)?;
    let attempt_id = text(&source.run, "activeAttemptId");
    let turn = turns
        .iter()
        .filter(|turn| text(turn, "runAttemptId") == attempt_id)
        .max_by_key(|turn| int(turn, "ordinal"))
        .or_else(|| {
            let named = source
                .attempts
                .iter()
                .find(|attempt| text(attempt, "id") == attempt_id)?;
            turns
                .iter()
                .find(|turn| turn["id"] == named["providerTurnId"])
        });
    // The source may have started a turn since the fork was planned.
    let busy = source
        .runs
        .iter()
        .any(|run| int(run, "ordinal") > int(&source.run, "ordinal") && is_active_run(run));
    let boundary = turn.is_some_and(|turn| set(turn, "nativeTurnRef"));
    let busy_allowed = flag(&capabilities["threads"], "canForkWhileSourceRunning")
        && (boundary || !flag(&capabilities["turns"], "exposesNativeTurnId"));
    let request = if matches!(text(&source.run, "status"), "completed" | "waiting")
        && (!busy || busy_allowed)
    {
        // Rolled-back turns are no longer in the source conversation.
        let rolled_back: Vec<&Value> = source
            .attempts
            .iter()
            .filter(|attempt| {
                source.runs.iter().any(|run| {
                    run["id"] == attempt["runId"] && text(run, "status") == "rolled_back"
                })
            })
            .map(|attempt| &attempt["id"])
            .collect();
        let kept: Vec<&Value> = turns
            .iter()
            .filter(|turn| {
                turn["runAttemptId"].is_null() || !rolled_back.contains(&&turn["runAttemptId"])
            })
            .collect();
        let mut request = json!({
            "sourceProviderThread": source.provider_thread,
            "sourceProviderTurns": kept,
            "targetThreadId": thread_id,
        });
        if let Some(turn) = turn {
            request["providerTurnId"] = turn["id"].clone();
        }
        let message = state
            .rows(source_id, Table::Messages)?
            .into_iter()
            .find(|message| message["id"] == source.run["userMessageId"]);
        if let Some(message) = message {
            request["message"] = message;
        }
        Some(request)
    } else {
        None
    };
    Ok(Some(NativeFork { transfer, request }))
}

/// The records of telling a new session what the fork could not take over,
/// with why the provider's own fork failed when it did.
pub fn portable_fallback(
    state: &dyn State,
    env: &mut Env<'_>,
    thread_id: &str,
    run_id: &str,
    transfer: &Value,
    failure: Option<&str>,
) -> Result<Vec<PendingEvent>, StateError> {
    let thread = state
        .thread(thread_id)?
        .ok_or_else(|| StateError("the forked thread is missing".to_string()))?;
    let run = state
        .rows(thread_id, Table::Runs)?
        .into_iter()
        .find(|run| text(run, "id") == run_id)
        .ok_or_else(|| StateError(format!("Run {run_id} was not found.")))?;
    let Some(source) = source(state, transfer)? else {
        return Err(StateError(format!(
            "Native fork transfer {} has no source provider execution.",
            text(transfer, "id")
        )));
    };
    let items = fork_history::forked(
        state,
        &source.thread,
        &source.runs,
        &source.attempts,
        int(&source.run, "ordinal"),
        &thread,
    )?;
    let now = env.now_iso();
    let instance = text(&run, "providerInstanceId").to_string();
    let from = text(&source.run, "providerInstanceId").to_string();
    let prepared = handoff::provider_handoff(ProviderHandoff {
        id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, &from, &instance),
        thread_id,
        source_thread_id: None,
        target_run_id: run_id,
        transfer_id: transfer["id"].clone(),
        from_provider_thread_ids: vec![source.provider_thread["id"].clone()],
        to_provider_thread_id: text(&run, "providerThreadId"),
        covered: fork_history::covered_ordinals(&source.runs, items.iter()),
        runs: &source.runs,
        strategy: "full_thread_summary",
        items: &items,
        created_at: &now,
        token_cap: env
            .settings
            .handoff_token_cap
            .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
    });
    let mut resolved = transfer.clone();
    resolved["targetProviderInstanceId"] = json!(instance);
    resolved["status"] = json!("resolved_portable");
    resolved["resolution"] =
        json!({ "strategy": "portable_context", "contextHandoffId": prepared["id"] });
    resolved["error"] = Value::Null;
    resolved["updatedAt"] = json!(now);
    let mut events = vec![
        env.event("context-handoff.updated", thread_id, prepared),
        env.event("context-transfer.updated", thread_id, resolved),
    ];
    if let Some(failure) = failure {
        let ordinal = state
            .rows(thread_id, Table::TurnItems)?
            .iter()
            .filter(|item| text(item, "runId") == run_id)
            .map(|item| int(item, "ordinal"))
            .max()
            .unwrap_or(0)
            .max(0)
            + 1;
        let notice = json!({
            "id": ids::run_signal_turn_item(run_id, "native-fork-fallback"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": run["rootNodeId"],
            "providerThreadId": run["providerThreadId"],
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": "Native fork failed",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "system_notice",
            "message": format!(
                "Could not fork the source conversation natively ({failure}). Started a fresh session with its history."
            ),
        });
        events.push(env.event("turn-item.updated", thread_id, notice));
    }
    for event in &mut events {
        event.run_id = Some(run_id.to_string());
        event.provider_instance_id = Some(instance.clone());
    }
    Ok(events)
}
