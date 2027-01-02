//! `message.dispatch`: a new message starts a run or queues behind the active one.

use serde_json::{Map, Value, json};
use std::borrow::Cow;

use crate::{
    Emitter, Env, Refusal, State,
    emit::Meta,
    handoff::{self, HistoryMode},
    idle_window, ids, limits, not_supported,
    questions::stale_question_wake,
    recovery, rejected,
    restart_note::*,
    rules::*,
    state::Table,
    steer,
    steer::{Mode, QueuedStop, Steer, View},
    switch, time, unavailable_agent,
};

mod handoff_run;
mod restart_run;
pub(crate) use restart_run::{Restart, Restarted, restart_run};
pub(crate) mod queue_switch;

const MAX_INPUT_CHARS: usize = 120_000;

/// Fields that belong to flows not ported yet.
const UNPORTED_FIELDS: &[&str] = &["guestMessageId", "outputSchema"];

/// The thread's records as the command changes them.
struct Thread {
    thread: Value,
    runs: Vec<Value>,
    messages: Vec<Value>,
    turn_items: Vec<Value>,
    provider_threads: Vec<Value>,
    provider_turns: Vec<Value>,
    provider_sessions: Vec<Value>,
    subagents: Vec<Value>,
}

impl Thread {
    fn load(state: &dyn State, thread: Value, thread_id: &str) -> Result<Self, Refusal> {
        let rows = |table| state.rows(thread_id, table);
        Ok(Self {
            thread,
            runs: hold_run_awaiting_capture(state, rows(Table::Runs)?)?,
            messages: rows(Table::Messages)?,
            turn_items: rows(Table::TurnItems)?,
            provider_threads: rows(Table::ProviderThreads)?,
            provider_turns: rows(Table::ProviderTurns)?,
            provider_sessions: rows(Table::ProviderSessions)?,
            subagents: rows(Table::Subagents)?,
        })
    }

    fn field(&self, key: &str) -> &str {
        text(&self.thread, key)
    }

    /// The thread with `changes` applied, stamped with the command's time.
    fn updated(&self, changes: &[(&str, Value)], now: &str) -> Value {
        let mut thread = self.thread.clone();
        if let Some(object) = thread.as_object_mut() {
            for (key, value) in changes {
                object.insert((*key).to_string(), value.clone());
            }
            object.insert("updatedAt".to_string(), json!(now));
        }
        thread
    }
}

/// Copies the fields a command passes through to a message or turn item.
fn copy(from: &Value, to: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get(*key) {
            to.insert((*key).to_string(), value.clone());
        }
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// The idle window still open and the thread still at rest.
fn compaction_still_due(state: &dyn State, thread: &Value, now_ms: i64) -> Result<bool, Refusal> {
    let thread_id = text(thread, "id");
    let rows = |table| state.rows(thread_id, table);
    let records = json!({
        "thread": thread,
        "runs": rows(Table::Runs)?,
        "messages": rows(Table::Messages)?,
        "providerThreads": rows(Table::ProviderThreads)?,
        "providerTurns": rows(Table::ProviderTurns)?,
        "turnItems": rows(Table::TurnItems)?,
        "runtimeRequests": rows(Table::RuntimeRequests)?,
        "contextTransfers": rows(Table::ContextTransfers)?,
    });
    if idle_window::idle_compaction_window(&records, now_ms).is_none() {
        return Ok(false);
    }
    let messages = records["messages"].as_array();
    let busy = records["runs"].as_array().into_iter().flatten().any(|run| {
        let delivery = &run["delegatedCompletion"]["delivery"];
        text(run, "status") == "queued"
            || is_active_run(run)
            || (run["delegatedCompletion"]["disposition"] == "open"
                && !delivery.is_null()
                && !messages
                    .into_iter()
                    .flatten()
                    .any(|message| message["id"] == delivery["messageId"]))
    });
    Ok(!busy)
}

/// The immediate start of a fresh session, which also minds a fork or
/// merge-back still to be applied.
fn released_by_fresh(
    state: &dyn State,
    env: &Env<'_>,
    records: &Thread,
    thread_id: &str,
    active: Option<&Value>,
    new: &NewRun<'_>,
) -> Result<Vec<Value>, Refusal> {
    let scheduled = set(new.command, "scheduledTaskId");
    // A user's fresh run supersedes a fork still to be applied; a schedule's does not.
    let forking = handoff_run::pending_fork(state, thread_id)?.is_some();
    if !handoff_run::pending_merge_backs(state, thread_id)?.is_empty() {
        return Err(rejected(
            "Send a message without /clear to apply the merged context first.",
        ));
    }
    if forking && scheduled {
        return Err(rejected(
            "A fresh session can't start while a fork or merge is still being applied.",
        ));
    }
    if forking {
        return Err(not_supported(
            "a fresh session over a fork still being applied",
        ));
    }
    let active = active.or_else(|| {
        by_id(
            &records.provider_threads,
            records.field("activeProviderThreadId"),
        )
    });
    let (released, busy) = fresh_sessions(state, env, thread_id, active)?;
    // A schedule has nobody to wait or press Stop, so a busy one stays.
    if busy.is_some() && !scheduled {
        return Err(rejected(
            "The current session is still running background agents or commands, and a fresh session would end them. Wait for them to finish, or press Stop, then send the message again.",
        ));
    }
    Ok(released)
}

/// A queued fresh start. Nobody waits on it to refuse it, so a user's ends the
/// busy session too: left behind, it would take turns outside the new one.
pub(crate) fn released_by_fresh_start(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
    active: Option<&Value>,
    scheduled: bool,
) -> Result<Vec<Value>, Refusal> {
    let (mut released, busy) = fresh_sessions(state, env, thread_id, active)?;
    if !scheduled {
        released.extend(busy);
    }
    Ok(released)
}

/// `sessionsReleasedByFreshContext`: the session of the conversation left
/// behind, unless one session holds several. Idle ones, and a busy one.
fn fresh_sessions(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
    active: Option<&Value>,
) -> Result<(Vec<Value>, Option<Value>), Refusal> {
    let held = active.map(|thread| text(thread, "providerSessionId"));
    let (mut idle, mut busy) = (Vec::new(), None);
    for session in state.rows(thread_id, Table::ProviderSessions)? {
        let many = session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
            == true;
        if held != Some(text(&session, "id"))
            || matches!(text(&session, "status"), "stopped" | "error")
            || many
        {
            continue;
        }
        if session_is_busy(env, &session, thread_id) {
            busy = Some(session);
        } else {
            idle.push(session);
        }
    }
    Ok((idle, busy))
}

/// The proposed plan `sourcePlanRef` names, which must still be open.
fn source_plan(
    state: &dyn State,
    command: &Value,
    thread: &Value,
) -> Result<Option<Value>, Refusal> {
    let Some(reference) = command.get("sourcePlanRef").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let (source_id, plan_id) = (text(reference, "threadId"), text(reference, "planId"));
    let source = state.thread(source_id)?;
    let plans = state.rows(source_id, Table::Plans)?;
    let Some(plan) = by_id(&plans, plan_id).filter(|plan| text(plan, "kind") == "proposed_plan")
    else {
        return Err(rejected(format!(
            "Proposed plan {plan_id} does not exist on thread {source_id}."
        )));
    };
    if source.is_some_and(|source| source["projectId"] != thread["projectId"]) {
        return Err(rejected(format!(
            "Proposed plan {plan_id} belongs to a different project."
        )));
    }
    if text(plan, "status") != "active" {
        return Err(rejected(format!("Proposed plan {plan_id} is not active.")));
    }
    Ok(Some(plan.clone()))
}

/// A run that implements a plan completes it.
fn complete_source_plan(
    state: &dyn State,
    command: &Value,
    thread: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let Some(mut plan) = source_plan(state, command, thread)? else {
        return Ok(());
    };
    plan["status"] = json!("completed");
    let source = text(&plan, "threadId").to_string();
    let payload = plan.clone();
    let meta = Meta {
        run_id: opt_text(&plan, "runId"),
        node_id: opt_text(&plan, "nodeId"),
        provider_instance_id: None,
        driver: None,
    };
    emit.event(env, "plan.updated", &source, meta, payload);
    Ok(())
}

pub(crate) fn check_input_length(command: &Value) -> Result<(), Refusal> {
    let body = text(command, "text");
    let length = body.encode_utf16().count();
    // Quoted citations grow when expanded for the provider; that is not ported.
    if length > MAX_INPUT_CHARS / 2 && body.contains("ocean-citation:") {
        return Err(not_supported("a very long message with quoted citations"));
    }
    if length > MAX_INPUT_CHARS {
        return Err(rejected(format!(
            "Message exceeds 120,000 characters after expanding quotes (it has {}). Shorten it and try again.",
            grouped(length)
        )));
    }
    Ok(())
}

fn grouped(mut value: usize) -> String {
    let mut groups = Vec::new();
    while value >= 1_000 {
        groups.push(format!("{:03}", value % 1_000));
        value /= 1_000;
    }
    groups.push(value.to_string());
    groups.reverse();
    groups.join(",")
}

fn has_title_before_first_message(thread: &Value, seed: &str) -> bool {
    if flag(thread, "titleRenamed") {
        return true;
    }
    let title = text(thread, "title").trim();
    let placeholder = title
        .rsplit_once(" thread ")
        .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    !set(thread, "forkedFrom")
        && !thread
            .get("lineage")
            .is_some_and(|lineage| flag(lineage, "sideChat"))
        && !title.is_empty()
        && title != "New thread"
        && !placeholder
        && title != seed.trim()
}

pub(crate) fn provider_predates_boundary(provider_thread: &Value, boundary: i64) -> bool {
    boundary > 0
        && provider_thread
            .get("firstRunOrdinal")
            .and_then(Value::as_i64)
            .is_none_or(|first| first < boundary)
}

fn started_by_scheduled_fresh_run(records: &Thread, provider_thread: &Value) -> bool {
    let turn_items = &records.turn_items;
    records.runs.iter().any(|run| {
        Some(int(run, "ordinal"))
            == provider_thread
                .get("firstRunOrdinal")
                .and_then(Value::as_i64)
            && (is_scheduled_fresh_run(run, turn_items)
                || (int(run, "ordinal") == 1
                    && provider_thread
                        .get("lastRunOrdinal")
                        .and_then(Value::as_i64)
                        == Some(1)
                    && records.runs.iter().any(|other| {
                        text(other, "status") != "queued"
                            && !cancelled_before_start(other)
                            && is_scheduled_fresh_run(other, turn_items)
                            && scheduled_run_task_id(other, turn_items)
                                == scheduled_run_task_id(run, turn_items)
                    })))
    })
}

/// The session that asked a question, when a fresh scheduled run started it:
/// only it knows what the answer is about (`askingScheduledSession`).
fn asking_scheduled_session<'a>(
    records: &'a Thread,
    asking_provider_thread_id: Option<&str>,
) -> Option<&'a Value> {
    let asking = by_id(&records.provider_threads, asking_provider_thread_id?)?;
    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    (started_by_scheduled_fresh_run(records, asking)
        && !provider_predates_boundary(asking, boundary))
    .then_some(asking)
}

/// The provider thread a message continues.
fn conversation_provider_thread(records: &Thread) -> Option<&Value> {
    let active = by_id(
        &records.provider_threads,
        records.field("activeProviderThreadId"),
    )?;
    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    if !started_by_scheduled_fresh_run(records, active)
        && !provider_predates_boundary(active, boundary)
    {
        return Some(active);
    }
    let mut candidates: Vec<&Value> = records
        .provider_threads
        .iter()
        .filter(|candidate| {
            text(candidate, "appThreadId") == records.field("id")
                && !set(candidate, "ownerNodeId")
                && set(candidate, "lastRunOrdinal")
                && !provider_predates_boundary(candidate, boundary)
                && !started_by_scheduled_fresh_run(records, candidate)
        })
        .collect();
    candidates.sort_by_key(|candidate| std::cmp::Reverse(int(candidate, "lastRunOrdinal")));
    Some(candidates.first().copied().unwrap_or(active))
}

/// The thread as a limit's resume leaves it when the limit no longer stands:
/// nothing when the resume goes ahead.
fn limit_resume_refused(
    state: &dyn State,
    records: &Thread,
    command: &Value,
    source_id: &str,
    env: &Env<'_>,
) -> Result<Option<Value>, Refusal> {
    let thread = &records.thread;
    let thread_id = text(thread, "id");
    let run = usage_limit_blocked_run(&records.runs, &records.turn_items);
    let recovery = &thread["limitRecovery"];
    let request = &command["usageLimitRecoveryRequestId"];
    let time = |value: &Value| value.as_str().and_then(time::parse_iso_utc_ms);
    // A session error other than the failure's own hides the limit.
    let hidden = state
        .rows(thread_id, Table::ProviderSessions)?
        .iter()
        .filter(|session| session["providerInstanceId"] == thread["providerInstanceId"])
        .max_by_key(|session| time_ms(session, "updatedAt"))
        .and_then(|session| opt_text(session, "lastError"))
        .is_some_and(|error| {
            run.and_then(|run| latest_root_failure(run, &records.turn_items))
                .is_none_or(|failure| text(failure, "message") != error)
        });
    let asking = state
        .rows(thread_id, Table::RuntimeRequests)?
        .iter()
        .any(|request| text(request, "status") == "pending");
    let snoozed = time(&thread["snoozedUntil"]).is_some_and(|until| until > env.now_ms);
    let stands = run.is_some_and(|run| {
        let reset = usage_limit_reset_at(run, &records.runs, &records.turn_items);
        text(run, "id") == source_id
            && thread["providerInstanceId"] == run["providerInstanceId"]
            && recovery["runId"] == run["id"]
            && recovery["resetAt"].as_str() == reset.as_deref()
    }) && !hidden
        && recovery["autoResume"] == true
        && recovery["requestId"] == *request
        && time(&recovery["resetAt"]).is_some_and(|reset| reset <= env.now_ms)
        && !set(thread, "archivedAt")
        && !set(thread, "deletedAt")
        && thread["settledOverride"] != "settled"
        && !asking
        && !snoozed;
    if stands {
        return Ok(None);
    }
    let mut thread = thread.clone();
    // Something the person can undo put it off: the sweep asks again under a new id.
    let put_off = set(&thread, "archivedAt")
        || run.is_none_or(|run| thread["providerInstanceId"] != run["providerInstanceId"])
        || asking
        || snoozed;
    let recovery = &thread["limitRecovery"];
    if recovery["autoResume"] == true
        && recovery["requestId"] == *request
        && recovery["runId"] == source_id
        && put_off
    {
        thread["limitRecovery"]["requestId"] = command["commandId"].clone();
    }
    Ok(Some(thread))
}

/// A run's own provider thread, while the conversation can still continue there.
fn run_provider_thread<'a>(records: &'a Thread, run_id: &str) -> Option<&'a Value> {
    let run = by_id(&records.runs, run_id)?;
    let parent = by_id(&records.provider_threads, text(run, "providerThreadId"))?;
    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    (!provider_predates_boundary(parent, boundary)).then_some(parent)
}

fn resume_notice(command: &Value) -> Value {
    let mut notice = command.clone();
    notice["text"] = json!("");
    notice["notification"] = json!({
        "source": { "kind": "system" },
        "outcome": "updated",
        "summary": "Resumed thread",
    });
    notice
}

/// The selection the thread will be on once every queued run has started.
fn queue_tail_model_selection(records: &Thread) -> &Value {
    queued_runs_in_delivery_order(&records.runs, &records.messages)
        .into_iter()
        .rfind(|run| {
            !follows_current_conversation(by_id(&records.messages, text(run, "userMessageId")))
        })
        .and_then(|run| run.get("modelSelection"))
        .unwrap_or(&records.thread["modelSelection"])
}

/// How a run that is about to start was asked for.
pub(crate) enum Delivery {
    Immediate,
    AutomaticQueue,
    ExplicitQueue,
}

/// `wakeWorkStartedAt`: an agent's own message continues work already under way.
pub(crate) fn work_started_at(
    runs: &[Value],
    subagents: &[Value],
    message: &Value,
    delivery: Delivery,
) -> Option<Value> {
    let continues = set(message, "notification")
        || set(message, "delegatedCompletion")
        || set(message, "restartContinuationOfRunId")
        || (text(message, "createdBy") == "agent"
            && text(message, "creationSource") == "mcp"
            && opt_text(message, "senderThreadId").is_some_and(|sender| match delivery {
                Delivery::AutomaticQueue => true,
                Delivery::Immediate => subagents.iter().any(|subagent| {
                    text(subagent, "origin") == "app_owned"
                        && text(subagent, "childThreadId") == sender
                }),
                Delivery::ExplicitQueue => false,
            }));
    if !continues {
        return None;
    }
    let previous = runs
        .iter()
        .filter_map(|run| time_ms(run, "startedAt").map(|at| (at, int(run, "ordinal"), run)))
        .max_by_key(|(at, ordinal, _)| (*at, *ordinal))?
        .2;
    ["workStartedAt", "startedAt", "requestedAt"]
        .iter()
        .find_map(|key| previous.get(*key).filter(|v| !v.is_null()).cloned())
}

/// The model or effort change a new run brings, measured from the latest run the
/// timeline shows.
pub(crate) fn model_switch_since(
    runs: &[Value],
    turn_items: &[Value],
    to: &Value,
    baseline: Option<&Value>,
) -> Option<Value> {
    let shown: Vec<&str> = turn_items
        .iter()
        .filter(|item| {
            text(item, "type") == "user_message"
                && !(text(item, "inputIntent") == "queued_turn"
                    && text(item, "status") == "pending")
                && !text(item, "messageId").starts_with("async-answer:")
                && !(text(item, "text").trim().to_lowercase() == "/compact"
                    && item
                        .get("attachments")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty))
        })
        .map(|item| text(item, "messageId"))
        .collect();
    let mut previous: Option<&Value> = None;
    for run in runs {
        let status = text(run, "status");
        if status == "rolled_back"
            || status == "queued"
            || !(shown.contains(&text(run, "userMessageId")) || set(run, "contextHandoffId"))
        {
            continue;
        }
        if previous.is_none_or(|current| run_ran_after(run, current)) {
            previous = Some(run);
        }
    }
    let from = previous
        .and_then(|previous| previous.get("modelSelection"))
        .or(baseline)?;
    (!model_selections_equal(from, to)).then(|| json!({ "from": from, "to": to }))
}

pub(crate) fn dispatch(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = match state.thread(thread_id)? {
        Some(thread) => thread,
        None => {
            let message =
                format!("Failed to load orchestration projection for thread {thread_id}.");
            // A message that may follow up a subagent reads the thread first.
            return Err(if may_start_subagent_followup(command) {
                Refusal::Unrecorded(message)
            } else {
                rejected(message)
            });
        }
    };
    dispatch_to(state, command, thread, env, emit)
}

pub(crate) fn may_start_subagent_followup(command: &Value) -> bool {
    if set(command, "scheduledTaskId")
        || set(command, "restartContinuationOfRunId")
        || (text(command, "text").trim().to_lowercase() == "/compact"
            && command
                .get("attachments")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty))
    {
        return false;
    }
    if let Some(source) = command.get("notification").and_then(|n| n.get("source")) {
        return text(source, "kind") != "monitor"
            || text(&command["notification"], "outcome") != "updated";
    }
    text(command, "createdBy") == "user"
        || text(command, "creationSource") == "mcp"
        || set(command, "usageLimitContinuationOfRunId")
}

/// Only the server says a message is a guest's (`withoutGuestAttribution`), so
/// a client's claim is dropped.
pub(crate) fn without_guest(command: &Value) -> Cow<'_, Value> {
    if command["context"].get("guest").is_none() {
        return Cow::Borrowed(command);
    }
    let mut command = command.clone();
    if let Some(context) = command["context"].as_object_mut() {
        context.remove("guest");
    }
    Cow::Owned(command)
}

/// `thread` is the stored thread, or the one this command is creating.
pub(crate) fn dispatch_to(
    state: &dyn State,
    command: &Value,
    thread: Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let command = &*without_guest(command);
    let thread_id = text(command, "threadId");
    let lineage = thread.get("lineage").cloned().unwrap_or(Value::Null);
    // A native subagent refuses messages; an app-owned one reports to its parent.
    if text(&lineage, "relationshipToParent") == "subagent"
        && text(&thread, "creationSource") == "provider"
    {
        return Err(rejected(
            "This subagent is run by its provider and cannot take messages. Message the parent thread instead.",
        ));
    }
    if let Some(handoff) = thread.get("handoff").filter(|h| !h.is_null()) {
        match text(handoff, "state") {
            "departed" => {
                return Err(rejected(format!(
                    "This thread moved to {}. Continue it there.",
                    text(handoff, "label")
                )));
            }
            "departing" => {
                return Err(rejected(format!(
                    "This thread is moving to {}.",
                    text(handoff, "label")
                )));
            }
            _ => {}
        }
    }
    check_input_length(command)?;
    // A wake takes its cohort's tasks and results, and may join a running turn.
    let admitted;
    let command = if set(command, "delegatedCompletion") {
        admitted = crate::delegated_delivery::admit_wake(state, env, command)?;
        &admitted
    } else {
        command
    };
    for field in UNPORTED_FIELDS {
        if set(command, field) {
            return Err(not_supported(format!("a message with {field}")));
        }
    }
    if set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    // A limit's resume on an archived thread is taken and changes nothing.
    if set(&thread, "archivedAt") && !set(command, "usageLimitContinuationOfRunId") {
        return Err(rejected(format!("Thread {thread_id} is archived.")));
    }

    // A plan the message implements is checked before anything is written.
    source_plan(state, command, &thread)?;

    let now = env.now_iso();
    let mut records = Thread::load(state, thread, thread_id)?;
    if command["idleCompaction"] == "beforeCacheExpires"
        && !compaction_still_due(state, &records.thread, env.now_ms)?
    {
        // The sweep read an earlier state: what changed since drops the `/compact`.
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            records.thread.clone(),
        );
        return Ok(());
    }

    // A restart continuation that no longer applies is taken and changes
    // nothing, so its effect does not keep retrying.
    if let Some(source_id) = opt_text(command, "restartContinuationOfRunId") {
        let turns = records.provider_turns.clone();
        let requests = state.rows(thread_id, Table::RuntimeRequests)?;
        let applies = match by_id(&records.runs, source_id) {
            Some(source) => {
                (is_continuation_source(source, &turns)
                    || continuation_failed_before_prompt(source, &turns))
                    && records.thread.get("providerInstanceId") == source.get("providerInstanceId")
                    && !recovery::superseded(&records.runs, source)
                    && continuation_blocked(
                        &records.thread,
                        &requests,
                        &turns,
                        &records.turn_items,
                        source,
                        &now,
                        is_note_source(source, &turns),
                    )
                    .is_none()
                    && !recovery::stop_requested(state, &records.thread, source)?
            }
            None => false,
        };
        if !applies {
            emit.event(
                env,
                "thread.metadata-updated",
                thread_id,
                Meta::default(),
                records.thread.clone(),
            );
            return Ok(());
        }
    }
    // "Resume" only continues the run the thread stopped on.
    let resumed = opt_text(command, "manualContinuationOfRunId");
    if let Some(source_id) = resumed {
        let source = by_id(&records.runs, source_id);
        let cut_short = source.is_some_and(|source| {
            let failure = latest_root_failure(source, &records.turn_items);
            text(source, "status") == "interrupted"
                || failure.is_some_and(|failure| {
                    text(failure, "class") == "usage_limit"
                        || text(failure, "code") == "ocean_workspace_missing"
                })
        });
        let asking = state
            .rows(thread_id, Table::RuntimeRequests)?
            .iter()
            .any(|request| text(request, "status") == "pending");
        if command["dispatchMode"]["type"] != "start_immediately"
            || !cut_short
            || asking
            || latest_executed_run(&records.runs).is_none_or(|run| text(run, "id") != source_id)
        {
            return Err(rejected(
                "This thread can no longer be resumed from that run.",
            ));
        }
    }
    // The resume at a limit's reset runs only while that limit still stands.
    if let Some(source_id) = opt_text(command, "usageLimitContinuationOfRunId")
        && let Some(refused) = limit_resume_refused(state, &records, command, source_id, env)?
    {
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            refused,
        );
        return Ok(());
    }
    // A follow-up places a steer its run never confirmed reading.
    let follow_up = match opt_text(command, "steerFollowUpOfRunId") {
        None => None,
        Some(source_id) => {
            let source = by_id(&records.runs, source_id).cloned();
            let stopped = source.is_some() && stop_reached_run(state, thread_id, source_id)?;
            let mode = command.get("dispatchMode").map(|mode| text(mode, "type"));
            let sent = records.messages.iter().any(|message| {
                text(message, "id") == text(command, "messageId")
                    && text(message, "runId") == source_id
            });
            match source {
                Some(run)
                    if mode == Some("queue_after_active")
                        && sent
                        && (!stopped || is_launch_completion(command)) =>
                {
                    Some(run)
                }
                _ => {
                    emit.event(
                        env,
                        "thread.metadata-updated",
                        thread_id,
                        Meta::default(),
                        records.thread.clone(),
                    );
                    return Ok(());
                }
            }
        }
    };
    // A wake for a question that no longer waits is taken and changes nothing.
    if stale_question_wake(
        state,
        thread_id,
        text(command, "messageId"),
        &command["notification"],
    )? {
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            records.thread.clone(),
        );
        return Ok(());
    }
    let provider_instance = records.field("providerInstanceId").to_string();

    // The first send establishes a read watermark, so its completion can be unread.
    if !set(&records.thread, "lastVisitedAt") && !is_native_maintenance(command) {
        let visited = time::format_iso_ms(env.now_ms - 1);
        let mut thread = records.thread.clone();
        thread["lastVisitedAt"] = json!(visited);
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::provider(&provider_instance),
            thread.clone(),
        );
        records.thread = thread;
    }

    if set(&records.thread, "settledOverride") {
        let unsettled_at = if records.field("settledOverride") == "active" {
            records
                .thread
                .get("unsettledAt")
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            json!(now)
        };
        let thread = records.updated(
            &[
                ("settledOverride", Value::Null),
                ("settledAt", Value::Null),
                ("unsettledAt", unsettled_at),
            ],
            &now,
        );
        emit.event(
            env,
            "thread.unsettled",
            thread_id,
            Meta::provider(&provider_instance),
            thread.clone(),
        );
        records.thread = thread;
    }
    // Wakes and scheduled runs continue snoozed work; only a message someone
    // sent ends the snooze.
    if set(&records.thread, "snoozedUntil")
        && !set(command, "scheduledTaskId")
        && !set(command, "notification")
        && !set(command, "delegatedCompletion")
    {
        let thread = records.updated(
            &[("snoozedUntil", Value::Null), ("snoozedAt", Value::Null)],
            &now,
        );
        emit.event(
            env,
            "thread.unsnoozed",
            thread_id,
            Meta::provider(&provider_instance),
            thread.clone(),
        );
        records.thread = thread;
    }

    if !is_native_maintenance(command) {
        let user_messages = records
            .messages
            .iter()
            .filter(|m| text(m, "role") == "user");
        let prompts = records
            .turn_items
            .iter()
            .filter(|i| text(i, "type") == "user_message");
        let only_maintenance = user_messages
            .clone()
            .chain(prompts)
            .all(is_native_maintenance)
            && user_messages.clone().count() > 0
            && user_messages.clone().all(is_native_maintenance);
        let seed = opt_text(command, "titleSeed");
        let seeds_untitled = match seed {
            Some(seed) => {
                state.message_count(thread_id)? == 0
                    && !has_title_before_first_message(&records.thread, seed)
            }
            None => false,
        };
        if seeds_untitled
            || (text(command, "createdBy") == "user"
                && !flag(&records.thread, "titleRenamed")
                && only_maintenance)
        {
            let title = seed.unwrap_or_else(|| records.field("title")).to_string();
            let thread = records.updated(
                &[
                    ("title", json!(title)),
                    (
                        "titleRegeneration",
                        json!({ "requestId": emit.command_id(), "startedAt": now }),
                    ),
                ],
                &now,
            );
            emit.event(
                env,
                "thread.metadata-updated",
                thread_id,
                Meta::provider(&provider_instance),
                thread.clone(),
            );
            emit.effect(
                thread_id,
                "",
                json!({
                    "type": "thread-title.generate",
                    "kind": { "type": "initial", "messageId": command["messageId"] },
                }),
            );
            records.thread = thread;
        }
    }

    let explicit_selection = command.get("modelSelection").filter(|v| !v.is_null());
    let mut selection = explicit_selection
        .unwrap_or(&records.thread["modelSelection"])
        .clone();
    let view = View {
        thread: &records.thread,
        runs: &records.runs,
        messages: &records.messages,
        provider_threads: &records.provider_threads,
        provider_turns: &records.provider_turns,
        provider_sessions: &records.provider_sessions,
    };
    let asked_on = opt_text(command, "askingProviderThreadId").or_else(|| {
        set(command, "steerFollowUpOfRunId")
            .then(|| {
                by_id(&records.messages, text(command, "messageId"))
                    .and_then(|message| opt_text(message, "askingProviderThreadId"))
            })
            .flatten()
    });
    let asking_thread = asking_scheduled_session(&records, asked_on).cloned();
    let asking_id = asking_thread
        .as_ref()
        .and_then(|t| opt_text(t, "id"))
        .map(str::to_string);
    // Node stores the asking session only where it can still answer.
    let mut command = Cow::Borrowed(command);
    if asking_id.is_none()
        && command.get("askingProviderThreadId").is_some()
        && let Some(fields) = command.to_mut().as_object_mut()
    {
        fields.remove("askingProviderThreadId");
    }
    // A fresh session joins no running turn.
    if flag(&command, "freshContext")
        && matches!(
            text(&command["dispatchMode"], "type"),
            "steer_active" | "restart_active"
        )
        && let Some(fields) = command.to_mut().as_object_mut()
    {
        fields.insert(
            "dispatchMode".into(),
            json!({ "type": "queue_after_active" }),
        );
    }
    let command: &Value = &command;
    let routed = steer::route(state, env, &view, command, &selection)?;
    ensure_goal_supported(env, command, text(&selection, "instanceId"))?;
    let mode = match routed.mode {
        // A turn on another session cannot take the answer, so it waits for its own turn.
        Mode::Steer(ref target)
            if asking_id.as_deref().is_some_and(|ask| {
                by_id(&records.runs, target).and_then(|r| opt_text(r, "providerThreadId"))
                    != Some(ask)
            }) =>
        {
            Mode::Queue
        }
        other => other,
    };
    if let Mode::Steer(target) | Mode::Restart(target) = &mode {
        // A notice steered into a turn keeps the turn's model.
        let turns_own = by_id(&records.runs, target)
            .filter(|_| set(command, "notification"))
            .map(|run| run["modelSelection"].clone());
        return steer::into_run(
            state,
            env,
            emit,
            &view,
            &Steer {
                source: command,
                message_id: text(command, "messageId"),
                selection: turns_own.as_ref().unwrap_or(&selection),
                target_run_id: target,
                restart: matches!(mode, Mode::Restart(_)),
                promoted: false,
                asking_provider_thread_id: asking_id.as_deref(),
            },
        );
    }

    // A notification reports on the session in use; an answer to a scheduled
    // run's question continues the session that asked.
    let provider_thread = if set(command, "notification") {
        by_id(
            &records.provider_threads,
            records.field("activeProviderThreadId"),
        )
        .cloned()
    } else if asking_thread.is_some() {
        asking_thread
    } else if let Some(parent) = resumed
        .or_else(|| opt_text(command, "usageLimitContinuationOfRunId"))
        .and_then(|run| run_provider_thread(&records, run))
    {
        Some(parent.clone())
    } else {
        conversation_provider_thread(&records).cloned()
    };
    let active_run = records.runs.iter().find(|run| is_active_run(run)).cloned();
    let latest = latest_executed_run(&records.runs);
    let worktree_missing = latest
        .filter(|run| {
            active_run.is_none()
                && !matches!(mode, Mode::Defer)
                && matches!(text(run, "status"), "failed" | "interrupted")
                && !set(run, "startedAt")
                && run
                    .get("workspacePreparation")
                    .is_some_and(|p| text(p, "type") == "worktree")
                && !set(&records.thread, "worktreePath")
        })
        .cloned();
    let queue_behind = active_run
        .clone()
        .or_else(|| worktree_missing.clone())
        .or_else(|| follow_up.clone());
    let should_queue = queue_behind.is_some();
    // A message that names no model runs on the thread's pick when it starts.
    let keeps_own_selection =
        follows_current_conversation(Some(command)) || is_buffered_provider_notification(command);
    let follows_thread_selection = explicit_selection.is_none()
        && (set(command, "scheduledTaskId") || (should_queue && !keeps_own_selection));
    if should_queue
        && !keeps_own_selection
        && (follow_up.is_none() || active_run.is_some() || worktree_missing.is_some())
        && explicit_selection.is_none()
        && routed.parked.is_none()
        && routed.stop.is_none()
    {
        let tail = queue_tail_model_selection(&records);
        selection = if env.providers.get(text(tail, "instanceId")).is_some() {
            tail.clone()
        } else {
            records.thread["modelSelection"].clone()
        };
    }

    // A client send resumes a held queue.
    let worktree_setup_unresolved = !set(&records.thread, "worktreePath")
        && records.runs.iter().any(|run| {
            matches!(text(run, "status"), "failed" | "interrupted")
                && !set(run, "startedAt")
                && run
                    .get("workspacePreparation")
                    .is_some_and(|p| text(p, "type") == "worktree")
        });
    let sent_by_user = follow_up.is_none()
        && text(command, "createdBy") == "user"
        && matches!(text(command, "creationSource"), "web" | "mobile")
        && !set(command, "scheduledTaskId");
    let mut released: Vec<String> = Vec::new();
    // Answering a question leaves a held queue paused.
    if sent_by_user && !flag(command, "preserveQueueHold") && !worktree_setup_unresolved {
        for run in &records.runs {
            if text(run, "status") == "queued" && flag(run, "queueHeld") {
                let mut payload = run.clone();
                payload["queueHeld"] = json!(false);
                released.push(text(run, "id").to_string());
                emit.event(
                    env,
                    "run.updated",
                    thread_id,
                    Meta::run(text(run, "id"), text(run, "providerInstanceId")),
                    payload,
                );
            }
        }
    }

    // What the thread stores of a resume is its own words, not the sender's.
    let stored_as = match resumed {
        Some(_) => Cow::Owned(resume_notice(command)),
        None => Cow::Borrowed(command),
    };
    let continued_task_id = continued_task_id(state, &records, thread_id, command)?;
    let new_run = NewRun {
        thread_id,
        command: &stored_as,
        continued_task_id: continued_task_id.as_deref(),
        selection: &selection,
        follows_thread_selection,
        asking_provider_thread_id: asking_id.as_deref(),
        now: &now,
    };
    match queue_behind {
        Some(behind) => queue_run(
            state,
            env,
            emit,
            &records,
            new_run,
            Queued {
                behind,
                provider_thread,
                worktree_missing: worktree_missing.is_some(),
                released,
                parked: routed.parked,
                stop: routed.stop,
                follow_up,
                worktree_setup_unresolved,
            },
        ),
        None => start_run(state, env, emit, &records, new_run, provider_thread, mode),
    }
}

/// The delegated task a run continues. Ordinary steers follow their target; a
/// delegated wake belongs to the task that spawned the work, which is traced
/// through its delivery message.
fn continued_task_id(
    state: &dyn State,
    records: &Thread,
    thread_id: &str,
    command: &Value,
) -> Result<Option<String>, Refusal> {
    let restarted = opt_text(command, "restartContinuationOfRunId");
    let source_id = restarted.or_else(|| {
        opt_text(command, "steerFollowUpOfRunId").filter(|_| !set(command, "delegatedCompletion"))
    });
    let source = records.runs.iter().find(|run| match source_id {
        None => opt_text(command, "senderThreadId") == Some(thread_id) && is_active_run(run),
        Some(source_id) => text(run, "id") == source_id,
    });
    let owner = match source {
        Some(source) if restarted.is_some() => {
            let turns = state.rows(thread_id, Table::ProviderTurns)?;
            Some(lost_work_owner(&records.runs, source, &turns))
        }
        source => source,
    };
    Ok(owner.and_then(|run| opt_text(run, "delegatedTaskId").map(str::to_string)))
}

/// A source cut mid-turn still owes its own report; one that only lost
/// background work hands it to the run that started the work.
fn lost_work_owner<'a>(runs: &'a [Value], source: &'a Value, turns: &[Value]) -> &'a Value {
    if !is_note_source(source, turns) {
        return source;
    }
    let started_by: Vec<&str> = source["restartCancelledBackgroundWork"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|work| is_awaited(work))
        .map(|work| opt_text(work, "runId").unwrap_or_else(|| text(source, "id")))
        .collect();
    if started_by.is_empty() || started_by.contains(&text(source, "id")) {
        return source;
    }
    runs.iter()
        .filter(|run| started_by.contains(&text(run, "id")))
        .max_by_key(|run| int(run, "ordinal"))
        .unwrap_or(source)
}

struct NewRun<'a> {
    thread_id: &'a str,
    command: &'a Value,
    continued_task_id: Option<&'a str>,
    selection: &'a Value,
    follows_thread_selection: bool,
    asking_provider_thread_id: Option<&'a str>,
    now: &'a str,
}

/// The ids and records every new run has, started or queued.
struct RunRecords {
    run_id: String,
    attempt_id: String,
    root_node_id: String,
    ordinal: i64,
}

impl RunRecords {
    fn new(thread_id: &str, runs: &[Value]) -> Self {
        let ordinal = next_run_ordinal(runs);
        let run_id = ids::run(thread_id, ordinal);
        Self {
            attempt_id: ids::run_attempt(&run_id, 1),
            root_node_id: ids::root_node(&run_id),
            run_id,
            ordinal,
        }
    }

    fn run(&self, new: &NewRun<'_>, provider_thread_id: &str, status: &str) -> Map<String, Value> {
        object(json!({
            "id": self.run_id,
            "threadId": new.thread_id,
            "ordinal": self.ordinal,
            "providerInstanceId": new.selection["instanceId"],
            "modelSelection": new.selection,
            "providerThreadId": provider_thread_id,
            "userMessageId": new.command["messageId"],
            "rootNodeId": self.root_node_id,
            "activeAttemptId": self.attempt_id,
            "status": status,
            "queuePosition": null,
            "requestedAt": new.now,
            "startedAt": null,
            "completedAt": null,
            "checkpointId": null,
            "contextHandoffId": null,
        }))
        .into_iter()
        .chain(
            [
                "restartContinuationOfRunId",
                "manualContinuationOfRunId",
                "usageLimitContinuationOfRunId",
                "sourcePlanRef",
                "freshContext",
            ]
            .iter()
            .filter_map(|field| {
                let source = new.command.get(field)?;
                Some((field.to_string(), source.clone()))
            }),
        )
        .chain(
            new.continued_task_id
                .map(|task| ("delegatedTaskId".to_string(), json!(task))),
        )
        .collect()
    }

    fn attempt(&self, instance_id: &str, provider_thread_id: &str) -> Value {
        json!({
            "id": self.attempt_id,
            "runId": self.run_id,
            "attemptOrdinal": 1,
            "rootNodeId": self.root_node_id,
            "providerInstanceId": instance_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "reason": "initial",
            "status": "pending",
            "startedAt": null,
            "completedAt": null,
        })
    }

    fn root_node(&self, thread_id: &str, provider_thread_id: &str, scope: Option<&Value>) -> Value {
        json!({
            "id": self.root_node_id,
            "threadId": thread_id,
            "runId": self.run_id,
            "parentNodeId": null,
            "rootNodeId": self.root_node_id,
            "kind": "root_turn",
            "status": "pending",
            "countsForRun": true,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "nativeItemRef": null,
            "runtimeRequestId": null,
            "checkpointScopeId": scope.map(|scope| scope["id"].clone()),
            "startedAt": null,
            "completedAt": null,
        })
    }

    fn checkpoint_scope(
        &self,
        thread_id: &str,
        provider_thread_id: &str,
        cwd: &str,
        now: &str,
    ) -> Value {
        json!({
            "id": ids::checkpoint_scope(thread_id, "root"),
            "threadId": thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "parentScopeId": null,
            "providerThreadId": provider_thread_id,
            "kind": "root_run",
            "ordinalWithinParent": 0,
            "advancesAppRunCount": true,
            "cwd": cwd,
            "createdAt": now,
        })
    }

    fn message(&self, new: &NewRun<'_>) -> Value {
        let command = new.command;
        let mut message = Map::new();
        copy(
            command,
            &mut message,
            &[
                "createdBy",
                "creationSource",
                "scheduledTaskId",
                "senderThreadId",
                "linkedSender",
                "idleCompaction",
            ],
        );
        if new.follows_thread_selection {
            message.insert("followsThreadSelection".to_string(), json!(true));
        }
        message.extend(object(json!({
            "id": command["messageId"],
            "threadId": new.thread_id,
            "runId": self.run_id,
            "nodeId": self.root_node_id,
            "role": "user",
            "text": command["text"],
            "attachments": command["attachments"],
            "streaming": false,
            "createdAt": new.now,
            "updatedAt": new.now,
        })));
        copy(
            command,
            &mut message,
            &["context", "notification", "delegatedCompletion"],
        );
        if let Some(asking) = new.asking_provider_thread_id {
            message.insert("askingProviderThreadId".to_string(), json!(asking));
        }
        Value::Object(message)
    }
}

/// The working folder a checkpoint of this thread captures. Resolving a turn's
/// policy refuses a thread above the ceiling, at this point of the command.
pub(crate) fn checkpoint_cwd(
    state: &dyn State,
    env: &Env<'_>,
    thread: &Value,
) -> Result<Option<String>, Refusal> {
    limits::refuse_turn_above_ceiling(env, text(thread, "runtimeMode"))?;
    Ok(match opt_text(thread, "worktreePath") {
        Some(path) => Some(path.to_string()),
        None => state.project_root(text(thread, "projectId"))?,
    })
}

struct Queued {
    behind: Value,
    provider_thread: Option<Value>,
    worktree_missing: bool,
    /// The held runs this send releases.
    released: Vec<String>,
    worktree_setup_unresolved: bool,
    parked: Option<String>,
    stop: Option<QueuedStop>,
    /// The run whose unread steer this message is.
    follow_up: Option<Value>,
}

fn queue_position(run: &Value) -> i64 {
    run.get("queuePosition")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| int(run, "ordinal"))
}

fn queue_run(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    records: &Thread,
    new: NewRun<'_>,
    queued: Queued,
) -> Result<(), Refusal> {
    let thread_id = new.thread_id;
    let provider_thread = queued
        .provider_thread
        .as_ref()
        .or_else(|| {
            by_id(
                &records.provider_threads,
                text(&queued.behind, "providerThreadId"),
            )
        })
        .ok_or_else(|| {
            rejected(format!(
                "Active run {} has no provider thread for queued dispatch.",
                text(&queued.behind, "id")
            ))
        })?;
    let instance_id = text(new.selection, "instanceId");
    let run = RunRecords::new(thread_id, &records.runs);
    let info = env
        .providers
        .get(instance_id)
        .ok_or_else(unavailable_agent)?;
    // A message for another provider waits on that provider's own thread,
    // reserved now when it has none.
    let target = if instance_id == text(provider_thread, "providerInstanceId") {
        Some(provider_thread.clone())
    } else {
        let retired = handoff_run::retired_by_compaction(records);
        handoff_run::root_threads(records, instance_id, &retired)
            .first()
            .map(|thread| (*thread).clone())
    };
    let reserved = target.is_none().then(|| {
        json!({
            "id": ids::provider_thread(&info.driver, &format!("pending:{}", run.run_id)),
            "driver": info.driver,
            "providerInstanceId": instance_id,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": new.now,
            "updatedAt": new.now,
        })
    });
    let target = target.or_else(|| reserved.clone()).unwrap_or_default();
    let session =
        opt_text(&target, "providerSessionId").and_then(|id| by_id(&records.provider_sessions, id));
    let capabilities = session
        .and_then(|session| session.get("capabilities"))
        .unwrap_or(&info.capabilities);
    if !capabilities
        .get("turns")
        .is_some_and(|turns| flag(turns, "supportsQueuedMessages"))
    {
        return Err(rejected(format!(
            "{} cannot queue messages behind an active run.",
            provider_display_name(instance_id)
        )));
    }
    let provider_thread_id = text(&target, "id");
    let scope = if text(&queued.behind, "status") == "preparing" || queued.worktree_missing {
        None
    } else {
        let cwd = checkpoint_cwd(state, env, &records.thread)?
            .or_else(|| session.and_then(|s| opt_text(s, "cwd")).map(str::to_string))
            .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?;
        Some(run.checkpoint_scope(thread_id, provider_thread_id, &cwd, new.now))
    };
    let held = records
        .runs
        .iter()
        .any(|r| text(r, "status") == "queued" && flag(r, "queueHeld"));
    let mut skips_held = false;
    if !queued.worktree_setup_unresolved
        && held
        && (flag(new.command, "preserveQueueHold")
            && text(new.command, "createdBy") == "user"
            && matches!(text(new.command, "creationSource"), "web" | "mobile")
            || text(new.command, "createdBy") == "agent"
                && text(new.command, "creationSource") == "provider")
        && let Some(active) = records.runs.iter().find(|r| is_active_run(r))
    {
        skips_held = !stop_reached_run(state, thread_id, text(active, "id"))?;
    }
    let last_position = records
        .runs
        .iter()
        .filter(|r| text(r, "status") == "queued")
        .map(queue_position)
        .max()
        .unwrap_or(0)
        .max(0);
    // A turn item this message already has moves to its new run.
    let message_id = text(new.command, "messageId");
    let message_item = records.turn_items.iter().find(|item| {
        match text(item, "type") {
            "user_message" => text(item, "messageId") == message_id,
            // A launch result steered into the run it follows up.
            "notification" => {
                queued
                    .follow_up
                    .as_ref()
                    .is_some_and(|source| item["runId"] == source["id"])
                    && text(item, "id") == ids::user_turn_item(message_id)
            }
            _ => false,
        }
    });
    // An unread steer goes back behind the messages queued before it was sent.
    let follow_up_position = new
        .command
        .get("steerFollowUpAfterRunOrdinal")
        .and_then(Value::as_i64)
        .map(|after| {
            let ordinal = message_item.map_or(-1, |item| int(item, "ordinal"));
            let earlier: Vec<&str> = records
                .turn_items
                .iter()
                .filter(|item| {
                    text(item, "type") == "user_message" && int(item, "ordinal") < ordinal
                })
                .map(|item| text(item, "messageId"))
                .collect();
            records
                .runs
                .iter()
                .filter(|run| {
                    text(run, "status") == "queued"
                        && (int(run, "ordinal") <= after
                            || earlier.contains(&text(run, "userMessageId")))
                })
                .map(queue_position)
                .max()
                .unwrap_or(0)
                .max(0)
                + 1
        });
    // A command that stops the turn goes first, so an older hold does not hold it.
    let position = if queued.stop.is_some() {
        1
    } else {
        follow_up_position.unwrap_or(last_position + 1)
    };
    let mut payload = run.run(&new, provider_thread_id, "queued");
    if flag(new.command, "explicitQueue") {
        payload.insert("explicitQueue".to_string(), json!(true));
    }
    // Nobody knows whether a restarted run's provider read the steer, and Stop
    // holds a launch result it did not read, so a person decides.
    let abandoned = match &queued.follow_up {
        Some(source) => {
            text(source, "status") == "cancelled"
                || stop_reached_run(state, thread_id, text(source, "id"))?
        }
        None => false,
    };
    if queued.worktree_missing
        || abandoned
        || (queued.released.is_empty() && held && !skips_held && queued.stop.is_none())
    {
        payload.insert("queueHeld".to_string(), json!(true));
    }
    payload.insert("queuePosition".to_string(), json!(position));
    if let Some(target) = &queued.parked {
        payload.insert("steerWhenReadyRunId".to_string(), json!(target));
    }
    let payload = Value::Object(payload);

    let meta = Meta::run(&run.run_id, instance_id).node(&run.root_node_id);
    if let Some(reserved) = reserved {
        emit.event(
            env,
            "provider-thread.updated",
            thread_id,
            Meta::provider(instance_id),
            reserved,
        );
    }
    emit.event(env, "run.created", thread_id, meta.clone(), payload.clone());
    complete_source_plan(state, new.command, &records.thread, env, emit)?;
    if let Some(position) = follow_up_position {
        for other in records
            .runs
            .iter()
            .filter(|other| text(other, "status") == "queued" && queue_position(other) >= position)
        {
            let mut moved = other.clone();
            moved["queuePosition"] = json!(queue_position(other) + 1);
            emit.event(
                env,
                "run.updated",
                thread_id,
                Meta::run(text(other, "id"), text(other, "providerInstanceId")),
                moved,
            );
        }
    }
    emit.event(
        env,
        "run-attempt.created",
        thread_id,
        meta.clone(),
        run.attempt(instance_id, provider_thread_id),
    );
    emit.event(
        env,
        "node.updated",
        thread_id,
        meta.clone(),
        run.root_node(thread_id, provider_thread_id, scope.as_ref()),
    );
    if let Some(scope) = scope {
        emit.event(
            env,
            "checkpoint-scope.created",
            thread_id,
            meta.clone(),
            scope,
        );
    }
    let message = run.message(&new);
    emit.event(
        env,
        "message.updated",
        thread_id,
        meta.clone(),
        message.clone(),
    );
    if let Some(item) = message_item {
        // A launch result's notice is a prompt again until its turn starts.
        let mut moved = if text(item, "type") == "notification" {
            let mut prompt = Map::new();
            for key in [
                "id",
                "threadId",
                "nativeItemRef",
                "parentItemId",
                "ordinal",
                "title",
            ] {
                prompt.insert(key.to_string(), item[key].clone());
            }
            for key in [
                "createdBy",
                "creationSource",
                "senderThreadId",
                "linkedSender",
                "text",
                "attachments",
                "context",
            ] {
                if let Some(value) = new.command.get(key) {
                    prompt.insert(key.to_string(), value.clone());
                }
            }
            prompt.insert("type".to_string(), json!("user_message"));
            prompt.insert("messageId".to_string(), new.command["messageId"].clone());
            Value::Object(prompt)
        } else {
            item.clone()
        };
        moved["runId"] = json!(run.run_id);
        moved["nodeId"] = json!(run.root_node_id);
        moved["providerThreadId"] = json!(provider_thread_id);
        moved["providerTurnId"] = Value::Null;
        moved["inputIntent"] = json!("queued_turn");
        moved["status"] = json!("pending");
        moved["startedAt"] = Value::Null;
        moved["completedAt"] = Value::Null;
        moved["updatedAt"] = json!(new.now);
        emit.event(env, "turn-item.updated", thread_id, meta, moved);
    }
    let Some(stop) = queued.stop else {
        return Ok(());
    };
    let mut runs = records.runs.clone();
    for other in &mut runs {
        if queued.released.iter().any(|id| id == text(other, "id")) {
            other["queueHeld"] = json!(false);
        }
    }
    runs.push(payload);
    let mut messages = records.messages.clone();
    messages.push(message);
    steer::stop_for_queued(
        state,
        env,
        emit,
        new.command,
        &runs,
        &messages,
        &run.run_id,
        Some(&stop),
    )
}

pub(crate) fn provider_display_name(instance_id: &str) -> String {
    let known = match instance_id {
        "codex" => Some("Codex"),
        "claudeAgent" => Some("Claude"),
        "cursor" => Some("Cursor"),
        "grok" => Some("Grok"),
        "opencode" => Some("OpenCode"),
        _ => None,
    };
    if let Some(known) = known {
        return known.to_string();
    }
    let bytes = instance_id.len();
    let trimmed = if bytes >= 5 && instance_id[bytes - 5..].eq_ignore_ascii_case("agent") {
        instance_id[..bytes - 5].trim()
    } else {
        instance_id.trim()
    };
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => instance_id.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
/// The legacy import handoff of an imported thread's messages, when it has any
/// that no `/clear` has dropped.
fn legacy_import(
    state: &dyn State,
    env: &mut Env<'_>,
    records: &Thread,
    run_id: &str,
    provider_thread_id: &str,
    now: &str,
) -> Result<Option<Value>, Refusal> {
    let thread_id = records.field("id");
    if records.field("historyOrigin") != "v1_import"
        || context_boundary_ordinal(&records.runs, &records.turn_items) != 0
    {
        return Ok(None);
    }
    let items = state.handoff_items(thread_id, Some(&[None]), HistoryMode::All)?;
    if items.is_empty() {
        return Ok(None);
    }
    let instance = text(&records.thread["modelSelection"], "instanceId");
    let id = handoff::handoff_id(&env.ids.uuid_v4(), thread_id, "legacy", instance);
    Ok(Some(handoff::legacy_import(
        id,
        thread_id,
        run_id,
        provider_thread_id,
        &items,
        now,
        env.settings
            .handoff_token_cap
            .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
    )))
}

fn start_run(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    records: &Thread,
    new: NewRun<'_>,
    provider_thread: Option<Value>,
    mode: Mode,
) -> Result<(), Refusal> {
    let thread_id = new.thread_id;
    let instance_id = text(new.selection, "instanceId");
    let now = new.now;
    // A fresh session resumes nothing: it lets the old one go.
    let fresh = flag(new.command, "freshContext");
    let released = if fresh {
        released_by_fresh(
            state,
            env,
            records,
            thread_id,
            provider_thread.as_ref(),
            &new,
        )?
    } else {
        Vec::new()
    };
    let provider_thread = provider_thread.filter(|_| !fresh);
    if !model_selections_equal(&records.thread["modelSelection"], new.selection)
        || records.field("providerInstanceId") != instance_id
    {
        let event_type = if records.field("providerInstanceId") == instance_id {
            "thread.model-selection-updated"
        } else {
            "thread.provider-switched"
        };
        let thread = records.updated(
            &[
                ("providerInstanceId", json!(instance_id)),
                ("modelSelection", new.selection.clone()),
            ],
            now,
        );
        emit.event(
            env,
            event_type,
            thread_id,
            Meta::provider(instance_id),
            thread,
        );
    }
    let switches = provider_thread
        .as_ref()
        .is_some_and(|p| text(p, "providerInstanceId") != instance_id);
    if switches
        || handoff_run::pending_fork(state, thread_id)?.is_some()
        || !handoff_run::pending_merge_backs(state, thread_id)?.is_empty()
    {
        // As on Node, a handoff starts at once, even a send that asked to wait
        // for its workspace.
        return handoff_run::start(state, env, emit, records, new, provider_thread.as_ref());
    }
    let run = RunRecords::new(thread_id, &records.runs);
    let info = env
        .providers
        .get(instance_id)
        .ok_or_else(unavailable_agent)?;
    let session_id = match provider_thread
        .as_ref()
        .and_then(|p| opt_text(p, "providerSessionId"))
    {
        Some(id) => id.to_string(),
        None => {
            if info
                .capabilities
                .get("sessions")
                .is_some_and(|s| flag(s, "supportsMultipleProviderThreadsPerSession"))
            {
                ids::shared_provider_session(instance_id)
            } else {
                ids::thread_provider_session(instance_id, thread_id, &env.ids.uuid_v4())
            }
        }
    };
    let provider_thread_id = match provider_thread.as_ref() {
        Some(p) => text(p, "id").to_string(),
        None => ids::pending_provider_thread(&info.driver, &run.attempt_id),
    };
    let provider_thread = match provider_thread {
        Some(mut p) => {
            p["providerSessionId"] = json!(session_id);
            p["lastRunOrdinal"] = json!(run.ordinal);
            p["updatedAt"] = json!(now);
            p
        }
        None => json!({
            "id": provider_thread_id,
            "driver": info.driver,
            "providerInstanceId": instance_id,
            "providerSessionId": session_id,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": run.ordinal,
            "lastRunOrdinal": run.ordinal,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        }),
    };
    let changes_provider_thread = text(&provider_thread, "id")
        != records.field("activeProviderThreadId")
        || text(&provider_thread, "providerInstanceId")
            != text(&records.thread["modelSelection"], "instanceId");
    if changes_provider_thread
        && let Some(rewind) = opt_text(&records.thread, "rollbackRequestId")
        && state.command_has_unsettled_effect(rewind)?
    {
        return Err(rejected(
            "Wait for the thread to finish rewinding before changing providers.",
        ));
    }
    let deferred = matches!(mode, Mode::Defer);
    let scope = if deferred {
        None
    } else {
        let cwd = checkpoint_cwd(state, env, &records.thread)?
            .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?;
        Some(run.checkpoint_scope(thread_id, &provider_thread_id, &cwd, now))
    };
    // A thread imported without a native session is told its earlier messages
    // with its first turn.
    let imported = legacy_import(state, env, records, &run.run_id, &provider_thread_id, now)?
        .filter(|_| !fresh)
        .filter(|_| {
            !records.provider_threads.iter().any(|thread| {
                text(thread, "id") == provider_thread_id && set(thread, "nativeThreadRef")
            }) && !records
                .runs
                .iter()
                .any(|run| text(run, "status") == "completed")
        });
    let mut provider_thread = provider_thread;
    if let (Some(handoff), Some(held)) = (&imported, provider_thread["handoffIds"].as_array_mut()) {
        held.push(handoff["id"].clone());
    }
    let mut payload = run.run(
        &new,
        &provider_thread_id,
        if deferred { "preparing" } else { "starting" },
    );
    if let Some(handoff) = &imported {
        payload.insert("contextHandoffId".to_string(), handoff["id"].clone());
    }
    let strategy = new
        .command
        .get("dispatchMode")
        .and_then(|m| m.get("workspaceStrategy"));
    if deferred && let Some(strategy) = strategy {
        payload.insert("workspacePreparation".to_string(), strategy.clone());
    }
    if let Some(started) = work_started_at(
        &records.runs,
        &records.subagents,
        new.command,
        Delivery::Immediate,
    ) {
        payload.insert("workStartedAt".to_string(), started);
    }

    let mut turn_item = Map::new();
    copy(
        new.command,
        &mut turn_item,
        &[
            "createdBy",
            "creationSource",
            "scheduledTaskId",
            "senderThreadId",
            "linkedSender",
            "idleCompaction",
            "freshContext",
        ],
    );
    let ordinal = records
        .turn_items
        .iter()
        .map(|item| int(item, "ordinal") + 1)
        .fold(state.next_turn_item_ordinal(thread_id)?, i64::max);
    turn_item.extend(object(json!({
        "id": ids::user_turn_item(text(new.command, "messageId")),
        "threadId": thread_id,
        "runId": run.run_id,
        "nodeId": run.root_node_id,
        "providerThreadId": provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "completed",
        "title": null,
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "user_message",
        "messageId": new.command["messageId"],
        "inputIntent": "turn_start",
        "text": new.command["text"],
        "attachments": new.command["attachments"],
    })));
    copy(new.command, &mut turn_item, &["context"]);
    if imported.is_none()
        && !fresh
        && let Some(switch) =
            model_switch_since(&records.runs, &records.turn_items, new.selection, None)
    {
        turn_item.insert("modelSwitch".to_string(), switch);
    }

    let meta = Meta::run(&run.run_id, instance_id).node(&run.root_node_id);
    for session in &released {
        switch::detach(
            env,
            emit,
            thread_id,
            session,
            "Started a fresh session.",
            now,
        );
    }
    emit.event(
        env,
        "provider-thread.updated",
        thread_id,
        Meta::provider(instance_id).driver(&info.driver),
        provider_thread,
    );
    if let Some(handoff) = imported {
        emit.event(
            env,
            "context-handoff.updated",
            thread_id,
            Meta::run(&run.run_id, instance_id),
            handoff,
        );
    }
    emit.event(
        env,
        "run.created",
        thread_id,
        meta.clone(),
        Value::Object(payload),
    );
    complete_source_plan(state, new.command, &records.thread, env, emit)?;
    emit.event(
        env,
        "run-attempt.created",
        thread_id,
        meta.clone(),
        run.attempt(instance_id, &provider_thread_id),
    );
    emit.event(
        env,
        "node.updated",
        thread_id,
        meta.clone(),
        run.root_node(thread_id, &provider_thread_id, scope.as_ref()),
    );
    if let Some(scope) = scope {
        emit.event(
            env,
            "checkpoint-scope.created",
            thread_id,
            meta.clone(),
            scope,
        );
    }
    emit.event(
        env,
        "message.updated",
        thread_id,
        meta.clone(),
        run.message(&new),
    );
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        meta.clone(),
        notification_turn_item(Value::Object(turn_item), new.command),
    );
    if deferred {
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            meta,
            json!({
                "id": ids::turn_item_from_provider_item(
                    &info.driver,
                    &format!("workspace-preparation:{}", run.run_id),
                ),
                "threadId": thread_id,
                "runId": run.run_id,
                "nodeId": run.root_node_id,
                "providerThreadId": provider_thread_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal + 1,
                "status": "running",
                "title": "Preparing workspace",
                "startedAt": now,
                "completedAt": null,
                "updatedAt": now,
                "type": "command_execution",
                "input": "Preparing workspace",
            }),
        );
    } else {
        emit.effect(
            thread_id,
            &run.run_id,
            json!({ "type": "provider-turn.start", "runId": run.run_id }),
        );
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn asking_scheduled_session_matches_fresh_scheduled_thread_only_after_boundary() {
        let records = Thread {
            thread: json!({ "id": "t1", "activeProviderThreadId": "pt-main" }),
            runs: vec![
                json!({ "id": "r1", "ordinal": 1, "status": "completed", "freshContext": false, "userMessageId": "m1" }),
                json!({ "id": "r2", "ordinal": 2, "status": "completed", "freshContext": true, "userMessageId": "m2" }),
            ],
            messages: vec![],
            provider_threads: vec![
                json!({ "id": "pt-main", "firstRunOrdinal": 1, "lastRunOrdinal": 1 }),
                json!({ "id": "pt-sched", "firstRunOrdinal": 2, "lastRunOrdinal": 2 }),
            ],
            provider_turns: vec![],
            provider_sessions: vec![],
            turn_items: vec![json!({
                "type": "user_message",
                "inputIntent": "turn_start",
                "runId": "r2",
                "messageId": "m2",
                "ordinal": 1,
                "scheduledTaskId": "task-1",
            })],
            subagents: vec![],
        };
        assert_eq!(
            asking_scheduled_session(&records, Some("pt-sched")).and_then(|v| v["id"].as_str()),
            Some("pt-sched")
        );
        assert!(asking_scheduled_session(&records, Some("pt-main")).is_none());
        assert!(asking_scheduled_session(&records, Some("missing")).is_none());
    }
}
