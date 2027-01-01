//! The thread calls agents make, as `ThreadManagementService.ts` decides them:
//! which run a message joins or an interrupt stops, and what the caller is told.

use serde_json::{Map, Value, json};

use crate::rules::*;

/// Node's tagged error as the caller sees it.
fn refusal(tag: &str, message: String, fields: Value) -> Value {
    let mut error = json!({ "_tag": tag, "message": message });
    if let (Some(error), Value::Object(fields)) = (error.as_object_mut(), fields) {
        error.extend(fields);
    }
    error
}

pub fn thread_not_found(project_id: &str, thread_id: &str) -> Value {
    refusal(
        "ThreadManagementThreadNotFoundError",
        format!("Thread {thread_id} was not found in project {project_id}."),
        json!({ "projectId": project_id, "threadId": thread_id }),
    )
}

pub fn run_not_found(thread_id: &str, run_id: &str) -> Value {
    refusal(
        "ThreadManagementRunNotFoundError",
        format!("Run {run_id} does not belong to thread {thread_id}."),
        json!({ "threadId": thread_id, "runId": run_id }),
    )
}

/// What could not be read or stored about a thread.
pub fn load_failed(project_id: &str, thread_id: &str, cause: &str) -> Value {
    refusal(
        "ThreadManagementProjectionLoadError",
        format!("Unable to load thread {thread_id} in project {project_id}."),
        json!({ "projectId": project_id, "threadId": thread_id, "cause": cause }),
    )
}

/// A dispatch the orchestrator refused, with its reason.
pub fn dispatch_failed(command: &Value, message: &str) -> Value {
    refusal(
        "OrchestratorDispatchError",
        message.to_string(),
        json!({ "commandId": command["commandId"], "commandType": command["type"] }),
    )
}

fn not_interruptible(thread_id: &str, run_id: &str) -> Value {
    refusal(
        "ThreadManagementThreadNotInterruptibleError",
        format!("Run {run_id} is not currently interruptible."),
        json!({ "threadId": thread_id, "runId": run_id }),
    )
}

pub fn is_terminal_run(run: &Value) -> bool {
    matches!(
        text(run, "status"),
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

fn latest_by_ordinal<'a>(runs: impl Iterator<Item = &'a Value>) -> Option<&'a Value> {
    runs.fold(None, |latest, run| {
        if latest.is_none_or(|held: &Value| int(run, "ordinal") > int(held, "ordinal")) {
            Some(run)
        } else {
            latest
        }
    })
}

/// Steering a queued message cancels its run before it starts and hands the
/// message to the earlier run, which outlives the cancellation.
fn outlived_before_start(run: &Value, runs: &[Value]) -> bool {
    if text(run, "status") != "cancelled" || set(run, "startedAt") {
        return false;
    }
    let Some(cancelled_at) = time_ms(run, "completedAt") else {
        return false;
    };
    runs.iter().any(|earlier| {
        int(earlier, "ordinal") < int(run, "ordinal")
            && text(earlier, "status") != "queued"
            && time_ms(earlier, "completedAt").is_none_or(|ended| ended >= cancelled_at)
    })
}

/// `latestUnheldRun`: the run the thread shows as its latest.
pub fn latest_unheld_run(runs: &[Value]) -> Option<&Value> {
    latest_by_ordinal(runs.iter().filter(|run| {
        !(text(run, "status") == "queued" && flag(run, "queueHeld"))
            && !outlived_before_start(run, runs)
    }))
}

/// A restart cuts a run and continues it as a new one; follows that chain.
pub fn latest_restart_continuation<'a>(runs: &'a [Value], run: &'a Value) -> &'a Value {
    let mut current = run;
    for _ in 0..runs.len() {
        match runs
            .iter()
            .find(|next| next["restartContinuationOfRunId"] == current["id"])
        {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

fn latest_steerable_run<'a>(runs: &'a [Value], turns: &[Value]) -> Option<&'a Value> {
    latest_by_ordinal(runs.iter().filter(|run| {
        text(run, "status") == "running"
            && set(run, "activeAttemptId")
            && turns.iter().any(|turn| {
                turn["runAttemptId"] == run["activeAttemptId"] && text(turn, "status") == "running"
            })
    }))
}

/// `sendToThread` up to its dispatch: the `message.dispatch` command for
/// `input`. `replay` says whether the command already has a receipt.
pub fn send_command(
    input: &Value,
    thread: &Value,
    runs: &[Value],
    provider_turns: &[Value],
    replay: bool,
) -> Result<Value, Value> {
    let thread_id = text(input, "threadId");
    let asked = text(input, "mode");
    let fresh = flag(input, "freshContext");
    let asks_result = set(input, "outputSchema");
    // A fresh send, or one that asks for a result, never joins a running turn.
    let starts_new_turn = fresh || asks_result;
    let mode = if starts_new_turn && matches!(asked, "steer" | "restart") {
        "queue"
    } else {
        asked
    };
    if set(thread, "archivedAt") {
        return Err(refusal(
            "ThreadManagementThreadArchivedError",
            format!("Thread {thread_id} is archived and cannot receive messages."),
            json!({ "threadId": thread_id }),
        ));
    }
    let steerable = (mode != "queue")
        .then(|| latest_steerable_run(runs, provider_turns))
        .flatten();
    let explicit = matches!(mode, "steer" | "restart");
    // A command receipt outlives its target turn. Dispatch validates and replays it.
    if explicit && steerable.is_none() && !replay {
        let verb = if mode == "steer" {
            "steered"
        } else {
            "restarted"
        };
        return Err(refusal(
            "ThreadManagementNoSteerableRunError",
            format!("Thread {thread_id} has no running turn that can be {verb}."),
            json!({ "threadId": thread_id, "mode": mode }),
        ));
    }
    let dispatch_mode = match steerable {
        Some(run) if !starts_new_turn && (explicit || mode == "auto") => json!({
            "type": if mode == "restart" { "restart_active" } else { "steer_active" },
            "targetRunId": run["id"],
        }),
        _ => json!({
            "type": if mode == "queue" || (starts_new_turn && steerable.is_some()) {
                "queue_after_active"
            } else {
                "start_immediately"
            },
        }),
    };
    let mut command = Map::new();
    command.insert("type".into(), json!("message.dispatch"));
    for field in [
        "commandId",
        "threadId",
        "messageId",
        "scheduledTaskId",
        "senderThreadId",
        "linkedSender",
        "text",
        "attachments",
        "modelSelection",
        "outputSchema",
        "createdBy",
        "creationSource",
    ] {
        if let Some(value) = input.get(field).filter(|value| !value.is_null()) {
            command.insert(field.into(), value.clone());
        }
    }
    if fresh {
        command.insert("freshContext".into(), json!(true));
    }
    command.insert("dispatchMode".into(), dispatch_mode);
    if mode == "auto" {
        command.insert("deliveryIntent".into(), json!("auto"));
    }
    if mode == "queue" {
        command.insert("explicitQueue".into(), json!(true));
    }
    Ok(Value::Object(command))
}

/// What a send's caller is told, from the thread as the command left it.
/// `events` are the command's stored events, as `(type, payload)`.
pub fn send_result(
    input: &Value,
    runs: &[Value],
    messages: &[Value],
    turn_items: &[Value],
    events: &[(&str, &Value)],
    sequence: i64,
) -> Result<Value, Value> {
    let thread_id = text(input, "threadId");
    let message_id = text(input, "messageId");
    let missing = || {
        refusal(
            "ThreadManagementDurableRunProjectionError",
            format!(
                "Message {message_id} was accepted on thread {thread_id} without a durable run projection."
            ),
            json!({ "threadId": thread_id, "messageId": message_id }),
        )
    };
    let message = by_id(messages, message_id).ok_or_else(missing)?;
    let run = by_id(runs, text(message, "runId")).ok_or_else(missing)?;
    let item = turn_items
        .iter()
        .find(|item| text(item, "type") == "user_message" && text(item, "messageId") == message_id);
    if item.is_none() && text(run, "status") != "queued" {
        return Err(missing());
    }
    let restart = text(input, "mode") == "restart"
        && !flag(input, "freshContext")
        && !set(input, "outputSchema");
    // A provider without interrupt-and-restart stops the turn and runs the
    // restart as the next one. Read from the command's events, so a replay agrees.
    let restarted_next = restart
        && events.iter().any(|(kind, payload)| {
            *kind == "turn-item.updated"
                && text(payload, "type") == "run_interrupt_request"
                && payload["runId"] != run["id"]
        });
    let intent = item.map(|item| text(item, "inputIntent"));
    let delivery = if restarted_next {
        "restarted"
    } else {
        match intent {
            None | Some("queued_turn") => "queued",
            Some("turn_start") => "started",
            Some(_) if restart => "restarted",
            Some(_) => "steered",
        }
    };
    let mut result = json!({
        "dispatch": { "sequence": sequence },
        "message": message,
        "run": run,
        "turnItem": item,
        "delivery": delivery,
    });
    // Dispatch writes a steer as completed at once; only a provider's later
    // completion is a read.
    if delivery == "steered"
        && let Some(item) = item
    {
        let read = text(item, "status") == "completed"
            && matches!(
                (time_ms(item, "startedAt"), time_ms(item, "completedAt")),
                (Some(started), Some(completed)) if completed > started
            );
        result["read"] = json!(read);
    }
    Ok(result)
}

/// What an interrupt has to do.
pub enum Interrupt {
    /// Nothing to dispatch; this is the answer.
    Answer(Value),
    /// Dispatch the command, then answer with the run it stops.
    Dispatch { command: Value, run: Value },
}

/// `interruptThread`, without `followRestart`.
pub fn interrupt_plan(input: &Value, runs: &[Value]) -> Result<Interrupt, Value> {
    let thread_id = text(input, "threadId");
    let named = input["runId"].as_str();
    let explicit = named.and_then(|id| by_id(runs, id));
    if let Some(id) = named
        && explicit.is_none()
    {
        return Err(run_not_found(thread_id, id));
    }
    if let Some(run) = explicit.filter(|run| is_terminal_run(run)) {
        return Ok(Interrupt::Answer(
            json!({ "type": "already_terminal", "run": run }),
        ));
    }
    if let Some(run) = explicit.filter(|run| text(run, "status") == "queued") {
        return Ok(Interrupt::Dispatch {
            command: json!({
                "type": "queued-run.cancel",
                "commandId": input["commandId"],
                "threadId": thread_id,
                "runId": run["id"],
            }),
            run: run.clone(),
        });
    }
    let Some(active) = latest_by_ordinal(runs.iter().filter(|run| is_active_run(run))) else {
        return match named {
            None => Ok(Interrupt::Answer(json!({ "type": "no_active_run" }))),
            Some(id) => Err(not_interruptible(thread_id, id)),
        };
    };
    if let Some(run) = explicit
        && run["id"] != active["id"]
    {
        return Err(not_interruptible(thread_id, text(run, "id")));
    }
    let mut command = json!({
        "type": "run.interrupt",
        "commandId": input["commandId"],
        "threadId": thread_id,
        "runId": active["id"],
    });
    for field in ["reason", "stoppedBy"] {
        if let Some(value) = input.get(field).filter(|value| !value.is_null()) {
            command[field] = value.clone();
        }
    }
    Ok(Interrupt::Dispatch {
        command,
        run: active.clone(),
    })
}

/// Node's `canonicalJsonDigest` of the question ids a caller was told of:
/// FNV-1a over the JSON's UTF-16 bytes.
pub fn questions_digest(ids: &[String]) -> String {
    let json = json!(ids).to_string();
    let hash = json
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
    format!("{hash:016x}")
}
