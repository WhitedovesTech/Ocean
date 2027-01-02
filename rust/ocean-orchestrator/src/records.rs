//! Records the server writes on a thread about other work: a Stop its provider
//! did not answer, a thread an agent created, and a delegated task or subagent
//! that was stopped, or whose result was dealt with.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, PendingEffect, Refusal, State,
    delegated_delivery::{Parent, WakePlan, is_live_run, plan_wake},
    emit::Meta,
    ids,
    queue::cancel_run,
    rejected,
    rules::*,
    state::Table,
};

/// How much of the results a wake quotes before it only names the tasks.
const RESULT_INLINE_BYTES: usize = 16_000;

/// Commands this module decides.
pub(crate) fn handles(command_type: &str) -> bool {
    matches!(
        command_type,
        "thread.interrupt.unresponsive"
            | "thread.created.record"
            | "delegated_task.wake-policy"
            | "delegated_task.completion-delivery.acknowledge"
            | "delegated_task.completion-delivery.dispose"
            | "subagent.stop"
            | "secret_request.record"
    )
}

fn thread_of(state: &dyn State, thread_id: &str) -> Result<Value, Refusal> {
    state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })
}

/// The run's latest provider turn on its active attempt, else the one the
/// attempt names.
fn turn_for_run(state: &dyn State, thread_id: &str, run: &Value) -> Result<Option<Value>, Refusal> {
    let attempt_id = text(run, "activeAttemptId");
    if attempt_id.is_empty() {
        return Ok(None);
    }
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let latest = turns
        .iter()
        .filter(|turn| text(turn, "runAttemptId") == attempt_id)
        .max_by_key(|turn| int(turn, "ordinal"));
    if let Some(turn) = latest {
        return Ok(Some(turn.clone()));
    }
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let named = attempts
        .iter()
        .find(|attempt| text(attempt, "id") == attempt_id)
        .map(|attempt| text(attempt, "providerTurnId"));
    Ok(named.and_then(|id| turns.iter().find(|turn| text(turn, "id") == id).cloned()))
}

/// Stop was sent and nothing came back: the request is marked so the user can
/// force it.
fn unresponsive(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let turn_id = text(command, "providerTurnId");
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let Some(turn) = turns.iter().find(|turn| text(turn, "id") == turn_id) else {
        return Ok(());
    };
    // A settled run still counts: Stop may have targeted its background work.
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = runs
        .iter()
        .find(|run| run["activeAttemptId"] == turn["runAttemptId"])
    else {
        return Ok(());
    };
    let signals: Vec<Value> = state
        .rows(thread_id, Table::TurnItems)?
        .into_iter()
        .filter(|item| {
            item["runId"] == run["id"]
                && matches!(text(item, "status"), "completed" | "interrupted")
                && matches!(
                    text(item, "type"),
                    "run_interrupt_request" | "run_interrupt_result"
                )
        })
        .collect();
    // A provider that stopped late already wrote the result.
    if signals
        .iter()
        .any(|item| text(item, "type") == "run_interrupt_result")
    {
        return Ok(());
    }
    let Some(request) = signals
        .iter()
        .find(|item| text(item, "type") == "run_interrupt_request")
        .filter(|item| !set(item, "unresponsiveAt"))
    else {
        return Ok(());
    };
    let now = env.now_iso();
    let mut payload = request.clone();
    payload["unresponsiveAt"] = json!(now);
    payload["updatedAt"] = json!(now);
    let mut meta = Meta::run(text(run, "id"), text(run, "providerInstanceId"));
    meta.node_id = opt_text(request, "nodeId");
    emit.event(env, "turn-item.updated", thread_id, meta, payload);
    Ok(())
}

/// The card on a run for a thread its agent started.
fn created_thread(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let parent_id = text(command, "parentThreadId");
    let run_id = text(command, "parentRunId");
    let node_id = text(command, "parentNodeId");
    let target_id = text(command, "targetThreadId");
    let parent = thread_of(state, parent_id)?;
    let target = thread_of(state, target_id)?;
    let runs = state.rows(parent_id, Table::Runs)?;
    let run = runs.iter().find(|run| text(run, "id") == run_id);
    let node_in_run = state
        .rows(parent_id, Table::Nodes)?
        .iter()
        .any(|node| text(node, "id") == node_id && text(node, "runId") == run_id);
    let Some(run) = run.filter(|run| node_in_run && text(run, "rootNodeId") == node_id) else {
        return Err(rejected(format!(
            "Parent node {node_id} is not the root of run {run_id}."
        )));
    };
    if parent["projectId"] != target["projectId"] {
        return Err(rejected(format!(
            "Target thread {target_id} belongs to another project."
        )));
    }
    let target_run = &command["targetRunId"];
    if !target_run.is_null()
        && !state
            .rows(target_id, Table::Runs)?
            .iter()
            .any(|run| &run["id"] == target_run)
    {
        return Err(rejected(format!(
            "Target run {} does not belong to thread {target_id}.",
            target_run.as_str().unwrap_or_default()
        )));
    }
    let now = env.now_iso();
    let turn = turn_for_run(state, parent_id, run)?;
    let item = json!({
        "id": ids::join_id(
            "turn-item",
            &["created-thread", text(command, "commandId")],
        ),
        "threadId": parent_id,
        "runId": run_id,
        "nodeId": node_id,
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": turn.map_or(Value::Null, |turn| turn["id"].clone()),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": state.next_turn_item_ordinal(parent_id)?,
        "status": "completed",
        "title": target["title"],
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "thread_created",
        "targetThreadId": target_id,
        "targetRunId": target_run,
        "targetProviderInstanceId": target["modelSelection"]["instanceId"],
        "targetModel": target["modelSelection"]["model"],
    });
    emit.event(
        env,
        "turn-item.updated",
        parent_id,
        Meta::run(run_id, text(run, "providerInstanceId")).node(node_id),
        item,
    );
    Ok(())
}

/// The card asking the user for a secret, and how it ended. The value itself
/// is never part of it.
fn secret_card(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let item_id = text(command, "turnItemId");
    let thread = thread_of(state, thread_id)?;
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = runs.iter().find(|run| text(run, "id") == run_id) else {
        return Err(rejected(format!("Run {run_id} was not found.")));
    };
    let items = state.rows(thread_id, Table::TurnItems)?;
    let existing = items.iter().find(|item| text(item, "id") == item_id);
    // Only a new card needs its run's current root. A steer restarts the run
    // under a new root, and the card asked before it must still close.
    if existing.is_none() && text(run, "rootNodeId") != text(command, "nodeId") {
        return Err(rejected(format!(
            "Node {} is not the root of run {run_id}.",
            text(command, "nodeId")
        )));
    }
    if existing.is_some_and(|item| text(item, "type") != "secret_request") {
        return Err(rejected(format!(
            "Turn item {item_id} is not a secret request."
        )));
    }
    if existing.is_some_and(|item| text(item, "runId") != run_id) {
        return Err(rejected(format!(
            "Secret request {item_id} belongs to another run."
        )));
    }
    let node_id = existing
        .and_then(|item| opt_text(item, "nodeId"))
        .unwrap_or_else(|| text(command, "nodeId"))
        .to_string();
    let status = text(command, "secretStatus");
    let unchanged =
        existing.filter(|item| text(item, "secretStatus") != "pending" || status == "pending");
    let now = env.now_iso();
    let card = match unchanged {
        Some(item) => item.clone(),
        None => {
            let (provider_thread, provider_turn, ordinal, started) = match existing {
                // An update keeps where the card was asked, even after a restart.
                Some(item) => (
                    item["providerThreadId"].clone(),
                    item["providerTurnId"].clone(),
                    item["ordinal"].clone(),
                    item["startedAt"].clone(),
                ),
                None => (
                    run["providerThreadId"].clone(),
                    turn_for_run(state, thread_id, run)?
                        .map_or(Value::Null, |turn| turn["id"].clone()),
                    json!(state.next_turn_item_ordinal(thread_id)?),
                    Value::Null,
                ),
            };
            let pending = status == "pending";
            let mut card = json!({
                "id": item_id,
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": node_id,
                "providerThreadId": provider_thread,
                "providerTurnId": provider_turn,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal,
                "status": match status {
                    "pending" => "waiting",
                    "saved" => "completed",
                    _ => "cancelled",
                },
                "title": command["label"],
                "startedAt": if started.is_null() { json!(now) } else { started },
                "completedAt": (!pending).then(|| now.clone()),
                "updatedAt": now,
                "type": "secret_request",
                "label": command["label"],
                "reason": command["reason"],
                "secretStatus": status,
            });
            for key in ["url", "placeholder", "delivery", "fields"] {
                if let Some(value) = command.get(key).filter(|value| !value.is_null()) {
                    card[key] = value.clone();
                }
            }
            card
        }
    };
    let provider = text(run, "providerInstanceId");
    if unchanged.is_none() && status == "saved" && !thread["snoozedUntil"].is_null() {
        let mut awake = thread.clone();
        awake["snoozedUntil"] = Value::Null;
        awake["snoozedAt"] = Value::Null;
        awake["updatedAt"] = json!(now);
        let meta = Meta {
            run_id: None,
            node_id: None,
            provider_instance_id: opt_text(&thread, "providerInstanceId"),
            driver: None,
        };
        emit.event(env, "thread.unsnoozed", thread_id, meta, awake);
    }
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        Meta::run(run_id, provider).node(&node_id),
        card,
    );
    Ok(())
}

fn wake_policy(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let parent_id = text(command, "parentThreadId");
    let task_id = text(command, "taskId");
    thread_of(state, parent_id)?;
    let tasks = state.rows(parent_id, Table::Subagents)?;
    let Some(task) = tasks
        .iter()
        .find(|task| text(task, "id") == task_id && text(task, "origin") == "app_owned")
    else {
        return Err(rejected(format!(
            "Delegated task {task_id} is not an app-owned task of thread {parent_id}."
        )));
    };
    let wake = text(command, "completionWake");
    if text(task, "completionWake") == wake {
        return Err(rejected(format!(
            "Delegated task {task_id} already wakes the parent with completionWake {wake}."
        )));
    }
    let now = env.now_iso();
    let mut payload = task.clone();
    payload["completionWake"] = json!(wake);
    payload["updatedAt"] = json!(now);
    let mut meta = Meta::default().node(task_id).driver(text(task, "driver"));
    meta.run_id = opt_text(task, "runId");
    meta.provider_instance_id = opt_text(task, "providerInstanceId");
    // A finished task that must now wake a running parent delivers its result
    // at once. For an ended one finalisation already offered it.
    if wake == "always" && terminal(task) {
        let runs = state.rows(parent_id, Table::Runs)?;
        let parent_run = by_id(&runs, text(task, "runId"));
        if parent_run.is_some_and(is_live_run) {
            let updated = payload;
            let plan = planned(state, parent_id, parent_run, &updated, &updated, &now, env)?;
            emit.event(env, "subagent.updated", parent_id, meta, plan.task.clone());
            return emit_wake(state, parent_id, &plan, env, emit);
        }
    }
    emit.event(env, "subagent.updated", parent_id, meta, payload);
    Ok(())
}

/// `planDelegatedCompletionDelivery` over the parent's stored records.
fn planned(
    state: &dyn State,
    parent_id: &str,
    parent_run: Option<&Value>,
    task: &Value,
    updated: &Value,
    now: &str,
    env: &mut Env<'_>,
) -> Result<WakePlan, Refusal> {
    let thread = thread_of(state, parent_id)?;
    let runs = state.rows(parent_id, Table::Runs)?;
    let messages = state.rows(parent_id, Table::Messages)?;
    let subagents = state.rows(parent_id, Table::Subagents)?;
    let parent = Parent {
        thread: &thread,
        runs: &runs,
        messages: &messages,
        subagents: &subagents,
    };
    Ok(plan_wake(
        &parent,
        parent_run,
        task,
        updated,
        now,
        &mut || env.ids.uuid_v4(),
    ))
}

/// The parent run and wake message a planned delivery changes.
fn emit_wake(
    state: &dyn State,
    parent_id: &str,
    plan: &WakePlan,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread = thread_of(state, parent_id)?;
    if let Some(run) = &plan.parent_run {
        let mut meta = Meta::run(text(run, "id"), text(run, "providerInstanceId"));
        meta.node_id = opt_text(run, "rootNodeId");
        emit.event(env, "run.updated", parent_id, meta, run.clone());
    }
    if let Some(message) = &plan.message {
        let meta = Meta {
            run_id: opt_text(message, "runId"),
            node_id: opt_text(message, "nodeId"),
            provider_instance_id: plan
                .parent_run
                .as_ref()
                .and_then(|run| opt_text(run, "providerInstanceId"))
                .or_else(|| opt_text(&thread, "providerInstanceId")),
            driver: None,
        };
        emit.event(env, "message.updated", parent_id, meta, message.clone());
    }
    Ok(())
}

fn terminal(task: &Value) -> bool {
    matches!(
        text(task, "status"),
        "completed" | "failed" | "cancelled" | "interrupted"
    )
}

fn app_task<'a>(tasks: &'a [Value], task_id: &str) -> Option<&'a Value> {
    tasks
        .iter()
        .find(|task| text(task, "id") == task_id && text(task, "origin") == "app_owned")
}

fn task_meta(task: &Value) -> Meta<'_> {
    Meta {
        run_id: opt_text(task, "runId"),
        node_id: opt_text(task, "id"),
        provider_instance_id: opt_text(task, "providerInstanceId"),
        driver: opt_text(task, "driver"),
    }
}

/// The text of the wake for the results still owed.
fn wake_detail(task_ids: &[&str], tasks: &[Value]) -> String {
    let mut remaining = RESULT_INLINE_BYTES;
    let lines: Vec<String> = task_ids
        .iter()
        .map(|task_id| {
            let task = tasks.iter().find(|task| text(task, "id") == *task_id);
            let label = match task {
                None => format!("Delegated task {task_id} reached a terminal state"),
                Some(task) => {
                    // A follow-up gets a fresh task id; the child thread links it
                    // to the task the agent was given.
                    let thread = opt_text(task, "childThreadId")
                        .map(|id| format!(" in child thread {id}"))
                        .unwrap_or_default();
                    let title = text(task, "title").split_whitespace().collect::<Vec<_>>();
                    let title = if title.is_empty() {
                        String::new()
                    } else {
                        format!("\"{}\" ", title.join(" "))
                    };
                    let tail: Vec<char> = task_id.chars().rev().take(4).collect();
                    let tail: String = tail.into_iter().rev().collect();
                    format!(
                        "Delegated task {title}[{}]{thread} (…{tail})",
                        text(task, "status")
                    )
                }
            };
            if let Some(result) = task.and_then(|task| opt_text(task, "result")) {
                let detail = format!("{label}:\n{result}");
                if detail.len() <= remaining {
                    remaining -= detail.len();
                    return detail;
                }
            }
            format!("{label}. Use task_status with taskId {task_id} to read the result.")
        })
        .collect();
    lines.join("\n\n")
}

/// The parent read a task's result, or will not take it.
fn resolve_delivery(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let parent_id = text(command, "parentThreadId");
    let task_id = text(command, "taskId");
    thread_of(state, parent_id)?;
    let tasks = state.rows(parent_id, Table::Subagents)?;
    let Some(task) = app_task(&tasks, task_id) else {
        return Err(rejected(format!(
            "Delegated task {task_id} is not an app-owned task of thread {parent_id}."
        )));
    };
    let acknowledged = text(command, "type").ends_with(".acknowledge");
    let delivery_state = text(&task["completionDelivery"], "state");
    let resolution = if acknowledged && delivery_state != "disposed" {
        json!({ "state": "acknowledged", "observedByRunId": command["observedByRunId"] })
    } else {
        json!({ "state": "disposed", "observedByRunId": null })
    };
    let runs = state.rows(parent_id, Table::Runs)?;
    let parent_run = runs
        .iter()
        .find(|run| text(run, "id") == text(task, "runId"));
    // A wait can arrive after the result was held for its still running parent.
    if acknowledged && command["observedByRunId"].is_null() {
        let live = parent_run
            .is_some_and(|run| matches!(text(run, "status"), "preparing" | "starting" | "running"));
        if !terminal(task) || delivery_state != "pending" || live {
            return Ok(());
        }
        let now = env.now_iso();
        let plan = planned(state, parent_id, parent_run, task, task, &now, env)?;
        if text(&plan.task["completionDelivery"], "state") == "pending" {
            return Ok(());
        }
        emit.event(
            env,
            "subagent.updated",
            parent_id,
            task_meta(task),
            plan.task.clone(),
        );
        return emit_wake(state, parent_id, &plan, env, emit);
    }
    // Two reads of one result can race; the second stores the task again.
    if delivery_state == text(&resolution, "state")
        && task["completionDelivery"]["sharedRemoteResult"].is_null()
    {
        emit.event(
            env,
            "subagent.updated",
            parent_id,
            task_meta(task),
            task.clone(),
        );
        return Ok(());
    }
    let now = env.now_iso();
    let mut updated = task.clone();
    updated["completionDelivery"] = resolution;
    updated["updatedAt"] = json!(now);
    emit.event(env, "subagent.updated", parent_id, task_meta(task), updated);

    let Some(parent_run) = parent_run else {
        return Ok(());
    };
    let cohort = &parent_run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    let owed: Vec<&str> = delivery["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if delivery.is_null() || !owed.contains(&task_id) {
        return Ok(());
    }
    let messages = state.rows(parent_id, Table::Messages)?;
    let message = messages
        .iter()
        .find(|message| message["id"] == delivery["messageId"] && text(message, "role") == "user");
    let wake_run =
        message.and_then(|message| runs.iter().find(|run| run["id"] == message["runId"]));
    let remaining: Vec<&str> = owed.into_iter().filter(|id| *id != task_id).collect();
    let queued = wake_run.is_some_and(|run| text(run, "status") == "queued");
    let clear = remaining.is_empty() && (wake_run.is_none() || queued);
    let mut updated_cohort = cohort.clone();
    updated_cohort["delivery"] = if clear {
        Value::Null
    } else {
        let mut next = delivery.clone();
        next["taskIds"] = json!(remaining);
        next
    };
    let mut parent = parent_run.clone();
    parent["delegatedCompletion"] = updated_cohort;
    let provider = text(parent_run, "providerInstanceId");
    let mut meta = Meta::run(text(parent_run, "id"), provider);
    meta.node_id = opt_text(parent_run, "rootNodeId");
    emit.event(env, "run.updated", parent_id, meta, parent);

    let Some(wake_run) = wake_run.filter(|_| queued) else {
        return Ok(());
    };
    // A wake with nothing left to say is taken off the queue; one with less to
    // say is rewritten.
    if remaining.is_empty() {
        return cancel_run(state, parent_id, wake_run, env, emit);
    }
    if let Some(message) = message {
        let mut rewritten = message.clone();
        rewritten["text"] = json!(wake_detail(&remaining, &tasks));
        rewritten["delegatedCompletion"] = json!({
            "parentRunId": parent_run["id"],
            "generation": delivery["generation"],
            "taskIds": remaining,
        });
        rewritten["updatedAt"] = json!(now);
        let mut meta = Meta::run(text(wake_run, "id"), text(wake_run, "providerInstanceId"));
        meta.node_id = opt_text(wake_run, "rootNodeId");
        emit.event(env, "message.updated", parent_id, meta, rewritten);
    }
    Ok(())
}

/// A task with nothing running is ended where it shows. None of this is thread
/// activity.
fn end_app_task(
    state: &dyn State,
    thread_id: &str,
    stored: &Value,
    task: Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let task_id = text(&task, "id").to_string();
    let now = env.now_iso();
    let status = task["status"].clone();
    let completed = task["completedAt"].clone();
    emit.event(
        env,
        "subagent.updated",
        thread_id,
        Meta::default().node(&task_id),
        task.clone(),
    );
    emit.mark_cleanup();
    let nodes = state.rows(thread_id, Table::Nodes)?;
    if let Some(node) = nodes.iter().find(|node| text(node, "id") == task_id) {
        let mut ended = node.clone();
        ended["status"] = status.clone();
        ended["completedAt"] = completed.clone();
        emit.event(
            env,
            "node.updated",
            thread_id,
            Meta::default().node(&task_id),
            ended,
        );
        emit.mark_cleanup();
    }
    for item in state.rows(thread_id, Table::TurnItems)? {
        if text(&item, "type") != "subagent"
            || text(&item, "subagentId") != task_id
            || item["runId"] != stored["runId"]
        {
            continue;
        }
        let mut ended = item;
        ended["status"] = status.clone();
        ended["completedAt"] = completed.clone();
        ended["updatedAt"] = json!(now);
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            Meta::default().node(&task_id),
            ended,
        );
        emit.mark_cleanup();
    }
    Ok(())
}

/// Stops one subagent of a run: a delegated task with nothing running, or one
/// of Claude's own.
fn stop_subagent(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let task_id = text(command, "subagentId");
    thread_of(state, thread_id)?;
    let tasks = state.rows(thread_id, Table::Subagents)?;
    let task = tasks.iter().find(|task| text(task, "id") == task_id);
    if let Some(task) = task
        && text(task, "origin") == "app_owned"
        && text(task, "runId") == run_id
        && let Some(child_id) = opt_text(task, "childThreadId")
    {
        let active = matches!(text(task, "status"), "pending" | "running" | "waiting");
        // A task with a run of its own is stopped by interrupting that run.
        if active && let Some(child) = state.thread(child_id)? {
            let original = text(&child["forkedFrom"], "type") == "node"
                && text(&child["forkedFrom"], "nodeId") == task_id;
            if original
                || state
                    .rows(child_id, Table::Runs)?
                    .iter()
                    .any(|run| text(run, "delegatedTaskId") == task_id)
            {
                return Ok(());
            }
        }
        let mut ended = task.clone();
        if active {
            let now = env.now_iso();
            ended["status"] = json!("cancelled");
            ended["completedAt"] = json!(now);
            ended["updatedAt"] = json!(now);
            // Its result is not delivered to the parent agent.
            ended["completionDelivery"] = json!({ "state": "disposed", "observedByRunId": null });
        }
        return end_app_task(state, thread_id, task, ended, env, emit);
    }
    let native = task.filter(|task| {
        text(task, "runId") == run_id
            && text(task, "origin") == "provider_native"
            && text(task, "driver") == "claudeAgent"
            && text(&task["nativeTaskRef"], "strength") == "strong"
            && opt_text(&task["nativeTaskRef"], "nativeId").is_some()
    });
    let Some(task) = native else {
        return Err(rejected(
            "The requested native subagent cannot be stopped on this run.",
        ));
    };
    if !matches!(text(task, "status"), "pending" | "running" | "waiting") {
        return Ok(());
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let run = runs.iter().find(|run| text(run, "id") == run_id);
    let providers = state.rows(thread_id, Table::ProviderThreads)?;
    let provider = run.and_then(|run| by_id(&providers, text(run, "providerThreadId")));
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let turn = turns
        .iter()
        .filter(|turn| provider.is_some_and(|provider| turn["providerThreadId"] == provider["id"]))
        .max_by_key(|turn| int(turn, "ordinal"));
    let owning = provider.filter(|provider| {
        set(provider, "providerSessionId")
            && provider["driver"] == task["driver"]
            && provider["providerInstanceId"] == task["providerInstanceId"]
    });
    let (Some(provider), Some(turn)) = (owning, turn) else {
        return Err(rejected(
            "The requested native subagent has no owning provider session.",
        ));
    };
    let mut touched = task.clone();
    touched["updatedAt"] = json!(env.now_iso());
    let mut meta = task_meta(task);
    meta.driver = None;
    emit.event(env, "subagent.updated", thread_id, meta, touched);
    let command_id = emit.command_id().to_string();
    emit.push_effect(PendingEffect {
        effect_id: format!("effect:{command_id}:subagent.stop:{task_id}"),
        command_id,
        thread_id: thread_id.to_string(),
        effect_type: "provider-turn.interrupt".to_string(),
        payload: json!({
            "type": "provider-turn.interrupt",
            "providerSessionId": provider["providerSessionId"],
            "providerThreadId": provider["id"],
            "providerTurnId": turn["id"],
            "subagent": { "id": task_id, "nativeTaskId": task["nativeTaskRef"]["nativeId"] },
        }),
        available_at: None,
    });
    Ok(())
}

pub(crate) fn decide(
    state: &dyn State,
    command: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    match command_type {
        "thread.interrupt.unresponsive" => unresponsive(state, command, env, emit),
        "thread.created.record" => created_thread(state, command, env, emit),
        "delegated_task.wake-policy" => wake_policy(state, command, env, emit),
        "subagent.stop" => stop_subagent(state, command, env, emit),
        "secret_request.record" => secret_card(state, command, env, emit),
        _ => resolve_delivery(state, command, env, emit),
    }
}
