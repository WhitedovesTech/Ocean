//! A turn whose stored conversation could not be resumed: it moves to a fresh
//! session, which is told the thread's history (`recoveryRecords`).

use serde_json::{Value, json};

use crate::{
    Emitter, Env, PendingEvent, Plan, Refusal, State, StateError,
    emit::Meta,
    fork_history,
    handoff::{self, HistoryItem, HistoryMode, ProviderHandoff},
    ids,
    rules::*,
    state::Table,
};

/// Why a stored conversation is left without trying to resume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostHistory {
    /// History may or may not have reached it.
    Uncertain,
    /// The provider refuses what it holds on every turn.
    Rejected,
}

pub fn lost_history(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    driver: &str,
) -> Result<Option<LostHistory>, StateError> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = runs.iter().find(|run| text(run, "id") == run_id) else {
        return Ok(None);
    };
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let Some(provider_thread) = provider_threads
        .iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"])
    else {
        return Ok(None);
    };
    let native = &provider_thread["nativeThreadRef"]["nativeId"];
    let handoffs = state.rows(thread_id, Table::ContextHandoffs)?;
    let told = |handoff: &&Value| {
        handoff["toProviderThreadId"] == provider_thread["id"]
            && handoff["delivery"]["nativeThreadId"] == *native
    };
    if handoffs
        .iter()
        .filter(told)
        .any(|handoff| handoff["delivery"]["status"] == "pending")
    {
        return Ok(Some(LostHistory::Uncertain));
    }
    if driver != "codex" {
        return Ok(None);
    }
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let delivered = |attempt: &Value| {
        turns
            .iter()
            .any(|turn| turn["runAttemptId"] == *attempt && turn["promptDropped"] != json!(true))
    };
    let Some(previous) = runs
        .iter()
        .filter(|source| {
            source["providerThreadId"] == provider_thread["id"]
                && int(source, "ordinal") < int(run, "ordinal")
                && set(source, "activeAttemptId")
                && delivered(&source["activeAttemptId"])
        })
        .max_by_key(|source| int(source, "ordinal"))
    else {
        return Ok(None);
    };
    if !matches!(
        text(previous, "status"),
        "failed" | "interrupted" | "cancelled"
    ) {
        return Ok(None);
    }
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let Some(attempt) = attempts
        .iter()
        .find(|attempt| attempt["id"] == previous["activeAttemptId"])
    else {
        return Ok(None);
    };
    // A session started since then does not hold that run's input.
    let replaced = if set(attempt, "nativeThreadId") {
        attempt["nativeThreadId"] != *native
    } else {
        handoffs.iter().filter(told).any(|handoff| {
            handoff["strategy"] == "full_thread_summary"
                && int(&handoff["coveredRunOrdinals"], "to") >= int(previous, "ordinal")
        })
    };
    if replaced {
        return Ok(None);
    }
    let rejected = state
        .rows(thread_id, Table::TurnItems)?
        .iter()
        .filter(|item| {
            text(item, "type") == "error"
                && item["runId"] == previous["id"]
                && item["nodeId"] == previous["rootNodeId"]
        })
        .any(|item| rejects_history(&item["failure"]));
    Ok(rejected.then_some(LostHistory::Rejected))
}

/// Failures Codex repeats for as long as the thread keeps its history.
fn rejects_history(failure: &Value) -> bool {
    let code = text(failure, "code");
    let message = text(failure, "message");
    code == "invalid_encrypted_content"
        || managed_code(message).as_deref() == Some("invalid_encrypted_content")
        || (code == "badRequest" && message.contains("The audio input is too long"))
        || message.contains(".audio_url': string too long")
}

const MANAGED_CODES: [&str; 14] = [
    "invalid_encrypted_content",
    "subscription_sharing_v2_user_not_eligible",
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
    "subscription_sharing_usage_unavailable",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_v2_client_not_enabled",
    "subscription_sharing_v2_route_not_supported",
    "subscription_sharing_v2_invalid_user",
    "subscription_sharing_v2_user_unavailable",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "subscription_sharing_user_unavailable",
];

/// `classifyCodexManagedError`'s code for a message that wraps a service error.
fn managed_code(message: &str) -> Option<String> {
    fn unwrap(value: &Value) -> Value {
        let parsed = match value {
            Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| value.clone()),
            other => other.clone(),
        };
        parsed.get("error").cloned().unwrap_or(parsed)
    }
    fn managed(value: &Value) -> Option<String> {
        let error = unwrap(value);
        let code = error.get("code").unwrap_or(&error).as_str()?;
        (MANAGED_CODES.contains(&code) || code == "chatpass_v2_scope_not_authorized")
            .then(|| code.to_string())
    }
    let error = unwrap(&json!(message));
    let mut inner: Vec<Value> = Vec::new();
    match &error {
        Value::String(_) => inner.push(error.clone()),
        Value::Object(_) => inner.extend(
            ["message", "additionalDetails"]
                .iter()
                .filter_map(|key| error.get(*key).filter(|v| v.is_string()).cloned()),
        ),
        _ => {}
    }
    managed(&error).or_else(|| inner.iter().find_map(managed))
}

/// The stored provider thread set aside, so that a retry does not resume it.
/// Nothing when an earlier start already did.
pub fn abandon(env: &mut Env<'_>, driver: &str, provider_thread: &Value) -> Option<PendingEvent> {
    if text(provider_thread, "status") == "error" {
        return None;
    }
    let now = env.now_iso();
    let mut payload = provider_thread.clone();
    payload["status"] = json!("error");
    payload["updatedAt"] = json!(now);
    let thread_id = text(provider_thread, "appThreadId").to_string();
    let mut event = env.event("provider-thread.updated", &thread_id, payload);
    event.driver = Some(driver.to_string());
    event.provider_instance_id =
        opt_text(provider_thread, "providerInstanceId").map(str::to_string);
    Some(event)
}

/// What the fresh session is told, and the item that shows it.
pub struct Recovery {
    pub events: Vec<PendingEvent>,
    /// Stored with the running write; its position is the run's first.
    pub turn_item: Value,
}

/// Nothing when there is no earlier conversation to carry over.
pub fn recovery(
    state: &dyn State,
    env: &mut Env<'_>,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<Recovery>, StateError> {
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = runs.iter().find(|run| text(run, "id") == run_id) else {
        return Ok(None);
    };
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let Some(provider_thread) = provider_threads
        .iter()
        .find(|candidate| candidate["id"] == run["providerThreadId"])
    else {
        return Ok(None);
    };
    let turn_items = state.rows(thread_id, Table::TurnItems)?;
    let boundary = context_boundary_ordinal(&runs, &turn_items);
    let from = boundary.max(1);
    let included: Vec<&Value> = runs
        .iter()
        .filter(|source| {
            int(source, "ordinal") >= boundary
                && int(source, "ordinal") < int(run, "ordinal")
                && text(source, "status") != "rolled_back"
        })
        .collect();
    let to = included
        .iter()
        .map(|source| int(source, "ordinal"))
        .fold(from, i64::max);
    let mut run_ids: Vec<Option<&str>> = included
        .iter()
        .map(|source| Some(text(source, "id")))
        .collect();
    let mut items = if boundary == 0 {
        run_ids.push(None);
        fork_history::inherited(state, &thread, HistoryMode::Bounded)?
    } else {
        Vec::new()
    };
    items.extend(
        state
            .handoff_items(thread_id, Some(&run_ids), HistoryMode::Switch)?
            .into_iter()
            .filter(|item| !matches!(item, HistoryItem::Skipped { .. })),
    );
    // Rolling back every earlier run leaves nothing to carry over.
    if items.is_empty() {
        return Ok(None);
    }
    let instance = text(run, "providerInstanceId").to_string();
    let stored_instance = text(provider_thread, "providerInstanceId").to_string();
    let transfer_id = ids::join_id(
        "context-transfer",
        &[
            "type",
            "provider_resume_fallback",
            "source-thread",
            thread_id,
            "target-thread",
            thread_id,
            &env.ids.uuid_v4(),
        ],
    );
    let now = env.now_iso();
    let prepared = handoff::provider_handoff(ProviderHandoff {
        id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, &stored_instance, &instance),
        thread_id,
        source_thread_id: None,
        target_run_id: run_id,
        transfer_id: json!(transfer_id),
        from_provider_thread_ids: vec![provider_thread["id"].clone()],
        to_provider_thread_id: text(provider_thread, "id"),
        covered: (from, to),
        runs: &runs,
        strategy: "full_thread_summary",
        items: &items,
        created_at: &now,
        token_cap: env
            .settings
            .handoff_token_cap
            .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
    });
    let previous = runs.iter().rfind(|candidate| {
        candidate["providerThreadId"] == provider_thread["id"]
            && int(candidate, "ordinal") < int(run, "ordinal")
            && set(candidate, "startedAt")
    });
    let turn_item = json!({
        // Stable per run, so a retried start reuses its position.
        "id": ids::run_signal_turn_item(run_id, "resume-fallback-handoff"),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": run["rootNodeId"],
        "providerThreadId": provider_thread["id"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": int(run, "ordinal") * 1_000_000,
        "status": "completed",
        "title": "Recovered context",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "handoff",
        "contextHandoffId": prepared["id"],
        "fromProviderThreadIds": prepared["fromProviderThreadIds"],
        "toProviderThreadId": prepared["toProviderThreadId"],
        "fromProviderInstanceIds": [stored_instance],
        "toProviderInstanceId": instance,
        "fromModelSelections": previous.map_or_else(
            || json!([]),
            |previous| json!([previous["modelSelection"]]),
        ),
        "toModel": run["modelSelection"]["model"],
        "strategy": prepared["strategy"],
        "summary": prepared["summaryText"],
    });
    let transfer = json!({
        "id": transfer_id,
        "type": "provider_handoff",
        "sourceThreadId": thread_id,
        "targetThreadId": thread_id,
        "sourcePoint": { "threadId": thread_id },
        "basePoint": null,
        "sourceProviderInstanceId": stored_instance,
        "targetProviderInstanceId": instance,
        "targetRunId": run_id,
        "status": "resolved_portable",
        "resolution": { "strategy": "portable_context", "contextHandoffId": prepared["id"] },
        "createdBy": "system",
        "error": null,
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": null,
    });
    let mut events = vec![
        env.event("context-handoff.updated", thread_id, prepared),
        env.event("context-transfer.updated", thread_id, transfer),
    ];
    for event in &mut events {
        event.run_id = Some(run_id.to_string());
        event.provider_instance_id = Some(instance.clone());
    }
    Ok(Some(Recovery { events, turn_item }))
}

/// Why a run that never started is ended.
pub struct StartFailure<'a> {
    pub signal: &'a str,
    pub title: &'a str,
    /// Node's failure class.
    pub class: &'a str,
    pub message: &'a str,
}

/// `writeBeforeStart` for a start given up on: a run still starting fails,
/// with why.
pub fn start_failure(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    failure: &StartFailure<'_>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let nothing = Plan::default();
    let Some(run) = by_id(&runs, run_id).filter(|run| text(run, "status") == "starting") else {
        return Ok(nothing);
    };
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let (Some(node), Some(attempt)) = (
        by_id(&nodes, text(run, "rootNodeId")),
        by_id(&attempts, text(run, "activeAttemptId")),
    ) else {
        return Ok(nothing);
    };
    let ordinal = state
        .rows(thread_id, Table::TurnItems)?
        .iter()
        .filter(|item| item["runId"] == run["id"])
        .map(|item| int(item, "ordinal"))
        .max()
        .unwrap_or(0)
        .max(0)
        + 1;
    let now = env.now_iso();
    let ended = |mut row: Value| {
        row["status"] = json!("failed");
        row["completedAt"] = json!(now);
        row
    };
    let meta = Meta {
        run_id: Some(run_id),
        node_id: opt_text(node, "id"),
        provider_instance_id: opt_text(run, "providerInstanceId"),
        driver: None,
    };
    let mut emit = Emitter::new("");
    let item = json!({
        "id": ids::run_signal_turn_item(run_id, failure.signal),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node["id"],
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "failed",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "error",
        "title": failure.title,
        "failure": {
            "class": failure.class,
            "message": failure.message,
            "code": null,
            "retryable": null,
        },
    });
    for (kind, payload) in [
        ("turn-item.updated", item),
        ("run.updated", ended(run.clone())),
        ("run-attempt.updated", ended(attempt.clone())),
        ("node.updated", ended(node.clone())),
    ] {
        emit.event(env, kind, thread_id, meta.clone(), payload);
    }
    Ok(emit.finish())
}
