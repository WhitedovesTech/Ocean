//! Waking a parent about its delegated tasks: which wake a finished task joins,
//! as `planDelegatedCompletionDelivery` in `Orchestrator.ts`.

use serde_json::{Value, json};

use crate::{
    Env, Plan, Refusal, State,
    emit::{Emitter, Meta},
    ids, rejected,
    restart_note::grapheme_prefix,
    rules::*,
    state::Table,
};

/// A run whose agent turn still goes on; a waiting run only drains output.
pub(crate) fn is_live_run(run: &Value) -> bool {
    matches!(text(run, "status"), "preparing" | "starting" | "running")
}

const INLINE_RESULT_BYTES: usize = 16_000;

/// `delegatedCompletionWakeDetail`: what the wake says of each task.
pub(crate) fn wake_detail(task_ids: &[Value], tasks: &[Value]) -> String {
    let mut remaining = INLINE_RESULT_BYTES;
    task_ids
        .iter()
        .filter_map(Value::as_str)
        .map(|task_id| {
            let task = by_id(tasks, task_id);
            // A follow-up gets a fresh id; the child thread links it to the
            // task `delegate_task` returned.
            let label = match task {
                None => format!("Delegated task {task_id} reached a terminal state"),
                Some(task) => {
                    let thread = match task["childThreadId"].as_str() {
                        Some(id) => format!(" in child thread {id}"),
                        None => String::new(),
                    };
                    let title = task["title"]
                        .as_str()
                        .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "))
                        .filter(|title| !title.is_empty())
                        .map(|title| format!("\"{title}\" "))
                        .unwrap_or_default();
                    let units: Vec<u16> = task_id.encode_utf16().collect();
                    let tail = String::from_utf16_lossy(&units[units.len().saturating_sub(4)..]);
                    format!(
                        "Delegated task {title}[{}]{thread} (…{tail})",
                        text(task, "status")
                    )
                }
            };
            if let Some(result) = task.and_then(|task| task["result"].as_str()) {
                let detail = format!("{label}:\n{result}");
                if detail.len() <= remaining {
                    remaining -= detail.len();
                    return detail;
                }
            }
            format!("{label}. Use task_status with taskId {task_id} to read the result.")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// What one finished task does to its parent's wake.
pub(crate) struct WakePlan {
    pub task: Value,
    /// The parent run with its cohort changed, when it changed.
    pub parent_run: Option<Value>,
    /// The queued wake's message, changed to name one more task.
    pub message: Option<Value>,
    /// A wake to send now.
    pub offer: bool,
}

pub(crate) struct Parent<'a> {
    pub thread: &'a Value,
    pub runs: &'a [Value],
    pub messages: &'a [Value],
    pub subagents: &'a [Value],
}

fn delivery_state(state: &str) -> Value {
    json!({ "state": state, "observedByRunId": null })
}

/// `planDelegatedCompletionDelivery`: `task` as stored and `updated` with its
/// result.
pub(crate) fn plan_wake(
    parent: &Parent<'_>,
    parent_run: Option<&Value>,
    task: &Value,
    updated: &Value,
    now: &str,
    new_id: &mut dyn FnMut() -> String,
) -> WakePlan {
    let unchanged = |task: Value| WakePlan {
        task,
        parent_run: None,
        message: None,
        offer: false,
    };
    let with_delivery = |state: &str| {
        let mut task = updated.clone();
        task["completionDelivery"] = delivery_state(state);
        task
    };
    if matches!(
        text(&updated["completionDelivery"], "state"),
        "acknowledged" | "delivered" | "disposed"
    ) {
        return unchanged(updated.clone());
    }
    let open = parent_run.filter(|run| {
        !set(parent.thread, "archivedAt")
            && !set(parent.thread, "deletedAt")
            && run
                .get("delegatedCompletion")
                .is_none_or(|cohort| text(cohort, "disposition") == "open")
    });
    let Some(parent_run) = open else {
        return unchanged(with_delivery("disposed"));
    };
    // A task awaited by the spawning turn relies on that wait; a later result
    // needs another way, once the turn is over.
    if task["completionWake"].as_str().unwrap_or("settled_only") == "settled_only"
        && is_live_run(parent_run)
    {
        return unchanged(updated.clone());
    }
    let cohort = &parent_run["delegatedCompletion"];
    let delivery = cohort
        .get("delivery")
        .filter(|delivery| !delivery.is_null());
    let with_task = |delivery: &Value| {
        let mut ids = delivery["taskIds"].as_array().cloned().unwrap_or_default();
        if !ids.contains(&task["id"]) {
            ids.push(task["id"].clone());
        }
        ids
    };
    let joined = |ids: Vec<Value>| {
        let mut run = parent_run.clone();
        run["delegatedCompletion"]["delivery"]["taskIds"] = Value::Array(ids);
        run
    };
    if let Some(delivery) = delivery {
        let delivery_run = parent
            .messages
            .iter()
            .find(|message| message["id"] == delivery["messageId"])
            .and_then(|message| by_id(parent.runs, text(message, "runId")));
        if let Some(run) = delivery_run {
            if text(run, "status") == "queued" && run["userMessageId"] == delivery["messageId"] {
                let ids = with_task(delivery);
                let tasks: Vec<Value> = parent
                    .subagents
                    .iter()
                    .map(|row| {
                        if row["id"] == updated["id"] {
                            updated.clone()
                        } else {
                            row.clone()
                        }
                    })
                    .collect();
                let message = parent
                    .messages
                    .iter()
                    .find(|message| message["id"] == delivery["messageId"])
                    .map(|message| {
                        let mut message = message.clone();
                        message["text"] = json!(wake_detail(&ids, &tasks));
                        message["delegatedCompletion"] = json!({
                            "parentRunId": parent_run["id"],
                            "generation": delivery["generation"],
                            "taskIds": ids,
                        });
                        message["updatedAt"] = json!(now);
                        message
                    });
                return WakePlan {
                    task: with_delivery("claimed"),
                    parent_run: Some(joined(ids)),
                    message,
                    offer: false,
                };
            }
            // The wake's end reserves the next one; a racing sibling waits.
            return unchanged(with_delivery("pending"));
        }
        return WakePlan {
            task: with_delivery("claimed"),
            parent_run: Some(joined(with_task(delivery))),
            message: None,
            offer: true,
        };
    }
    let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
    let thread_id = text(parent_run, "threadId");
    let message_id = ids::join_id(
        "message",
        &[
            "thread",
            thread_id,
            "ordinal",
            &(parent.messages.len() + 1).to_string(),
            &new_id(),
        ],
    );
    let mut next = if cohort.is_object() {
        cohort.clone()
    } else {
        json!({})
    };
    next["disposition"] = json!("open");
    next["nextGeneration"] = json!(generation + 1);
    next["delivery"] = json!({
        "generation": generation,
        "messageId": message_id,
        "taskIds": [task["id"]],
    });
    let mut run = parent_run.clone();
    run["delegatedCompletion"] = next;
    WakePlan {
        task: with_delivery("claimed"),
        parent_run: Some(run),
        message: None,
        offer: true,
    }
}

/// `delegatedCompletionText`: the queued wake before its results are read in.
pub fn completion_text(task_ids: &Value) -> String {
    let ids: Vec<&Value> = task_ids.as_array().into_iter().flatten().collect();
    match ids.as_slice() {
        [only] => format!(
            "Delegated task finished. Read the result with task_status {}",
            json!({ "taskId": only })
        ),
        _ => format!("Delegated tasks finished. Call task_status once per taskId in {task_ids}"),
    }
}

/// A wake's `message.dispatch`, checked against the cohort it claims: it takes
/// the cohort's tasks and their results, and joins the running turn when every
/// task asked to be woken.
pub(crate) fn admit_wake(
    state: &dyn State,
    env: &Env<'_>,
    command: &Value,
) -> Result<Value, Refusal> {
    let thread_id = text(command, "threadId");
    let requested = &command["delegatedCompletion"];
    if text(command, "createdBy") != "agent"
        || text(command, "creationSource") != "server"
        || text(&command["dispatchMode"], "type") != "queue_after_active"
    {
        return Err(rejected(
            "Delegated completion delivery must be a server-created queued message.",
        ));
    }
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let delivery = by_id(&runs, text(requested, "parentRunId"))
        .map(|run| &run["delegatedCompletion"])
        .filter(|cohort| text(cohort, "disposition") == "open")
        .map(|cohort| &cohort["delivery"])
        .filter(|delivery| {
            delivery.is_object()
                && delivery["generation"] == requested["generation"]
                && delivery["messageId"] == command["messageId"]
        });
    let sent = by_id(&messages, text(command, "messageId")).is_some();
    let Some(delivery) = delivery.filter(|_| !sent || set(command, "steerFollowUpOfRunId")) else {
        return Err(rejected(
            "Delegated completion delivery is no longer dispatchable.",
        ));
    };
    let tasks = state.rows(thread_id, Table::Subagents)?;
    let task_ids = delivery["taskIds"].as_array().cloned().unwrap_or_default();
    let mut admitted = command.clone();
    admitted["delegatedCompletion"] = json!({
        "parentRunId": requested["parentRunId"],
        "generation": delivery["generation"],
        "taskIds": task_ids,
    });
    admitted["text"] = json!(wake_detail(&task_ids, &tasks));
    let always = task_ids.iter().all(|id| {
        id.as_str()
            .and_then(|id| by_id(&tasks, id))
            .is_some_and(|task| text(task, "completionWake") == "always")
    });
    if always
        && !set(command, "steerFollowUpOfRunId")
        && let Some(run) = steerable(state, env, thread_id, &runs, &messages)?
    {
        // A steered wake keeps the turn's model.
        if let Some(target) = by_id(&runs, &run) {
            admitted["modelSelection"] = target["modelSelection"].clone();
        }
        admitted["dispatchMode"] = json!({ "type": "steer_active", "targetRunId": run });
    }
    Ok(admitted)
}

/// The running turn a launch result can join as a steer: only where the agent
/// reports reading it and nothing waits on the person.
pub(crate) fn launch_notice_target(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
) -> Result<Option<String>, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let Some(run_id) = steerable(state, env, thread_id, &runs, &messages)? else {
        return Ok(None);
    };
    let waits = state
        .rows(thread_id, Table::RuntimeRequests)?
        .iter()
        .any(|request| text(request, "status") == "pending")
        || runs
            .iter()
            .any(|run| text(run, "status") == "queued" && flag(run, "queueHeld"));
    let threads = state.rows(thread_id, Table::ProviderThreads)?;
    let session_id = by_id(&runs, &run_id)
        .and_then(|run| by_id(&threads, text(run, "providerThreadId")))
        .map(|thread| text(thread, "providerSessionId"))
        .unwrap_or_default();
    let reports = env
        .live_sessions
        .iter()
        .any(|session| session.id == session_id && session.reports_steer_acceptance);
    Ok((!waits && reports).then_some(run_id))
}

/// The running turn a background result can be steered into without stopping
/// what it does.
pub(crate) fn steerable(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
    runs: &[Value],
    messages: &[Value],
) -> Result<Option<String>, Refusal> {
    let Some(active) = runs.iter().find(|run| text(run, "status") == "running") else {
        return Ok(None);
    };
    let turning = state
        .rows(thread_id, Table::ProviderTurns)?
        .iter()
        .any(|turn| {
            turn["runAttemptId"] == active["activeAttemptId"] && text(turn, "status") == "running"
        });
    let threads = state.rows(thread_id, Table::ProviderThreads)?;
    let session_id = by_id(&threads, text(active, "providerThreadId"))
        .map(|thread| text(thread, "providerSessionId"))
        .unwrap_or_default();
    let prompt = by_id(messages, text(active, "userMessageId"));
    if !turning
        || session_id.is_empty()
        || prompt.is_some_and(is_native_maintenance)
        || !env
            .live_sessions
            .iter()
            .any(|session| session.id == session_id)
    {
        return Ok(None);
    }
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let steers = by_id(&sessions, session_id).is_some_and(|session| {
        let turns = &session["capabilities"]["turns"];
        flag(turns, "supportsActiveSteering") && !flag(turns, "activeSteeringInterruptsTools")
    });
    if !steers || stop_reached_run(state, thread_id, text(active, "id"))? {
        return Ok(None);
    }
    Ok(Some(text(active, "id").to_string()))
}

/// The timeline shows a wake as a notice about its tasks, not as a prompt:
/// `delegatedCompletionNotification`.
pub(crate) fn as_notices(state: &dyn State, plan: &mut Plan) -> Result<(), Refusal> {
    let mut wakes: Vec<(String, Value)> = Vec::new();
    for event in &plan.events {
        if event.event_type == "message.updated" && set(&event.payload, "delegatedCompletion") {
            wakes.push((event.thread_id.clone(), event.payload.clone()));
        }
    }
    for event in &mut plan.events {
        if event.event_type != "turn-item.updated" || text(&event.payload, "type") != "user_message"
        {
            continue;
        }
        let message_id = text(&event.payload, "messageId").to_string();
        let message = match wakes.iter().find(|(_, m)| text(m, "id") == message_id) {
            Some((_, message)) => message.clone(),
            None => {
                let messages = state.rows(&event.thread_id, Table::Messages)?;
                match by_id(&messages, &message_id) {
                    Some(message) if set(message, "delegatedCompletion") => message.clone(),
                    _ => continue,
                }
            }
        };
        let tasks = state.rows(&event.thread_id, Table::Subagents)?;
        let notice = json!({
            "notification": notification(&message["delegatedCompletion"], &tasks),
        });
        event.payload = notification_turn_item(event.payload.take(), &notice);
    }
    Ok(())
}

/// A label on one line, at most 80 units.
pub(crate) fn label(value: Option<&str>) -> Option<String> {
    let line = value?.trim().split('\n').next()?.trim();
    if line.is_empty() {
        return None;
    }
    if line.encode_utf16().count() <= 80 {
        return Some(line.to_string());
    }
    Some(format!("{}…", grapheme_prefix(line, 79)))
}

fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

const OUTCOMES: [&str; 4] = ["failed", "cancelled", "updated", "completed"];

fn group_verb(group: &str, count: usize) -> &'static str {
    match group {
        "failed" => "failed",
        "cancelled" if count == 1 => "was stopped",
        "cancelled" => "were stopped",
        "updated" => "updated",
        _ => "finished",
    }
}

fn notification(completion: &Value, tasks: &[Value]) -> Value {
    let ids: Vec<&str> = completion["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let task = |id: &str| by_id(tasks, id);
    let outcome_of = |id: &str| match task(id).map(|task| text(task, "status")) {
        Some("failed") => "failed",
        Some("cancelled" | "interrupted") => "cancelled",
        Some("completed") => "completed",
        _ => "unknown",
    };
    let label_of = |id: &str| {
        task(id).and_then(|task| {
            let title = task["title"].as_str().map(str::trim).unwrap_or_default();
            label(Some(if title.is_empty() {
                text(task, "prompt")
            } else {
                title
            }))
        })
    };
    let by_run = tasks
        .iter()
        .filter(|task| {
            text(task, "origin") == "app_owned" && task["runId"] == completion["parentRunId"]
        })
        .count();
    let outcomes: Vec<&str> = ids.iter().map(|id| outcome_of(id)).collect();
    let outcome = if outcomes.contains(&"failed") {
        "failed"
    } else if outcomes.contains(&"cancelled") {
        "cancelled"
    } else if !outcomes.is_empty() && outcomes.iter().all(|o| *o == "completed") {
        "completed"
    } else {
        "unknown"
    };
    let verb = match outcome {
        "failed" => "failed",
        "cancelled" => "stopped",
        _ => "finished",
    };
    let group_of = |outcome: &str| {
        if outcome == "unknown" {
            "completed"
        } else {
            OUTCOMES
                .iter()
                .find(|o| **o == outcome)
                .copied()
                .unwrap_or("completed")
        }
    };
    let threads: Vec<Value> = OUTCOMES
        .iter()
        .flat_map(|group| {
            ids.iter()
                .filter(|id| group_of(outcome_of(id)) == *group)
                .filter_map(|id| {
                    let thread = task(id)?["childThreadId"].as_str()?;
                    let mut named = json!({ "threadId": thread });
                    if let Some(title) = label_of(id) {
                        named["title"] = json!(title);
                    }
                    Some(named)
                })
        })
        .collect();
    if let [only] = ids.as_slice() {
        let child = task(only).and_then(|task| task["childThreadId"].as_str());
        let mut source = json!({ "kind": "delegated_task", "taskIds": ids });
        if let Some(child) = child {
            source["childThreadId"] = json!(child);
        }
        let named = label_of(only)
            .map(|label| format!(" \"{label}\""))
            .unwrap_or_default();
        let mut notice = json!({
            "source": source,
            "outcome": outcome,
            "summary": format!("Delegated task{named} {verb}"),
        });
        if child.is_none() && !threads.is_empty() {
            notice["threads"] = json!(threads);
        }
        return notice;
    }
    let groups: Vec<(&str, usize, Vec<String>)> = OUTCOMES
        .iter()
        .filter_map(|group| {
            let members: Vec<&&str> = ids
                .iter()
                .filter(|id| group_of(outcome_of(id)) == *group)
                .collect();
            let labels = members.iter().filter_map(|id| label_of(id)).collect();
            (!members.is_empty()).then_some((*group, members.len(), labels))
        })
        .collect();
    let partial = by_run > ids.len();
    let count = if partial {
        format!("{} of {by_run}", ids.len())
    } else {
        ids.len().to_string()
    };
    let listed = |labels: &[String]| {
        if labels.is_empty() {
            String::new()
        } else {
            labels.join(", ")
        }
    };
    let summary = if groups.len() > 1 {
        let parts: Vec<String> = groups
            .iter()
            .enumerate()
            .map(|(index, (group, n, labels))| {
                let subject = if index == 0 && !partial {
                    if *n == 1 {
                        " delegated task"
                    } else {
                        " delegated tasks"
                    }
                } else {
                    ""
                };
                let named = listed(labels);
                let named = if named.is_empty() {
                    named
                } else {
                    format!(" ({named})")
                };
                format!("{n}{subject} {}{named}", group_verb(group, *n))
            })
            .collect();
        let lead = if partial {
            format!("{count} delegated tasks: ")
        } else {
            String::new()
        };
        format!("{lead}{}", join_names(&parts))
    } else {
        let named = groups
            .first()
            .map(|group| listed(&group.2))
            .unwrap_or_default();
        let named = if named.is_empty() {
            named
        } else {
            format!(": {named}")
        };
        format!("{count} delegated tasks {verb}{named}")
    };
    let mut notice = json!({
        "source": { "kind": "delegated_task", "taskIds": ids },
        "outcome": outcome,
        "summary": summary,
    });
    if !threads.is_empty() {
        notice["threads"] = json!(threads);
    }
    notice
}

/// Writes settled task states and, when no wake is outstanding, reserves one
/// for the tasks still owed: `settleDelegatedCompletionTasks`. True when one
/// was reserved.
fn settle(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread: &Value,
    run: &Value,
    messages: usize,
    tasks: &[Value],
    mut states: Vec<(String, Value)>,
) -> bool {
    let thread_id = text(thread, "id");
    let cohort = run["delegatedCompletion"].clone();
    let state_of = |states: &[(String, Value)], id: &str| {
        states
            .iter()
            .find(|(task, _)| task == id)
            .map(|(_, state)| text(state, "state").to_string())
    };
    let pending: Vec<Value> = tasks
        .iter()
        .filter(|task| {
            text(task, "origin") == "app_owned"
                && task["runId"] == run["id"]
                && matches!(
                    text(task, "status"),
                    "completed" | "failed" | "cancelled" | "interrupted"
                )
                && (text(&task["completionDelivery"], "state") == "pending"
                    || state_of(&states, text(task, "id")).as_deref() == Some("pending"))
        })
        .map(|task| task["id"].clone())
        .collect();
    let reserve = cohort["delivery"].is_null()
        && text(&cohort, "disposition") == "open"
        && !set(thread, "archivedAt")
        && !set(thread, "deletedAt")
        && !pending.is_empty();
    let mut cohort = cohort;
    if reserve {
        let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
        let message_id = ids::join_id(
            "message",
            &[
                "thread",
                thread_id,
                "ordinal",
                &(messages + 1).to_string(),
                &env.ids.uuid_v4(),
            ],
        );
        cohort["delivery"] = json!({
            "generation": generation,
            "messageId": message_id,
            "taskIds": pending,
        });
        cohort["nextGeneration"] = json!(generation + 1);
        for id in pending.iter().filter_map(Value::as_str) {
            states.retain(|(task, _)| task != id);
            states.push((id.to_string(), delivery_state("claimed")));
        }
    }
    let now = env.now_iso();
    for task in tasks {
        let Some((_, state)) = states.iter().find(|(id, _)| task["id"] == id.as_str()) else {
            continue;
        };
        let mut updated = task.clone();
        updated["completionDelivery"] = state.clone();
        updated["updatedAt"] = json!(now);
        let meta = Meta {
            run_id: task["runId"].as_str(),
            node_id: task["id"].as_str(),
            driver: task["driver"].as_str(),
            provider_instance_id: task["providerInstanceId"].as_str(),
        };
        emit.event_at(env, &now, "subagent.updated", thread_id, meta, updated);
    }
    let mut updated = run.clone();
    updated["delegatedCompletion"] = cohort;
    let meta = Meta {
        run_id: run["id"].as_str(),
        node_id: run["rootNodeId"].as_str(),
        provider_instance_id: run["providerInstanceId"].as_str(),
        driver: None,
    };
    emit.event_at(env, &now, "run.updated", thread_id, meta, updated);
    reserve
}

/// What one commit about a wake leaves to do: send the next one.
pub struct Settled {
    pub plan: Plan,
    pub wake: Option<String>,
}

/// `finalizeDelegatedCompletionDelivery`: the run that delivered a wake ended.
pub fn finalise_delivery(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    env: &mut Env<'_>,
) -> Result<Option<Settled>, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let Some(run) = by_id(&runs, run_id) else {
        return Ok(None);
    };
    let Some(owner) = by_id(&messages, text(run, "userMessageId"))
        .map(|message| &message["delegatedCompletion"])
        .filter(|owner| owner.is_object())
    else {
        return Ok(None);
    };
    let Some(parent) = by_id(&runs, text(owner, "parentRunId")) else {
        return Ok(None);
    };
    let delivery = &parent["delegatedCompletion"]["delivery"];
    if delivery["messageId"] != run["userMessageId"]
        || delivery["generation"] != owner["generation"]
    {
        return Ok(None);
    }
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let tasks = state.rows(thread_id, Table::Subagents)?;
    let delivered = if text(run, "status") == "cancelled" {
        "pending"
    } else {
        "delivered"
    };
    let states: Vec<(String, Value)> = tasks
        .iter()
        .filter(|task| {
            text(task, "origin") == "app_owned"
                && task["runId"] == parent["id"]
                && delivery["taskIds"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&task["id"]))
                && text(&task["completionDelivery"], "state") == "claimed"
        })
        .map(|task| (text(task, "id").to_string(), delivery_state(delivered)))
        .collect();
    let mut parent = parent.clone();
    parent["delegatedCompletion"]["delivery"] = Value::Null;
    let mut emit = Emitter::new("");
    let reserved = settle(
        env,
        &mut emit,
        &thread,
        &parent,
        messages.len(),
        &tasks,
        states,
    );
    Ok(Some(Settled {
        wake: reserved.then(|| text(&parent, "id").to_string()),
        plan: emit.finish(),
    }))
}

/// `notification.delivery.accept`: the provider read a wake steered into its
/// turn, so its tasks are delivered and the next wake is reserved.
pub(crate) fn accept(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let message_id = text(command, "messageId");
    let Some(thread) = state.thread(thread_id)? else {
        return Err(rejected(format!("Thread {thread_id} was not found.")));
    };
    if !accept_wake(state, thread_id, &thread, message_id, env, emit)? {
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            thread,
        );
    }
    Ok(())
}

/// `acceptDelegatedCompletionDelivery`: whether `message_id` is the wake its
/// cohort still waits on, whose tasks are then delivered.
pub(crate) fn accept_wake(
    state: &dyn State,
    thread_id: &str,
    thread: &Value,
    message_id: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<bool, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let owner = by_id(&messages, message_id).map(|message| &message["delegatedCompletion"]);
    let parent = owner
        .and_then(|owner| by_id(&runs, text(owner, "parentRunId")))
        .filter(|run| {
            let cohort = &run["delegatedCompletion"];
            text(cohort, "disposition") == "open"
                && cohort["delivery"]["messageId"] == message_id
                && owner.is_some_and(|o| cohort["delivery"]["generation"] == o["generation"])
        });
    let Some(parent) = parent else {
        return Ok(false);
    };
    let tasks = state.rows(thread_id, Table::Subagents)?;
    let live = is_live_run(parent);
    let cohort = &parent["delegatedCompletion"];
    let pending: Vec<Value> = if set(&thread, "archivedAt") || set(&thread, "deletedAt") {
        Vec::new()
    } else {
        tasks
            .iter()
            .filter(|task| {
                text(task, "origin") == "app_owned"
                    && task["runId"] == parent["id"]
                    && text(&task["completionDelivery"], "state") == "pending"
                    && matches!(
                        text(task, "status"),
                        "completed" | "failed" | "cancelled" | "interrupted"
                    )
                    && (!live || text(task, "completionWake") == "always")
            })
            .map(|task| task["id"].clone())
            .collect()
    };
    let now = env.now_iso();
    let accepted = cohort["delivery"]["taskIds"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for task in &tasks {
        let state = if pending.contains(&task["id"]) {
            "claimed"
        } else if accepted.contains(&task["id"])
            && text(&task["completionDelivery"], "state") == "claimed"
        {
            "delivered"
        } else {
            continue;
        };
        let mut updated = task.clone();
        updated["completionDelivery"] = delivery_state(state);
        updated["updatedAt"] = json!(now);
        let meta = Meta {
            run_id: parent["id"].as_str(),
            node_id: task["id"].as_str(),
            driver: task["driver"].as_str(),
            provider_instance_id: task["providerInstanceId"].as_str(),
        };
        emit.event_at(env, &now, "subagent.updated", thread_id, meta, updated);
    }
    let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
    let next = (!pending.is_empty()).then(|| {
        json!({
            "generation": generation,
            "messageId": ids::join_id(
                "message",
                &[
                    "thread",
                    thread_id,
                    "ordinal",
                    &(messages.len() + 1).to_string(),
                    &env.ids.uuid_v4(),
                ],
            ),
            "taskIds": pending,
        })
    });
    let mut updated = parent.clone();
    updated["delegatedCompletion"]["nextGeneration"] =
        json!(generation + i64::from(next.is_some()));
    updated["delegatedCompletion"]["delivery"] = next.unwrap_or_default();
    let meta = Meta::run(text(parent, "id"), text(parent, "providerInstanceId"));
    emit.event_at(env, &now, "run.updated", thread_id, meta, updated);
    Ok(true)
}

/// The wake to send for a parent run's reserved delivery, as
/// `offerDelegatedCompletionDelivery` and `ProviderContinuationService` do:
/// the `message.dispatch` command, when one is owed.
pub fn wake_command(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    env: &mut Env<'_>,
) -> Result<Option<Value>, Refusal> {
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(None);
    };
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&runs, run_id) else {
        return Ok(None);
    };
    let cohort = &run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    let owed = delivery["taskIds"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty());
    let threads = state.rows(thread_id, Table::ProviderThreads)?;
    if text(cohort, "disposition") != "open"
        || !owed
        || set(&thread, "archivedAt")
        || set(&thread, "deletedAt")
        || by_id(
            &state.rows(thread_id, Table::Messages)?,
            text(delivery, "messageId"),
        )
        .is_some()
        || by_id(&threads, text(run, "providerThreadId")).is_none()
    {
        return Ok(None);
    }
    Ok(Some(json!({
        "type": "message.dispatch",
        "commandId": ids::join_id(
            "command",
            &["fixture", "delegated-completion", "dispatch", &env.ids.uuid_v4()],
        ),
        "threadId": thread_id,
        "messageId": delivery["messageId"],
        "text": completion_text(&delivery["taskIds"]),
        "attachments": [],
        "dispatchMode": { "type": "queue_after_active" },
        "createdBy": "agent",
        "creationSource": "server",
        "delegatedCompletion": {
            "parentRunId": run["id"],
            "generation": delivery["generation"],
            "taskIds": delivery["taskIds"],
        },
    })))
}

/// What one ended run leaves to do about wakes steered into it and never read.
#[derive(Default)]
pub struct Reopened {
    pub plans: Vec<Plan>,
    /// Parent runs whose wake is to be sent.
    pub wakes: Vec<String>,
}

/// `reopenUnreadDelegatedSteers`: a provider can queue a steered wake and drop
/// it unread after its tasks were taken as delivered. They are owed again.
/// A Stop drops queued wakes on purpose and starts nothing.
pub fn reopen_unread_wakes(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    env: &mut Env<'_>,
) -> Result<Reopened, Refusal> {
    let mut done = Reopened::default();
    let messages = state.rows(thread_id, Table::Messages)?;
    let wakes: Vec<&Value> = messages
        .iter()
        .filter(|message| {
            text(message, "runId") == run_id
                && text(message, "role") == "user"
                && set(message, "delegatedCompletion")
        })
        .collect();
    if wakes.is_empty() {
        return Ok(done);
    }
    let items = state.rows(thread_id, Table::TurnItems)?;
    let unread: Vec<(&Value, &Value)> = wakes
        .iter()
        .filter_map(|message| {
            let id = ids::user_turn_item(text(message, "id"));
            items
                .iter()
                .find(|item| {
                    text(item, "id") == id
                        && text(item, "runId") == run_id
                        && text(item, "type") == "notification"
                        && matches!(text(item, "status"), "pending" | "cancelled")
                })
                .map(|item| (*message, item))
        })
        .collect();
    if unread.is_empty() || stop_reached_run(state, thread_id, run_id)? {
        return Ok(done);
    }
    let Some(thread) = state.thread(thread_id)? else {
        return Ok(done);
    };
    let runs = state.rows(thread_id, Table::Runs)?;
    let tasks = state.rows(thread_id, Table::Subagents)?;
    let mut parents: Vec<&str> = Vec::new();
    for (message, _) in &unread {
        let parent = text(&message["delegatedCompletion"], "parentRunId");
        if !parents.contains(&parent) {
            parents.push(parent);
        }
    }
    for parent_id in parents {
        let Some(parent) = by_id(&runs, parent_id)
            .filter(|run| text(&run["delegatedCompletion"], "disposition") == "open")
        else {
            continue;
        };
        let current = &parent["delegatedCompletion"]["delivery"]["messageId"];
        let own = || {
            unread.iter().filter(|(message, _)| {
                text(&message["delegatedCompletion"], "parentRunId") == parent_id
            })
        };
        // A wake not taken yet is still the cohort's and is sent again as is.
        if own().any(|(message, _)| message["id"] == *current) {
            done.wakes.push(parent_id.to_string());
        }
        let accepted: Vec<&(&Value, &Value)> = own()
            .filter(|(message, _)| message["id"] != *current)
            .collect();
        if accepted.is_empty() {
            continue;
        }
        let owed: Vec<&Value> = accepted
            .iter()
            .flat_map(|(message, _)| {
                message["delegatedCompletion"]["taskIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .collect();
        let states: Vec<(String, Value)> = tasks
            .iter()
            .filter(|task| {
                text(task, "origin") == "app_owned"
                    && task["runId"] == parent["id"]
                    && owed.contains(&&task["id"])
                    && text(&task["completionDelivery"], "state") == "delivered"
            })
            .map(|task| (text(task, "id").to_string(), delivery_state("pending")))
            .collect();
        let now = env.now_iso();
        let mut emit = Emitter::new("");
        // Interrupted marks a dropped wake as handed on, so it is reopened once.
        for (_, item) in &accepted {
            let mut marked = (*item).clone();
            marked["status"] = json!("interrupted");
            marked["completedAt"] = json!(now);
            marked["updatedAt"] = json!(now);
            let meta = Meta {
                run_id: Some(run_id),
                node_id: item["nodeId"].as_str(),
                provider_instance_id: None,
                driver: None,
            };
            emit.event_at(env, &now, "turn-item.updated", thread_id, meta, marked);
        }
        if !states.is_empty()
            && settle(
                env,
                &mut emit,
                &thread,
                parent,
                messages.len(),
                &tasks,
                states,
            )
        {
            done.wakes.push(parent_id.to_string());
        }
        done.plans.push(emit.finish());
    }
    Ok(done)
}
