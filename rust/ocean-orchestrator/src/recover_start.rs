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

/// A provider that cannot truncate rewinds into a fresh native session that
/// holds none of the turns kept: `nativeSessionMissesKeptTurns`. Gives whether
/// that session has yet to be prompted, so it can take the summary itself.
pub fn lacks_kept_turns(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<bool>, StateError> {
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
    let Some(native) = provider_thread["nativeThreadRef"]["nativeId"].as_str() else {
        return Ok(None);
    };
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let accepted: Vec<&Value> = attempts
        .iter()
        .filter(|attempt| {
            turns
                .iter()
                .any(|turn| turn["runAttemptId"] == attempt["id"] && turn["promptDropped"] != true)
        })
        .collect();
    let source = |attempt: &Value| runs.iter().find(|run| run["id"] == attempt["runId"]);
    let newest = accepted
        .iter()
        .filter(|attempt| attempt["providerThreadId"] == provider_thread["id"])
        .max_by_key(|attempt| {
            (
                source(attempt).map_or(0, |run| int(run, "ordinal")),
                int(attempt, "attemptOrdinal"),
            )
        });
    let Some(newest) = newest else {
        return Ok(None);
    };
    // Inherited fork history is kept even when every local run was rewound.
    let keeps_history = state
        .thread(thread_id)?
        .is_some_and(|thread| thread["forkedFrom"]["type"] == "run")
        || accepted.iter().any(|attempt| {
            source(attempt).is_some_and(|source| {
                int(source, "ordinal") < int(run, "ordinal")
                    && text(source, "status") != "rolled_back"
            })
        });
    let moved = source(newest).is_some_and(|run| text(run, "status") == "rolled_back")
        || newest["nativeThreadId"]
            .as_str()
            .is_some_and(|id| id != native);
    let handoffs = state.rows(thread_id, Table::ContextHandoffs)?;
    let told = |handoff: &&Value| handoff["delivery"]["nativeThreadId"] == native;
    let delivered = handoffs.iter().filter(told).any(|handoff| {
        handoff["toProviderThreadId"] == provider_thread["id"]
            && handoff["delivery"]["status"] != "pending"
    });
    if !(keeps_history && moved) || delivered {
        return Ok(None);
    }
    let prompted = attempts
        .iter()
        .any(|attempt| attempt["nativeThreadId"] == native)
        || handoffs.iter().any(|handoff| told(&handoff));
    Ok(Some(!prompted))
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
    pub code: Option<&'a str>,
}

/// A run ended without its provider taking the turn.
pub struct BeforeStart<'a> {
    pub signal: &'a str,
    /// The turn item's `type`, `title` and own fields.
    pub item: Value,
    pub failed: bool,
    /// Node stamps `startedAt` on a command it answers itself.
    pub started: bool,
    /// The run's instance, or the one a sign-out spoke to.
    pub instance: Option<&'a str>,
    /// The provider thread the item names, and its record to store again.
    pub provider_thread: Option<Value>,
}

fn failure_item(title: &str, class: &str, message: &str, code: Option<&str>) -> Value {
    json!({
        "type": "error",
        "title": title,
        "failure": { "class": class, "message": message, "code": code, "retryable": null },
    })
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
    let ended = BeforeStart {
        signal: failure.signal,
        item: failure_item(failure.title, failure.class, failure.message, failure.code),
        failed: true,
        started: false,
        instance: None,
        provider_thread: None,
    };
    end_before_start(state, thread_id, run_id, ended, env)
}

/// `/compact` with no conversation to compact.
pub fn empty_compaction(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    provider_thread: &Value,
    env: &mut Env<'_>,
) -> Result<Option<Plan>, Refusal> {
    let messages = state.rows(thread_id, Table::Messages)?;
    let compacts = |message: &Value| {
        text(message, "text")
            .trim()
            .eq_ignore_ascii_case("/compact")
    };
    let runs = state.rows(thread_id, Table::Runs)?;
    let asked = by_id(&runs, run_id)
        .and_then(|run| by_id(&messages, text(run, "userMessageId")))
        .is_some_and(compacts);
    let conversation = messages.iter().any(|message| {
        text(message, "role") == "user"
            && (!compacts(message)
                || message["attachments"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty()))
    });
    let thread = state.thread(thread_id)?.unwrap_or_default();
    if !asked || conversation || inherits_fork_conversation(state, thread_id, &thread)? {
        return Ok(None);
    }
    let ended = BeforeStart {
        signal: "empty-compaction",
        item: failure_item(
            "Cannot compact an empty thread",
            "validation_error",
            "Start a conversation before compacting this thread.",
            None,
        ),
        failed: true,
        started: true,
        instance: None,
        provider_thread: Some(provider_thread.clone()),
    };
    end_before_start(state, thread_id, run_id, ended, env).map(Some)
}

fn inherits_fork_conversation(
    state: &dyn State,
    thread_id: &str,
    thread: &Value,
) -> Result<bool, Refusal> {
    if thread["forkedFrom"]["type"] != "run" {
        return Ok(false);
    }
    let transfers = state.rows(thread_id, Table::ContextTransfers)?;
    let resolution = transfers
        .iter()
        .find(|transfer| transfer["type"] == "fork" && transfer["targetThreadId"] == thread_id)
        .map_or(&Value::Null, |transfer| &transfer["resolution"]);
    if resolution["strategy"] != "portable_context" {
        return Ok(true);
    }
    Ok(state
        .rows(thread_id, Table::ContextHandoffs)?
        .iter()
        .any(|handoff| {
            handoff["id"] == resolution["contextHandoffId"]
                && handoff["history"]["messages"]
                    .as_array()
                    .is_some_and(|messages| !messages.is_empty())
        }))
}

/// `writeBeforeStart`: a run still starting ends here, with one turn item.
pub fn end_before_start(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    ended: BeforeStart<'_>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&runs, run_id).filter(|run| text(run, "status") == "starting") else {
        return Ok(Plan::default());
    };
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let (Some(node), Some(attempt)) = (
        by_id(&nodes, text(run, "rootNodeId")),
        by_id(&attempts, text(run, "activeAttemptId")),
    ) else {
        return Ok(Plan::default());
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
    let status = if ended.failed { "failed" } else { "completed" };
    let settled = |mut row: Value| {
        row["status"] = json!(status);
        if ended.started {
            row["startedAt"] = json!(now);
        }
        row["completedAt"] = json!(now);
        row
    };
    let meta = Meta {
        run_id: Some(run_id),
        node_id: opt_text(node, "id"),
        provider_instance_id: ended
            .instance
            .or_else(|| opt_text(run, "providerInstanceId")),
        driver: None,
    };
    let mut emit = Emitter::new("");
    let mut item = ended.item;
    for (key, value) in [
        ("id", json!(ids::run_signal_turn_item(run_id, ended.signal))),
        ("threadId", json!(thread_id)),
        ("runId", json!(run_id)),
        ("nodeId", node["id"].clone()),
        (
            "providerThreadId",
            ended
                .provider_thread
                .as_ref()
                .map_or(&run["providerThreadId"], |thread| &thread["id"])
                .clone(),
        ),
        ("providerTurnId", Value::Null),
        ("nativeItemRef", Value::Null),
        ("parentItemId", Value::Null),
        ("ordinal", json!(ordinal)),
        ("status", json!(status)),
        ("startedAt", json!(now)),
        ("completedAt", json!(now)),
        ("updatedAt", json!(now)),
    ] {
        item[key] = value;
    }
    for (kind, payload) in [
        ("turn-item.updated", item),
        ("run.updated", settled(run.clone())),
        ("run-attempt.updated", settled(attempt.clone())),
        ("node.updated", settled(node.clone())),
    ] {
        emit.event(env, kind, thread_id, meta.clone(), payload);
    }
    if let Some(mut provider_thread) = ended.provider_thread {
        if provider_thread["status"] != "error" {
            provider_thread["status"] = json!(if provider_thread["nativeThreadRef"].is_null() {
                "not_loaded"
            } else {
                "idle"
            });
        }
        provider_thread["updatedAt"] = json!(now);
        emit.event(
            env,
            "provider-thread.updated",
            thread_id,
            meta,
            provider_thread,
        );
    }
    Ok(emit.finish())
}
