//! A delegated child's question wakes its parent, and the wake goes once the
//! question no longer waits, as `DelegatedTaskQuestionReactor.ts`.

use serde_json::{Value, json};

use crate::{
    Env, Refusal, State, delegated_delivery::label, emit::Emitter, plan::Plan, queue::cancel_run,
    rules::*, state::Table,
};

fn wake_message_id(parent_id: &str, request_id: &str) -> String {
    format!("message:delegated-task-question:{parent_id}:{request_id}")
}

fn task_ended(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn pending_question(request: &Value) -> bool {
    text(request, "kind") == "user_input" && text(request, "status") == "pending"
}

/// The message that tells the parent its task asks something.
fn wake(parent_id: &str, task: &Value, request: &Value) -> Value {
    let task_id = text(task, "id");
    let child_id = text(task, "childThreadId");
    let request_id = text(request, "id");
    let key = format!("{parent_id}:{request_id}");
    let title = text(task, "title").trim();
    let named = label(Some(if title.is_empty() {
        text(task, "prompt")
    } else {
        title
    }));
    let situation = if text(&request["responseCapability"], "type") == "message" {
        format!("Delegated task {task_id} asked a question and is still working.")
    } else {
        format!(
            "Delegated task {task_id} is blocked on a question and cannot continue until it is answered."
        )
    };
    let summary = match named {
        Some(named) => format!("Delegated task \"{named}\" has a question"),
        None => "Delegated task has a question".to_string(),
    };
    json!({
        "type": "message.dispatch",
        "commandId": format!("server:delegated-task-question:{key}"),
        "threadId": parent_id,
        "messageId": wake_message_id(parent_id, request_id),
        "text": format!(
            "{situation} Read it with ocean_pending_request action read, threadId {child_id}, and requestId {request_id}. Answer it with action respond when the answer follows from the task or the user's instructions; otherwise ask the user, then answer it. If it is no longer pending, it was answered or dismissed."
        ),
        "notification": {
            "source": { "kind": "delegated_task", "taskIds": [task_id], "childThreadId": child_id },
            "outcome": "updated",
            "summary": summary,
        },
        "attachments": [],
        "dispatchMode": { "type": "queue_after_active" },
        "createdBy": "agent",
        "creationSource": "server",
    })
}

/// Cancels for the wakes of these questions that still wait in the queue.
fn queued_cancels(
    state: &dyn State,
    parent_id: &str,
    request_ids: &[&str],
) -> Result<Vec<Value>, Refusal> {
    let runs = state.rows(parent_id, Table::Runs)?;
    Ok(request_ids
        .iter()
        .filter_map(|request_id| {
            let message_id = wake_message_id(parent_id, request_id);
            let queued = runs.iter().find(|run| {
                text(run, "status") == "queued" && text(run, "userMessageId") == message_id
            })?;
            Some(json!({
                "type": "queued-run.cancel",
                "commandId": format!("server:delegated-task-question-cancel:{parent_id}:{request_id}"),
                "threadId": parent_id,
                "runId": queued["id"],
            }))
        })
        .collect())
}

fn shown(thread: &Value) -> bool {
    !set(thread, "archivedAt") && !set(thread, "deletedAt")
}

/// The commands one stored event calls for. `run_id` is the run it names.
pub fn question_reactions(
    state: &dyn State,
    thread_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: &Value,
) -> Result<Vec<Value>, Refusal> {
    match event_type {
        // A question asked while the parent waited for it is caught up once the
        // parent's turn ends.
        "run.updated" => {
            if !matches!(text(payload, "status"), "completed" | "failed" | "waiting") {
                return Ok(Vec::new());
            }
            let tasks: Vec<Value> = state
                .rows(thread_id, Table::Subagents)?
                .into_iter()
                .filter(|task| {
                    task["runId"] == payload["id"]
                        && matches!(
                            text(task, "status"),
                            "idle" | "pending" | "running" | "waiting"
                        )
                        && text(task, "origin") == "app_owned"
                        && text(task, "completionWake") == "settled_only"
                        && text(&task["completionDelivery"], "state") != "disposed"
                        && set(task, "childThreadId")
                })
                .collect();
            if tasks.is_empty() || !state.thread(thread_id)?.as_ref().is_some_and(shown) {
                return Ok(Vec::new());
            }
            let mut commands = Vec::new();
            for task in &tasks {
                let child_id = text(task, "childThreadId");
                for request in state.rows(child_id, Table::RuntimeRequests)? {
                    if pending_question(&request)
                        && text(&request["responseCapability"], "type") == "live"
                    {
                        commands.push(wake(thread_id, task, &request));
                    }
                }
            }
            Ok(commands)
        }
        // A settled task can no longer use an answer.
        "subagent.updated" => {
            if text(payload, "origin") != "app_owned"
                || !set(payload, "childThreadId")
                || !task_ended(text(payload, "status"))
            {
                return Ok(Vec::new());
            }
            let child_id = text(payload, "childThreadId");
            let questions: Vec<Value> = state
                .rows(child_id, Table::RuntimeRequests)?
                .into_iter()
                .filter(|request| text(request, "kind") == "user_input")
                .collect();
            let Some(child) = state.thread(child_id)? else {
                return Ok(Vec::new());
            };
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            let task_id = text(payload, "id");
            let forked = &child["forkedFrom"];
            let runs = state.rows(child_id, Table::Runs)?;
            let of_task: Vec<&str> = runs
                .iter()
                .filter(|run| {
                    text(run, "delegatedTaskId") == task_id
                        || (!set(run, "delegatedTaskId")
                            && text(forked, "type") == "node"
                            && text(forked, "nodeId") == task_id)
                })
                .map(|run| text(run, "id"))
                .collect();
            let nodes = state.rows(child_id, Table::Nodes)?;
            let asked: Vec<&str> = questions
                .iter()
                .filter(|request| {
                    nodes.iter().any(|node| {
                        node["id"] == request["nodeId"] && of_task.contains(&text(node, "runId"))
                    })
                })
                .map(|request| text(request, "id"))
                .collect();
            queued_cancels(state, text(payload, "threadId"), &asked)
        }
        "runtime-request.updated" => {
            if text(payload, "kind") != "user_input" {
                return Ok(Vec::new());
            }
            let Some(child) = state.thread(thread_id)? else {
                return Ok(Vec::new());
            };
            let Some(parent_id) = opt_text(&child["lineage"], "parentThreadId") else {
                return Ok(Vec::new());
            };
            let request_id = text(payload, "id");
            let requests = state.rows(thread_id, Table::RuntimeRequests)?;
            let stored = by_id(&requests, request_id);
            let Some(request) = stored.filter(|request| {
                pending_question(request) && text(payload, "status") == "pending"
            }) else {
                return queued_cancels(state, parent_id, &[request_id]);
            };
            let runs = state.rows(thread_id, Table::Runs)?;
            let run = run_id
                .and_then(|id| by_id(&runs, id))
                .or_else(|| runs.iter().max_by_key(|run| int(run, "ordinal")));
            let task_id = run
                .and_then(|run| opt_text(run, "delegatedTaskId"))
                .or_else(|| {
                    (text(&child["forkedFrom"], "type") == "node")
                        .then(|| text(&child["forkedFrom"], "nodeId"))
                });
            let tasks = state.rows(parent_id, Table::Subagents)?;
            let Some(task) = tasks.iter().find(|task| {
                text(task, "origin") == "app_owned" && Some(text(task, "id")) == task_id
            }) else {
                return Ok(Vec::new());
            };
            if !state.thread(parent_id)?.as_ref().is_some_and(shown) {
                return Ok(Vec::new());
            }
            // A blocking delegate_task wait delivers the question itself.
            if text(task, "completionWake") == "settled_only"
                && text(&payload["responseCapability"], "type") == "live"
                && state.rows(parent_id, Table::Runs)?.iter().any(|run| {
                    run["id"] == task["runId"]
                        && matches!(text(run, "status"), "preparing" | "starting" | "running")
                })
            {
                return Ok(Vec::new());
            }
            Ok(vec![wake(parent_id, task, request)])
        }
        _ => Ok(Vec::new()),
    }
}

/// `isStaleQuestionWake`: the question this message tells of no longer waits.
pub(crate) fn stale_question_wake(
    state: &dyn State,
    thread_id: &str,
    message_id: &str,
    notification: &Value,
) -> Result<bool, Refusal> {
    let source = &notification["source"];
    if text(source, "kind") != "delegated_task" || text(notification, "outcome") != "updated" {
        return Ok(false);
    }
    let tasks = state.rows(thread_id, Table::Subagents)?;
    // An unknown task gives no evidence the question is obsolete.
    let Some(task) = tasks.iter().find(|task| {
        source["taskIds"]
            .as_array()
            .is_some_and(|ids| ids.contains(&task["id"]))
    }) else {
        return Ok(false);
    };
    if task_ended(text(task, "status")) {
        return Ok(true);
    }
    let Some(child_id) = opt_text(task, "childThreadId") else {
        // The linked task's follower withdraws its wake when the request closes there.
        return Ok(!set(task, "remoteChild"));
    };
    Ok(!state
        .rows(child_id, Table::RuntimeRequests)?
        .iter()
        .any(|request| {
            pending_question(request)
                && message_id == wake_message_id(thread_id, text(request, "id"))
        }))
}

/// `cancelStaleQuestionWakes`: queued wakes whose question is gone leave the
/// queue before it starts.
pub fn stale_question_wakes(
    state: &dyn State,
    thread_id: &str,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let mut messages = None;
    let mut plan = Plan::default();
    for run in runs.iter().filter(|run| text(run, "status") == "queued") {
        if messages.is_none() {
            messages = Some(state.rows(thread_id, Table::Messages)?);
        }
        let Some(message) = messages
            .as_deref()
            .and_then(|messages| by_id(messages, text(run, "userMessageId")))
        else {
            continue;
        };
        if !stale_question_wake(
            state,
            thread_id,
            text(message, "id"),
            &message["notification"],
        )? {
            continue;
        }
        let command_id = format!("command:system:stale-question:{}", text(run, "id"));
        let mut emit = Emitter::new(&command_id);
        cancel_run(state, thread_id, run, env, &mut emit)?;
        let cancelled = emit.finish();
        plan.events.extend(cancelled.events);
        plan.effects.extend(cancelled.effects);
    }
    Ok(plan)
}
