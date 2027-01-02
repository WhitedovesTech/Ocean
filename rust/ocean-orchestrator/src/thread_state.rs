//! Thread state commands: read markers, organisation, settling, snoozing,
//! pinning, archive and modes.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Emitter, Env, PendingEffect, PendingEvent, Refusal, State, delegated, delegated_stop, messages,
    progress, queue, rejected, requests, rules::*, settlement, state::Table, time,
};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const HALF_LIFE_MS: f64 = (14 * DAY_MS) as f64;
const OPEN_DEDUPE_MS: i64 = 10 * 60 * 1_000;
const PICK_WINDOW_MS: i64 = 21 * DAY_MS;
const PICK_LIMIT: usize = 3;
const PICK_MAX_CHARS: usize = 32;

/// The clock and settings a plan reads.
struct Ctx {
    now_iso: String,
    now_ms: i64,
    thread_groups_enabled: bool,
}

use crate::workspace::{self, SessionChange};
fn reject(_command_id: &str, _command_type: &str, message: impl Into<String>) -> Refusal {
    rejected(message)
}

#[derive(Default)]
struct EventMeta {
    provider_instance_id: Option<String>,
    run_id: Option<String>,
    node_id: Option<String>,
    driver: Option<String>,
}

/// The id is allocated once the plan is complete, in emission order.
fn make_event(
    _command_id: &str,
    _index: usize,
    thread_id: &str,
    event_type: &str,
    occurred_at: &str,
    meta: EventMeta,
    payload: Value,
) -> PendingEvent {
    PendingEvent {
        event_id: String::new(),
        thread_id: thread_id.to_string(),
        event_type: event_type.to_string(),
        occurred_at: occurred_at.to_string(),
        payload,
        run_id: meta.run_id,
        node_id: meta.node_id,
        driver: meta.driver,
        provider_instance_id: meta.provider_instance_id,
        raw_event_id: None,
        cleanup: None,
    }
}

fn load_thread_any(
    state: &dyn State,
    _command_id: &str,
    _command_type: &str,
    thread_id: &str,
) -> Result<Option<Value>, Refusal> {
    Ok(state.thread(thread_id)?)
}

fn load_live_thread(
    state: &dyn State,
    command_id: &str,
    command_type: &str,
    thread_id: &str,
) -> Result<Value, Refusal> {
    let Some(thread) = load_thread_any(state, command_id, command_type, thread_id)? else {
        return Err(rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        )));
    };
    if thread.get("deletedAt").is_some_and(|v| !v.is_null()) {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    Ok(thread)
}

/// Commands this module decides.
pub(crate) fn handles(command_type: &str) -> bool {
    matches!(
        command_type,
        "thread.visit"
            | "thread.mark-unread"
            | "thread.metadata.update"
            | "thread.pin"
            | "thread.unpin"
            | "thread.pin.reorder"
            | "thread.active.reorder"
            | "thread.tag.set"
            | "thread.group.set"
            | "thread.tool-overrides.set"
            | "thread.settle"
            | "thread.auto-settle"
            | "thread.unsettle"
            | "thread.snooze"
            | "thread.unsnooze"
            | "thread.auto-settle.set"
            | "thread.archive"
            | "thread.unarchive"
            | "thread.runtime-mode.set"
            | "thread.interaction-mode.set"
    )
}

pub(crate) fn decide(
    state: &dyn State,
    payload: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let command_id = emit.command_id().to_string();
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ctx = Ctx {
        now_iso: env.now_iso(),
        now_ms: env.now_ms,
        thread_groups_enabled: env.settings.thread_groups_enabled,
    };
    // An automatic settlement is a settle whose sweep is checked again here.
    let command_type = if command_type == "thread.auto-settle" {
        settlement::check_auto_settle(state, payload, env)?;
        "thread.settle"
    } else {
        command_type
    };
    let change = session_change(state, payload, command_type, thread_id)?;
    let follow_up = match command_type {
        "thread.metadata.update" => handoff_follow_up(state, payload, thread_id)?,
        _ => None,
    };
    let mut events = Vec::new();
    let mut effects = Vec::new();
    match command_type {
        "thread.visit" => {
            plan_thread_visit(state, payload, &command_id, thread_id, &ctx, &mut events)?
        }
        "thread.archive" | "thread.unarchive" => plan_thread_archive_pair(
            state,
            &command_id,
            command_type,
            thread_id,
            &ctx,
            &mut events,
            &mut effects,
        )?,
        _ => plan_thread_mutation(
            state,
            payload,
            &command_id,
            command_type,
            thread_id,
            &ctx,
            &mut events,
            &mut effects,
        )?,
    }
    if command_type == "thread.settle" {
        end_waiting(state, thread_id, env, emit)?;
    }
    // Refusals of the command itself come first; these read what it would end.
    let ending = match change {
        Some((change, turn_blocks)) => {
            workspace::sessions_to_end(state, env, thread_id, change, turn_blocks)?
        }
        None => Vec::new(),
    };
    // The thread as this command leaves it, which the follow-up is sent to.
    let moved = follow_up.is_some().then(|| {
        events
            .iter()
            .rfind(|event| event.event_type == "thread.metadata-updated")
            .map(|event| event.payload.clone())
    });
    // An archived thread's results are dropped before its sessions are let go.
    let mut archiving: Option<String> = None;
    for mut event in events {
        if matches!(
            event.event_type.as_str(),
            "thread.archived" | "provider-session.detached"
        ) && let Some(thread_id) = archiving.take()
        {
            dispose_archived(state, &thread_id, env, emit)?;
        }
        if event.event_type == "thread.archived" {
            archiving = Some(event.thread_id.clone());
        }
        event.event_id = format!("event:{}", env.ids.uuid_v7());
        emit.push(event);
    }
    if let Some(thread_id) = archiving {
        dispose_archived(state, &thread_id, env, emit)?;
    }
    for effect in effects {
        emit.push_effect(effect);
    }
    if let Some((change, _)) = change {
        workspace::end_sessions(env, emit, thread_id, change, &ending);
    }
    if let Some(message) = follow_up {
        let thread = match moved.flatten() {
            Some(thread) => Some(thread),
            None => state.thread(thread_id)?,
        };
        let thread = thread.ok_or_else(|| rejected("The thread is gone."))?;
        messages::dispatch_to(state, &message, thread, env, emit)?;
        delegated::record_followup(state, &message, None, env, emit)?;
    }
    Ok(())
}

/// The message a worktree handoff queues in the same command: leaving the old
/// folder ends the session, which can settle the calling run at once.
fn handoff_follow_up(
    state: &dyn State,
    payload: &Value,
    thread_id: &str,
) -> Result<Option<Value>, Refusal> {
    let Some(continuation) = payload.get("continuation").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let mut message = json!({
        "type": "message.dispatch",
        "commandId": payload["commandId"],
        "threadId": thread_id,
        "messageId": continuation["messageId"],
        "attachments": [],
        "dispatchMode": { "type": "queue_after_active" },
        "createdBy": "agent",
    });
    if let Some(written) = continuation.get("text") {
        message["text"] = written.clone();
        message["creationSource"] = json!("mcp");
        return Ok(Some(message));
    }
    let resumed = text(continuation, "resumeRunId");
    let runs = state.rows(thread_id, Table::Runs)?;
    let active = runs.iter().find(|run| {
        matches!(
            text(run, "status"),
            "preparing" | "starting" | "running" | "waiting"
        )
    });
    // A late move would detach the replacement run's session.
    if active.is_some_and(|run| text(run, "id") != resumed) {
        return Err(rejected(
            "Another run took over the thread during the worktree handoff.",
        ));
    }
    let Some(run) = active else {
        return Ok(None);
    };
    if text(run, "status") != "running"
        || run["providerThreadId"].is_null()
        || stop_reached_run(state, thread_id, resumed)?
    {
        return Ok(None);
    }
    message["text"] = json!(
        "Handoff succeeded. You're in the new worktree. If work remains, continue here. Otherwise, confirm the move and stop."
    );
    message["creationSource"] = json!("server");
    message["senderThreadId"] = json!(thread_id);
    message["notification"] = json!({
        "source": { "kind": "system" },
        "outcome": "updated",
        "summary": "Resumed thread",
        "sourceRunId": resumed,
    });
    message["modelSelection"] = run["modelSelection"].clone();
    if !run["outputSchema"].is_null() {
        message["outputSchema"] = run["outputSchema"].clone();
    }
    Ok(Some(message))
}

/// The queued runs of messages Ocean sent itself; a settlement drops them.
fn automatic_queued<'a>(runs: &'a [Value], messages: &[Value]) -> Vec<&'a Value> {
    runs.iter()
        .filter(|run| {
            text(run, "status") == "queued"
                && by_id(messages, text(run, "userMessageId")).is_some_and(|message| {
                    text(message, "role") == "user"
                        && (text(message, "createdBy") != "user"
                            || set(message, "scheduledTaskId")
                            || set(message, "notification")
                            || set(message, "delegatedCompletion"))
                })
        })
        .collect()
}

/// `disposeAllDelegatedCompletionCohorts`: an archived thread is told of no
/// delegated result.
fn dispose_archived(
    state: &dyn State,
    thread_id: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let mut parents: Vec<String> = runs
        .iter()
        .filter(|run| set(run, "delegatedCompletion"))
        .map(|run| text(run, "id").to_string())
        .collect();
    for task in state.rows(thread_id, Table::Subagents)? {
        let run_id = text(&task, "runId");
        if text(&task, "origin") == "app_owned"
            && !run_id.is_empty()
            && !parents.iter().any(|parent| parent == run_id)
        {
            parents.push(run_id.to_string());
        }
    }
    let how = delegated_stop::Disposal {
        disposition: "disposed",
        cancel_queued: false,
        interrupted_wake: None,
    };
    for parent in parents {
        delegated_stop::dispose_cohort(state, thread_id, &parent, &how, env, emit)?;
    }
    Ok(())
}

/// What a settlement ends first: the questions the next message would answer,
/// and the messages Ocean queued itself.
fn end_waiting(
    state: &dyn State,
    thread_id: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let command_id = emit.command_id().to_string();
    for request in state.rows(thread_id, Table::RuntimeRequests)? {
        if text(&request, "status") != "pending" {
            continue;
        }
        let cancel = json!({
            "type": "runtime-request.respond",
            "commandId": command_id,
            "threadId": thread_id,
            "requestId": request["id"],
            "decision": "cancel",
        });
        requests::respond(state, &cancel, env, emit)?;
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    for run in automatic_queued(&runs, &messages) {
        // Its whole cohort goes, so a sibling's late result cannot unsettle the thread.
        let parent = by_id(&messages, text(run, "userMessageId"))
            .and_then(|message| message["delegatedCompletion"]["parentRunId"].as_str());
        if let Some(parent) = parent {
            let how = delegated_stop::Disposal {
                disposition: "disposed",
                cancel_queued: false,
                interrupted_wake: None,
            };
            delegated_stop::dispose_cohort(state, thread_id, parent, &how, env, emit)?;
        }
        queue::cancel_run(state, thread_id, run, env, emit)?;
    }
    Ok(())
}

/// Whether the command changes what a running session was opened with, and what
/// a running turn refuses it for.
fn session_change(
    state: &dyn State,
    payload: &Value,
    command_type: &str,
    thread_id: &str,
) -> Result<Option<(SessionChange, Option<&'static str>)>, Refusal> {
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    Ok(match command_type {
        "thread.metadata.update" => payload
            .get("worktreePath")
            .filter(|path| thread.get("worktreePath").unwrap_or(&Value::Null) != *path)
            .map(|_| {
                // Only a workspace handoff ends its own caller's turn on purpose.
                let handoff = payload.get("expectedWorktreePath").is_some()
                    || payload.get("continuation").is_some();
                (
                    SessionChange::Workspace,
                    (!handoff).then_some("switch worktrees"),
                )
            }),
        "thread.runtime-mode.set" => {
            Some((SessionChange::RuntimeMode, Some("change the runtime mode")))
        }
        "thread.tool-overrides.set"
            if !tool_overrides_equal(payload.get("toolOverrides"), thread.get("toolOverrides")) =>
        {
            Some((SessionChange::Tools, None))
        }
        _ => None,
    })
}

/// `sameThreadGroup`: id, name and the icon as it shows.
fn same_group(a: &Value, b: &Value) -> bool {
    let icon = |group: &Value| {
        let icon = &group["icon"];
        match icon["kind"].as_str() {
            None => Value::Null,
            Some("emoji") => json!(["emoji", icon["emoji"]]),
            Some(kind) => {
                let shown = if kind == "lucide" { "name" } else { "text" };
                json!([kind, icon[shown], icon["color"]])
            }
        }
    };
    a["id"] == b["id"] && a["name"] == b["name"] && icon(a) == icon(b)
}

fn plan_thread_visit(
    state: &dyn State,
    payload: &Value,
    command_id: &str,
    thread_id: &str,
    ctx: &Ctx,
    events: &mut Vec<PendingEvent>,
) -> Result<(), Refusal> {
    let thread = load_live_thread(state, command_id, "thread.visit", thread_id)?;
    let visited_raw = payload
        .get("visitedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| reject(command_id, "thread.visit", "Missing visitedAt."))?;
    let Some(visited_ms) = time::parse_iso_utc_ms(visited_raw) else {
        return Err(reject(
            command_id,
            "thread.visit",
            format!("Thread {thread_id} visit time {visited_raw} is not a valid timestamp."),
        ));
    };
    let current_visited_str = thread.get("lastVisitedAt").and_then(Value::as_str);
    let current_visited_ms = current_visited_str.and_then(time::parse_iso_utc_ms);
    let moves_forward = current_visited_ms.is_none_or(|prev| visited_ms > prev);
    let opened = payload
        .get("opened")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let opens = if opened {
        let query = payload.get("searchQuery").and_then(Value::as_str);
        Some(record_thread_open(thread.get("opens"), ctx.now_ms, query))
    } else {
        None
    };
    if !moves_forward && opens.is_none() {
        return Ok(());
    }
    let next_last_visited = if moves_forward {
        json!(visited_raw)
    } else {
        thread.get("lastVisitedAt").cloned().unwrap_or(Value::Null)
    };
    let mut ev_payload = Map::new();
    ev_payload.insert("lastVisitedAt".to_string(), next_last_visited);
    if let Some(stats) = opens {
        ev_payload.insert("opens".to_string(), stats);
    }
    let provider_instance = thread
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    events.push(make_event(
        command_id,
        events.len(),
        thread_id,
        "thread.visit-recorded",
        &ctx.now_iso,
        EventMeta {
            provider_instance_id: provider_instance,
            ..EventMeta::default()
        },
        Value::Object(ev_payload),
    ));
    Ok(())
}

fn plan_thread_archive_pair(
    state: &dyn State,
    command_id: &str,
    command_type: &str,
    thread_id: &str,
    ctx: &Ctx,
    events: &mut Vec<PendingEvent>,
    effects: &mut Vec<PendingEffect>,
) -> Result<(), Refusal> {
    let parent = load_live_thread(state, command_id, command_type, thread_id)?;
    let parent_archived_ms = parent
        .get("archivedAt")
        .and_then(Value::as_str)
        .and_then(time::parse_iso_utc_ms);
    plan_single_thread_mutation(
        state,
        &json!({ "type": command_type, "commandId": command_id, "threadId": thread_id }),
        command_id,
        command_type,
        thread_id,
        false,
        ctx,
        events,
        effects,
    )?;

    let side_chats = state.side_chats(thread_id)?;
    for side_id in side_chats {
        let Some(side_thread) = load_thread_any(state, command_id, command_type, &side_id)? else {
            continue;
        };
        let side_archived_ms = side_thread
            .get("archivedAt")
            .and_then(Value::as_str)
            .and_then(time::parse_iso_utc_ms);
        let follows = if command_type == "thread.archive" {
            side_archived_ms.is_none()
        } else {
            side_archived_ms.is_some()
                && parent_archived_ms.is_some()
                && side_archived_ms >= parent_archived_ms
        };
        if !follows {
            continue;
        }
        let side_cmd_id = format!("{command_id}:side-chat:{side_id}");
        plan_single_thread_mutation(
            state,
            &json!({ "type": command_type, "commandId": side_cmd_id, "threadId": side_id }),
            &side_cmd_id,
            command_type,
            &side_id,
            true,
            ctx,
            events,
            effects,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn plan_thread_mutation(
    state: &dyn State,
    payload: &Value,
    command_id: &str,
    command_type: &str,
    thread_id: &str,
    ctx: &Ctx,
    events: &mut Vec<PendingEvent>,
    effects: &mut Vec<PendingEffect>,
) -> Result<(), Refusal> {
    plan_single_thread_mutation(
        state,
        payload,
        command_id,
        command_type,
        thread_id,
        false,
        ctx,
        events,
        effects,
    )
}

/// Recovery is configured only for the limit the thread is stopped on.
fn check_limit_recovery(
    state: &dyn State,
    thread: &Value,
    thread_id: &str,
    recovery: &Value,
    now_ms: i64,
) -> Result<(), Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let items = state.rows(thread_id, Table::TurnItems)?;
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    let reset = recovery["resetAt"]
        .as_str()
        .and_then(crate::time::parse_iso_utc_ms);
    if recovery["snooze"] == true && reset.is_some_and(|reset| reset <= now_ms) {
        return Err(rejected(
            "The reset time has passed. Retry the thread manually.",
        ));
    }
    if thread["settledOverride"] == "settled" {
        return Err(rejected(
            "The thread is settled. Un-settle it to resume at the reset.",
        ));
    }
    let run = usage_limit_blocked_run(&runs, &items);
    let current = run.and_then(|run| usage_limit_reset_at(run, &runs, &items));
    let changed = reset.is_none()
        || thread.get("archivedAt").is_some_and(|at| !at.is_null())
        || run.map(|run| &run["id"]) != Some(&recovery["runId"])
        || current.as_deref() != recovery["resetAt"].as_str()
        || requests
            .iter()
            .any(|request| request["status"] == "pending");
    if changed {
        return Err(rejected(
            "The provider limit changed before recovery could be configured.",
        ));
    }
    Ok(())
}

/// The thread's recovery choice and the snooze that goes with it.
fn apply_limit_recovery(
    thread: &Value,
    update: &Value,
    obj: &mut Map<String, Value>,
    command_id: &str,
    now: &Value,
    now_ms: i64,
) {
    let held = &thread["limitRecovery"];
    let same = held["runId"] == update["runId"] && held["resetAt"] == update["resetAt"];
    let recovery = update.as_object().map(|update| {
        let mut recovery = update.clone();
        for field in ["autoResume", "snooze"] {
            let value = update
                .get(field)
                .filter(|value| !value.is_null())
                .or_else(|| held.get(field).filter(|value| same && !value.is_null()))
                .cloned()
                .unwrap_or_else(|| json!(false));
            recovery.insert(field.to_string(), value);
        }
        recovery.insert("requestId".to_string(), json!(command_id));
        Value::Object(recovery)
    });
    let time = |value: &Value| value.as_str().and_then(crate::time::parse_iso_utc_ms);
    let snoozes = recovery.as_ref().is_some_and(|recovery| {
        recovery["snooze"] == true && time(&recovery["resetAt"]).is_some_and(|at| at > now_ms)
    });
    if snoozes {
        let until = recovery.as_ref().map(|r| r["resetAt"].clone());
        obj.insert("snoozedUntil".to_string(), until.unwrap_or_default());
        // Updates acknowledge the same stopped run, so they raise no new wake.
        obj.insert("snoozedAt".to_string(), now.clone());
    } else if held["snooze"] == true
        && time(&thread["snoozedUntil"]).is_some_and(|until| time(&held["resetAt"]) == Some(until))
    {
        obj.insert("snoozedUntil".to_string(), Value::Null);
        obj.insert("snoozedAt".to_string(), Value::Null);
        obj.insert("lastSnoozeWakeAt".to_string(), now.clone());
    }
    obj.insert("limitRecovery".to_string(), recovery.unwrap_or_default());
}

#[allow(clippy::too_many_arguments)]
fn plan_single_thread_mutation(
    state: &dyn State,
    payload: &Value,
    command_id: &str,
    command_type: &str,
    thread_id: &str,
    is_side_chat_cascade: bool,
    ctx: &Ctx,
    events: &mut Vec<PendingEvent>,
    effects: &mut Vec<PendingEffect>,
) -> Result<(), Refusal> {
    let thread = load_live_thread(state, command_id, command_type, thread_id)?;
    let is_archived = thread.get("archivedAt").is_some_and(|v| !v.is_null());

    // Refuse unsupported sub-options clearly rather than silently dropping fields.
    if command_type == "thread.metadata.update"
        && let Some(recovery) = payload.get("limitRecovery").filter(|v| !v.is_null())
    {
        check_limit_recovery(state, &thread, thread_id, recovery, ctx.now_ms)?;
    }
    if command_type == "thread.metadata.update"
        && let Some(expected_wt) = payload.get("expectedWorktreePath")
        && thread.get("worktreePath").unwrap_or(&Value::Null) != expected_wt
    {
        return Err(reject(
            command_id,
            command_type,
            format!(
                "Thread {thread_id} worktree changed before the metadata update could be applied."
            ),
        ));
    }
    if command_type == "thread.metadata.update"
        && let Some(expected_branch) = payload.get("expectedBranch")
        && thread.get("branch").unwrap_or(&Value::Null) != expected_branch
    {
        return Err(reject(
            command_id,
            command_type,
            format!(
                "Thread {thread_id} branch changed before the metadata update could be applied."
            ),
        ));
    }
    if command_type == "thread.metadata.update"
        && payload.get("expectedEmpty").and_then(Value::as_bool) == Some(true)
    {
        let run_count = state.rows(thread_id, Table::Runs)?.len();
        let msg_count = state.rows(thread_id, Table::Messages)?.len();
        if run_count > 0 || msg_count > 0 {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} is no longer empty."),
            ));
        }
    }

    if command_type == "thread.archive" && is_archived {
        return Err(reject(
            command_id,
            command_type,
            format!("Thread {thread_id} is already archived."),
        ));
    }
    if command_type == "thread.unarchive" && !is_archived {
        return Err(reject(
            command_id,
            command_type,
            format!("Thread {thread_id} is not archived."),
        ));
    }
    if matches!(
        command_type,
        "thread.settle"
            | "thread.unsettle"
            | "thread.snooze"
            | "thread.unsnooze"
            | "thread.auto-settle.set"
            | "thread.pin"
            | "thread.unpin"
            | "thread.pin.reorder"
            | "thread.active.reorder"
    ) && is_archived
    {
        return Err(reject(
            command_id,
            command_type,
            format!("Thread {thread_id} is archived."),
        ));
    }
    if command_type == "thread.pin.reorder" && thread.get("pinnedAt").is_none_or(Value::is_null) {
        return Err(reject(
            command_id,
            command_type,
            format!("Thread {thread_id} is not pinned and cannot be reordered."),
        ));
    }
    if command_type == "thread.active.reorder"
        && (thread.get("pinnedAt").is_some_and(|v| !v.is_null())
            || thread.get("settledOverride").and_then(Value::as_str) == Some("settled"))
    {
        return Err(reject(
            command_id,
            command_type,
            format!("Thread {thread_id} is not active and cannot be reordered."),
        ));
    }

    let runs = state.rows(thread_id, Table::Runs)?;
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;

    if command_type == "thread.tool-overrides.set"
        && !tool_overrides_equal(payload.get("toolOverrides"), thread.get("toolOverrides"))
        && thread_has_unfinished_work(&runs, &requests)
    {
        return Err(reject(
            command_id,
            command_type,
            "Tools can change once the thread's current work finishes.",
        ));
    }

    let mut snoozed_until_iso: Option<String> = None;
    if command_type == "thread.snooze" {
        let raw_until = payload
            .get("snoozedUntil")
            .and_then(Value::as_str)
            .ok_or_else(|| reject(command_id, command_type, "Missing snoozedUntil."))?;
        let Some(until_ms) = time::parse_iso_utc_ms(raw_until) else {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} snooze wake time {raw_until} is not in the future."),
            ));
        };
        if until_ms <= ctx.now_ms {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} snooze wake time {raw_until} is not in the future."),
            ));
        }
        if requests.iter().any(|r| {
            r.get("status").and_then(Value::as_str) == Some("pending")
                && r.get("kind").and_then(Value::as_str) != Some("user_input")
        }) {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} has a pending approval and cannot be snoozed."),
            ));
        }
        if runs
            .iter()
            .any(|r| r.get("status").and_then(Value::as_str) == Some("queued"))
        {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} has a queued run and cannot be snoozed."),
            ));
        }
        snoozed_until_iso = Some(raw_until.to_string());
    }

    if command_type == "thread.settle" {
        if let Some(expected_run) = payload.get("expectedLatestRunId").and_then(Value::as_str) {
            let latest_id = runs
                .iter()
                .max_by_key(|r| r.get("ordinal").and_then(Value::as_i64).unwrap_or(-1))
                .and_then(|r| r.get("id").and_then(Value::as_str));
            if latest_id != Some(expected_run) {
                return Err(reject(
                    command_id,
                    command_type,
                    "The thread received another run before settlement.",
                ));
            }
        }
        let blocking_request = requests.iter().any(|r| {
            r.get("status").and_then(Value::as_str) == Some("pending")
                && (r.get("kind").and_then(Value::as_str) != Some("user_input")
                    || r.pointer("/responseCapability/type")
                        .and_then(Value::as_str)
                        != Some("message"))
        });
        let running = runs.iter().any(|r| {
            matches!(
                r.get("status").and_then(Value::as_str),
                Some("preparing" | "starting" | "running" | "waiting")
            )
        });
        let messages = state.rows(thread_id, Table::Messages)?;
        let automatic = automatic_queued(&runs, &messages);
        let queued = runs.iter().any(|run| {
            text(run, "status") == "queued" && !automatic.iter().any(|own| own["id"] == run["id"])
        });
        // Settling detaches the session, which ends the work running inside it.
        let awaited = !running
            && progress::session_work_holds(
                thread.get("activeProviderThreadId").and_then(Value::as_str),
                &runs,
                &state.rows(thread_id, Table::ProviderThreads)?,
                &state.rows(thread_id, Table::TurnItems)?,
            );
        if let Some(reason) = if blocking_request {
            Some("is waiting on an approval or question. Answer it before settling.")
        } else if running {
            Some("is still running. Stop it before settling.")
        } else if queued {
            Some("has a queued message. Send it or remove it from the queue before settling.")
        } else if awaited {
            Some(
                "is still running background agents or commands, and settling would end them. Wait for them to finish, or press Stop, then settle.",
            )
        } else {
            None
        } {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} {reason}"),
            ));
        }
    }

    if command_type == "thread.archive" {
        let subagents = state.rows(thread_id, Table::Subagents)?;
        let running_delegated = subagents.iter().any(|s| {
            s.get("origin").and_then(Value::as_str) == Some("app_owned")
                && matches!(
                    s.get("status").and_then(Value::as_str),
                    Some("pending" | "running" | "waiting")
                )
        });
        if running_delegated {
            if is_side_chat_cascade {
                return Ok(());
            }
            return Err(reject(
                command_id,
                command_type,
                format!(
                    "Thread {thread_id} has running delegated tasks. Wait for them or cancel them before archiving."
                ),
            ));
        }
    }

    let mut mark_unread_visited_at: Option<String> = None;
    if command_type == "thread.mark-unread" {
        let latest_completed_ms = runs
            .iter()
            .filter_map(|r| r.get("completedAt").and_then(Value::as_str))
            .filter_map(time::parse_iso_utc_ms)
            .max();
        let Some(completed_ms) = latest_completed_ms else {
            return Err(reject(
                command_id,
                command_type,
                format!("Thread {thread_id} has no completed run to mark unread."),
            ));
        };
        let target_ms = (completed_ms - 1).max(0);
        mark_unread_visited_at = Some(time::format_iso_utc(
            (target_ms / 1_000) as u64,
            (target_ms % 1_000) as u32,
        ));
    }

    let mut updated = thread.clone();
    let Some(obj) = updated.as_object_mut() else {
        return Err(reject(command_id, command_type, "Invalid thread object."));
    };
    let old_title = thread
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let now = json!(ctx.now_iso);

    let event_type = match command_type {
        "thread.archive" => {
            obj.insert("archivedAt".to_string(), now.clone());
            obj.insert("titleRegeneration".to_string(), Value::Null);
            obj.insert("guestShare".to_string(), Value::Null);
            clear_pull_request_watches(obj);
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.archived"
        }
        "thread.unarchive" => {
            obj.insert("archivedAt".to_string(), Value::Null);
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.unarchived"
        }
        "thread.settle" => {
            let was_pinned = thread.get("pinnedAt").is_some_and(|v| !v.is_null());
            let already_settled = thread.get("settledOverride").and_then(Value::as_str)
                == Some("settled")
                && thread.get("settledAt").is_some_and(|v| !v.is_null())
                && !was_pinned;
            let had_snooze = thread.get("snoozedUntil").is_some_and(|v| !v.is_null())
                || thread.get("snoozedAt").is_some_and(|v| !v.is_null());
            obj.insert("settledOverride".to_string(), json!("settled"));
            if !already_settled {
                let settled_at = payload
                    .get("settledAt")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| now.clone());
                obj.insert("settledAt".to_string(), settled_at);
            }
            if let Some(Value::Object(lr)) = obj.get_mut("limitRecovery") {
                lr.insert("autoResume".to_string(), json!(false));
                lr.insert("snooze".to_string(), json!(false));
            }
            clear_pull_request_watches(obj);
            let keep_unsettled = thread.get("activeOrderKey").is_none_or(Value::is_null);
            if !keep_unsettled || !obj.contains_key("unsettledAt") {
                obj.insert("unsettledAt".to_string(), Value::Null);
            }
            obj.insert("pinnedAt".to_string(), Value::Null);
            obj.insert("pinOrderKey".to_string(), Value::Null);
            obj.insert("activeOrderKey".to_string(), Value::Null);
            obj.insert("activeOrderAt".to_string(), Value::Null);
            obj.insert("snoozedUntil".to_string(), Value::Null);
            obj.insert("snoozedAt".to_string(), Value::Null);
            if !already_settled || had_snooze {
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.settled"
        }
        "thread.unsettle" => {
            let already_active =
                thread.get("settledOverride").and_then(Value::as_str) == Some("active");
            obj.insert("settledOverride".to_string(), json!("active"));
            obj.insert("settledAt".to_string(), Value::Null);
            if already_active {
                if !obj.contains_key("unsettledAt") {
                    obj.insert("unsettledAt".to_string(), Value::Null);
                }
            } else {
                let next_unsettled = payload
                    .get("restoreUnsettledAt")
                    .cloned()
                    .unwrap_or_else(|| now.clone());
                obj.insert("unsettledAt".to_string(), next_unsettled);
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.unsettled"
        }
        "thread.snooze" => {
            obj.insert(
                "snoozedUntil".to_string(),
                json!(snoozed_until_iso.unwrap_or_else(|| ctx.now_iso.clone())),
            );
            if let Some(Value::Object(lr)) = obj.get_mut("limitRecovery") {
                lr.insert("snooze".to_string(), json!(false));
            } else {
                obj.insert("limitRecovery".to_string(), Value::Null);
            }
            obj.insert("snoozedAt".to_string(), now.clone());
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.snoozed"
        }
        "thread.unsnooze" => {
            let already_awake = thread.get("snoozedUntil").is_none_or(Value::is_null);
            obj.insert("snoozedUntil".to_string(), Value::Null);
            obj.insert("snoozedAt".to_string(), Value::Null);
            if !already_awake {
                obj.insert("lastSnoozeWakeAt".to_string(), now.clone());
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.unsnoozed"
        }
        "thread.auto-settle.set" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let currently_enabled = thread
                .get("autoSettleDisabledAt")
                .is_none_or(Value::is_null);
            if enabled {
                obj.insert("autoSettleDisabledAt".to_string(), Value::Null);
            } else if currently_enabled {
                obj.insert("autoSettleDisabledAt".to_string(), now.clone());
            }
            if enabled != currently_enabled {
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.auto-settle-set"
        }
        "thread.pin" => {
            let already_pinned = thread.get("pinnedAt").is_some_and(|v| !v.is_null());
            let was_settled =
                thread.get("settledOverride").and_then(Value::as_str) == Some("settled");
            let was_snoozed = thread.get("snoozedUntil").is_some_and(|v| !v.is_null());
            if !already_pinned {
                obj.insert("pinnedAt".to_string(), now.clone());
                if let Some(order_key) = payload.get("orderKey") {
                    obj.insert("pinOrderKey".to_string(), order_key.clone());
                }
            }
            if was_settled {
                obj.insert("settledOverride".to_string(), json!("active"));
                obj.insert("settledAt".to_string(), Value::Null);
                obj.insert("unsettledAt".to_string(), now.clone());
            }
            obj.insert("snoozedUntil".to_string(), Value::Null);
            obj.insert("snoozedAt".to_string(), Value::Null);
            if was_snoozed {
                obj.insert("lastSnoozeWakeAt".to_string(), now.clone());
            }
            if !already_pinned || was_settled || was_snoozed {
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.pinned"
        }
        "thread.unpin" => {
            let already_unpinned = thread.get("pinnedAt").is_none_or(Value::is_null);
            obj.insert("pinnedAt".to_string(), Value::Null);
            obj.insert("pinOrderKey".to_string(), Value::Null);
            if !already_unpinned {
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.unpinned"
        }
        "thread.pin.reorder" => {
            let next_key = payload.get("orderKey").cloned().unwrap_or(Value::Null);
            let unchanged = thread.get("pinOrderKey").unwrap_or(&Value::Null) == &next_key;
            obj.insert("pinOrderKey".to_string(), next_key);
            if !unchanged {
                obj.insert("updatedAt".to_string(), now.clone());
            }
            "thread.pin-reordered"
        }
        "thread.active.reorder" => {
            let next_key = payload.get("orderKey").cloned().unwrap_or(Value::Null);
            obj.insert("activeOrderKey".to_string(), next_key);
            obj.insert("activeOrderAt".to_string(), now.clone());
            "thread.active-reordered"
        }
        "thread.tag.set" => {
            let tag = payload
                .get("tag")
                .and_then(Value::as_str)
                .ok_or_else(|| reject(command_id, command_type, "Missing tag."))?;
            let tagged = payload
                .get("tagged")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut tags: Vec<Value> = thread
                .get("tags")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if tagged {
                if !tags.iter().any(|t| t.as_str() == Some(tag)) {
                    tags.push(json!(tag));
                }
            } else {
                tags.retain(|t| t.as_str() != Some(tag));
            }
            obj.insert("tags".to_string(), Value::Array(tags));
            "thread.tags-updated"
        }
        "thread.group.set" => {
            if !ctx.thread_groups_enabled {
                return Err(reject(
                    command_id,
                    command_type,
                    "Thread groups is off on this machine. Turn it on in its Settings → Labs.",
                ));
            }
            let group = payload.get("group").cloned().unwrap_or(Value::Null);
            let current = obj.get("group").cloned().unwrap_or(Value::Null);
            // Older clients drop the icon, so membership reads only id and name.
            if let Some(expected) = payload.get("expectedGroup")
                && (expected["id"] != current["id"] || expected["name"] != current["name"])
            {
                return Err(reject(
                    command_id,
                    command_type,
                    "The thread group changed. Review its membership and try again.",
                ));
            }
            if group["icon"]["kind"] == "monogram"
                && group["icon"]["text"]
                    .as_str()
                    .is_some_and(|text| text.graphemes(true).count() > 2)
            {
                return Err(reject(
                    command_id,
                    command_type,
                    "Group monograms must contain at most two characters.",
                ));
            }
            if same_group(&group, &current) {
                return Ok(());
            }
            if !group.is_null() {
                let valid = group.as_object().is_some_and(|g| {
                    let id_character = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
                    g.get("id").and_then(Value::as_str).is_some_and(|s| {
                        !s.is_empty() && s.len() <= 64 && s.chars().all(id_character)
                    }) && g.get("name").and_then(Value::as_str).is_some_and(|s| {
                        !s.trim().is_empty() && s.len() <= 80 && !s.chars().any(char::is_control)
                    })
                });
                if !valid {
                    return Err(reject(command_id, command_type, "Invalid thread group."));
                }
            }
            obj.insert("group".to_string(), group);
            "thread.tags-updated"
        }
        "thread.tool-overrides.set" => {
            let overrides = payload.get("toolOverrides").cloned().unwrap_or(Value::Null);
            obj.insert("toolOverrides".to_string(), overrides);
            "thread.tool-overrides-updated"
        }
        "thread.mark-unread" => {
            if let Some(prev_snooze) = thread.get("snoozedUntil").and_then(Value::as_str)
                && time::parse_iso_utc_ms(prev_snooze).is_some_and(|ms| ms <= ctx.now_ms)
            {
                obj.insert("snoozedUntil".to_string(), Value::Null);
                obj.insert("snoozedAt".to_string(), Value::Null);
                obj.insert("lastSnoozeWakeAt".to_string(), json!(prev_snooze));
            }
            obj.insert(
                "lastVisitedAt".to_string(),
                json!(mark_unread_visited_at.unwrap_or_default()),
            );
            "thread.marked-unread"
        }
        "thread.metadata.update" => {
            if let Some(title) = payload.get("title") {
                obj.insert("title".to_string(), title.clone());
                obj.insert("titleRenamed".to_string(), json!(true));
            }
            if let Some(update) = payload.get("limitRecovery") {
                apply_limit_recovery(&thread, update, obj, command_id, &now, ctx.now_ms);
            }
            if let Some(branch) = payload.get("branch") {
                obj.insert("branch".to_string(), branch.clone());
            }
            if let Some(wt) = payload.get("worktreePath") {
                obj.insert("worktreePath".to_string(), wt.clone());
            }
            if payload.get("regenerateTitle").and_then(Value::as_bool) == Some(true) {
                obj.insert(
                    "titleRegeneration".to_string(),
                    json!({ "requestId": command_id, "startedAt": ctx.now_iso }),
                );
            } else if payload.get("regenerateTitle").and_then(Value::as_bool) == Some(false)
                || payload.get("title").is_some()
            {
                obj.insert("titleRegeneration".to_string(), Value::Null);
            }
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.metadata-updated"
        }
        "thread.runtime-mode.set" => {
            let mode = payload
                .get("runtimeMode")
                .cloned()
                .ok_or_else(|| reject(command_id, command_type, "Missing runtimeMode."))?;
            obj.insert("runtimeMode".to_string(), mode);
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.runtime-mode-updated"
        }
        "thread.interaction-mode.set" => {
            let mode = payload
                .get("interactionMode")
                .cloned()
                .ok_or_else(|| reject(command_id, command_type, "Missing interactionMode."))?;
            obj.insert("interactionMode".to_string(), mode);
            obj.insert("updatedAt".to_string(), now.clone());
            "thread.interaction-mode-updated"
        }
        _ => {
            return Err(reject(
                command_id,
                command_type,
                format!("Unsupported mutation '{command_type}'."),
            ));
        }
    };

    let provider_instance = updated
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let next_title = updated
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    events.push(make_event(
        command_id,
        events.len(),
        thread_id,
        event_type,
        &ctx.now_iso,
        EventMeta {
            provider_instance_id: provider_instance,
            ..EventMeta::default()
        },
        updated,
    ));

    if command_type == "thread.metadata.update" && next_title != old_title {
        effects.push(PendingEffect {
            effect_id: format!("effect:{command_id}:provider-session.apply-thread-title"),
            command_id: command_id.to_string(),
            thread_id: thread_id.to_string(),
            effect_type: "provider-session.apply-thread-title".to_string(),
            payload: json!({
                "type": "provider-session.apply-thread-title",
                "title": next_title
            }),
            available_at: None,
        });
    }
    if command_type == "thread.metadata.update"
        && payload.get("regenerateTitle").and_then(Value::as_bool) == Some(true)
    {
        effects.push(PendingEffect {
            effect_id: format!("effect:{command_id}:thread-title.generate"),
            command_id: command_id.to_string(),
            thread_id: thread_id.to_string(),
            effect_type: "thread-title.generate".to_string(),
            payload: json!({
                "type": "thread-title.generate",
                "kind": { "type": "regenerate" }
            }),
            available_at: None,
        });
    }

    if command_type == "thread.archive" {
        let mut cancelled_run_ids: HashSet<String> = HashSet::new();
        for run in &runs {
            if matches!(
                run.get("status").and_then(Value::as_str),
                Some("queued" | "preparing")
            ) {
                let mut cancelled = run.clone();
                if let Some(robj) = cancelled.as_object_mut() {
                    robj.insert("status".to_string(), json!("cancelled"));
                    robj.insert("queuePosition".to_string(), Value::Null);
                    robj.insert("completedAt".to_string(), now.clone());
                }
                let rid = run
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let inst = run
                    .get("providerInstanceId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                cancelled_run_ids.insert(rid.clone());
                events.push(make_event(
                    command_id,
                    events.len(),
                    thread_id,
                    "run.updated",
                    &ctx.now_iso,
                    EventMeta {
                        provider_instance_id: inst,
                        run_id: Some(rid),
                        ..EventMeta::default()
                    },
                    cancelled,
                ));
            }
        }
        if !cancelled_run_ids.is_empty() {
            cancel_preparation_items(state, thread_id, &runs, &ctx.now_iso, command_id, events)?;
            let attempts = state.rows(thread_id, Table::Attempts)?;
            for attempt in attempts {
                let rid = attempt.get("runId").and_then(Value::as_str).unwrap_or("");
                if cancelled_run_ids.contains(rid)
                    && matches!(
                        attempt.get("status").and_then(Value::as_str),
                        Some("pending" | "running")
                    )
                {
                    let mut cancelled = attempt.clone();
                    if let Some(aobj) = cancelled.as_object_mut() {
                        aobj.insert("status".to_string(), json!("cancelled"));
                        aobj.insert("completedAt".to_string(), now.clone());
                    }
                    let node_id = attempt
                        .get("rootNodeId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let inst = attempt
                        .get("providerInstanceId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| {
                            thread
                                .get("providerInstanceId")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                        });
                    events.push(make_event(
                        command_id,
                        events.len(),
                        thread_id,
                        "run-attempt.updated",
                        &ctx.now_iso,
                        EventMeta {
                            provider_instance_id: inst,
                            run_id: Some(rid.to_string()),
                            node_id,
                            ..EventMeta::default()
                        },
                        cancelled,
                    ));
                }
            }
        }
        if !cancelled_run_ids.is_empty() {
            for node in state.rows(thread_id, Table::Nodes)? {
                let run_id = text(&node, "runId");
                if !cancelled_run_ids.contains(run_id)
                    || !matches!(text(&node, "status"), "pending" | "running" | "waiting")
                {
                    continue;
                }
                let mut cancelled = node.clone();
                cancelled["status"] = json!("cancelled");
                cancelled["completedAt"] = now.clone();
                let provider = runs
                    .iter()
                    .find(|run| text(run, "id") == run_id)
                    .and_then(|run| opt_text(run, "providerInstanceId"));
                events.push(make_event(
                    command_id,
                    events.len(),
                    thread_id,
                    "node.updated",
                    &ctx.now_iso,
                    EventMeta {
                        provider_instance_id: provider.map(ToOwned::to_owned),
                        run_id: Some(run_id.to_string()),
                        node_id: Some(text(&node, "id").to_string()),
                        ..EventMeta::default()
                    },
                    cancelled,
                ));
            }
        }
        for req in &requests {
            if req.get("status").and_then(Value::as_str) == Some("pending") {
                let mut cancelled = req.clone();
                if let Some(robj) = cancelled.as_object_mut() {
                    robj.insert("status".to_string(), json!("cancelled"));
                    robj.insert(
                        "responseCapability".to_string(),
                        json!({ "type": "not_resumable", "reason": "The thread was archived." }),
                    );
                    robj.insert("resolvedAt".to_string(), now.clone());
                }
                let node_id = req
                    .get("nodeId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let inst = thread
                    .get("providerInstanceId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                events.push(make_event(
                    command_id,
                    events.len(),
                    thread_id,
                    "runtime-request.updated",
                    &ctx.now_iso,
                    EventMeta {
                        provider_instance_id: inst,
                        node_id,
                        ..EventMeta::default()
                    },
                    cancelled,
                ));
            }
        }
        for session in &sessions {
            let status = session.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "stopped" || status == "error" {
                continue;
            }
            let sid = session
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let driver = session
                .get("driver")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let inst = session
                .get("providerInstanceId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            events.push(make_event(
                command_id,
                events.len(),
                thread_id,
                "provider-session.detached",
                &ctx.now_iso,
                EventMeta {
                    provider_instance_id: inst,
                    driver,
                    ..EventMeta::default()
                },
                json!({
                    "providerSessionId": sid,
                    "detachedAt": ctx.now_iso,
                    "reason": "Thread archived."
                }),
            ));
            effects.push(PendingEffect {
                effect_id: format!("effect:{command_id}:provider-session.detach:{sid}"),
                command_id: command_id.to_string(),
                thread_id: thread_id.to_string(),
                effect_type: "provider-session.detach".to_string(),
                payload: json!({
                    "type": "provider-session.detach",
                    "providerSessionId": sid,
                    "detail": "Thread archived.",
                    "revokeMcpCredential": true
                }),
                available_at: None,
            });
        }
        effects.push(PendingEffect {
            effect_id: format!("effect:{command_id}:terminal.cleanup"),
            command_id: command_id.to_string(),
            thread_id: thread_id.to_string(),
            effect_type: "terminal.cleanup".to_string(),
            payload: json!({ "type": "terminal.cleanup" }),
            available_at: None,
        });
    } else if command_type == "thread.settle" {
        for session in &sessions {
            let status = session.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "stopped" || status == "error" {
                continue;
            }
            let sid = session
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let driver = session
                .get("driver")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let inst = session
                .get("providerInstanceId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            events.push(make_event(
                command_id,
                events.len(),
                thread_id,
                "provider-session.detached",
                &ctx.now_iso,
                EventMeta {
                    provider_instance_id: inst,
                    driver,
                    ..EventMeta::default()
                },
                json!({
                    "providerSessionId": sid,
                    "detachedAt": ctx.now_iso,
                    "reason": "Thread settled."
                }),
            ));
            effects.push(PendingEffect {
                effect_id: format!("effect:{command_id}:provider-session.detach:{sid}"),
                command_id: command_id.to_string(),
                thread_id: thread_id.to_string(),
                effect_type: "provider-session.detach".to_string(),
                payload: json!({
                    "type": "provider-session.detach",
                    "providerSessionId": sid,
                    "detail": "Thread settled."
                }),
                available_at: None,
            });
        }
    }

    Ok(())
}

/// A run cancelled while its workspace was being prepared ends that card too.
fn cancel_preparation_items(
    state: &dyn State,
    thread_id: &str,
    runs: &[Value],
    now: &str,
    command_id: &str,
    events: &mut Vec<PendingEvent>,
) -> Result<(), Refusal> {
    let items = state.rows(thread_id, Table::TurnItems)?;
    for run in runs.iter().filter(|run| text(run, "status") == "preparing") {
        let item = items.iter().find(|item| {
            item["runId"] == run["id"]
                && text(item, "type") == "command_execution"
                && text(item, "input") == "Preparing workspace"
                && text(item, "status") == "running"
        });
        let Some(item) = item else { continue };
        let mut cancelled = item.clone();
        cancelled["status"] = json!("cancelled");
        cancelled["title"] = json!("Workspace preparation cancelled");
        cancelled["completedAt"] = json!(now);
        cancelled["updatedAt"] = json!(now);
        events.push(make_event(
            command_id,
            events.len(),
            thread_id,
            "turn-item.updated",
            now,
            EventMeta {
                provider_instance_id: opt_text(run, "providerInstanceId").map(ToOwned::to_owned),
                run_id: Some(text(run, "id").to_string()),
                node_id: opt_text(item, "nodeId").map(ToOwned::to_owned),
                ..EventMeta::default()
            },
            cancelled,
        ));
    }
    Ok(())
}

fn clear_pull_request_watches(obj: &mut Map<String, Value>) {
    if let Some(Value::Array(links)) = obj.get_mut("pullRequests") {
        for link in links {
            // The ended watch stays, for the wakes it queued and a later watch.
            if let Some(lobj) = link.as_object_mut()
                && let Some(watch) = lobj.remove("watch")
            {
                lobj.insert("endedWatch".to_string(), watch);
            }
        }
    }
}

/// An absent switch map and an empty one are the same choice.
fn tool_overrides_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    ["mcpServers", "skills"].iter().all(|kind| {
        let switches = |overrides: Option<&Value>| {
            overrides
                .and_then(|o| o.get(*kind))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        switches(left) == switches(right)
    })
}

pub fn thread_has_unfinished_work(runs: &[Value], requests: &[Value]) -> bool {
    runs.iter().any(|run| {
        !matches!(
            run.get("status").and_then(Value::as_str),
            Some("completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
        )
    }) || requests
        .iter()
        .any(|r| r.get("status").and_then(Value::as_str) == Some("pending"))
}

fn record_thread_open(previous: Option<&Value>, at_ms: i64, query: Option<&str>) -> Value {
    let pick: String = query
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .take(PICK_MAX_CHARS)
        .collect::<String>()
        .trim()
        .to_string();
    let mut picks: Vec<Value> = previous
        .and_then(|p| p.get("picks"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|entry| {
                    entry
                        .get("at")
                        .and_then(Value::as_i64)
                        .is_some_and(|t| at_ms - t <= PICK_WINDOW_MS)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if !pick.is_empty() {
        picks.retain(|e| e.get("query").and_then(Value::as_str) != Some(pick.as_str()));
        picks.insert(0, json!({ "query": pick, "at": at_ms }));
        picks.truncate(PICK_LIMIT);
    }

    let prev_opened = previous
        .and_then(|p| p.get("openedAt"))
        .and_then(Value::as_i64);
    let prev_scored = previous
        .and_then(|p| p.get("scoredAt"))
        .and_then(Value::as_i64)
        .or(prev_opened);
    let opened_at = prev_opened.map_or(at_ms, |prev| prev.max(at_ms));
    if let (Some(prev_obj), Some(scored)) = (previous, prev_scored)
        && at_ms - scored < OPEN_DEDUPE_MS
    {
        let mut out = prev_obj.as_object().cloned().unwrap_or_default();
        out.insert("openedAt".to_string(), json!(opened_at));
        if scored != opened_at {
            out.insert("scoredAt".to_string(), json!(scored));
        } else {
            out.remove("scoredAt");
        }
        out.insert("picks".to_string(), Value::Array(picks));
        return Value::Object(out);
    }
    let score = match (
        previous
            .and_then(|p| p.get("score"))
            .and_then(Value::as_f64),
        prev_scored,
    ) {
        (Some(prev_score), Some(scored)) => {
            let age = (at_ms - scored).max(0) as f64;
            prev_score * 2f64.powf(-age / HALF_LIFE_MS) + 1.0
        }
        _ => 1.0,
    };
    let mut out = Map::new();
    out.insert("openedAt".to_string(), json!(opened_at));
    if at_ms != opened_at {
        out.insert("scoredAt".to_string(), json!(at_ms));
    }
    out.insert("score".to_string(), json!(score));
    out.insert("picks".to_string(), Value::Array(picks));
    Value::Object(out)
}
