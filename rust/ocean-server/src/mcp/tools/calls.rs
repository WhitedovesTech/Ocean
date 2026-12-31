//! `ocean_thread_send`, `ocean_thread_wait` and `ocean_thread_interrupt`, over
//! the engine's thread calls.

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};

use super::{
    Call,
    context::{
        argument, chat, dispatch, guard_threads, not_found, shell, store, text, unavailable,
    },
    threads::{COMPONENT, thread_link},
};
use crate::mcp::reply::{Failure, Outcome};

pub(super) const NAMES: [&str; 3] = [
    "ocean_thread_send",
    "ocean_thread_wait",
    "ocean_thread_interrupt",
];

const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 45_000;

/// An id a retry with the same key arrives at again, as Node's
/// `stableCommandId` and its message ids.
pub(super) fn stable(call: &Call<'_>, kind: &str, operation: &str, key: &str) -> String {
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    format!(
        "{kind}:mcp:{}:{}:{}",
        part(&call.caller.credential_id),
        part(operation),
        part(key),
    )
}

fn key(arguments: &Value) -> String {
    argument(arguments, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from)
}

/// The thread a call names, which must be there, once the caller's own is.
fn target(call: &Call<'_>, id: &str) -> Result<Value, Failure> {
    super::context::caller(call)?;
    shell(call, id)?
        .filter(|shell| shell["deletedAt"].is_null())
        .map_or_else(
            || Err(not_found(call, id, &format!("Thread {id} was not found."))),
            Ok,
        )
}

/// An engine call's refusal, in the words Node's `threadManagementFailure` and
/// its callers give it.
pub(super) fn refused(error: &Value, doing: &str) -> Failure {
    let message = text(error, "message");
    match text(error, "_tag") {
        "ThreadManagementThreadNotFoundError" => Failure::orchestrator("thread_not_found", message),
        "ThreadManagementRunNotFoundError" => Failure::orchestrator("run_not_found", message),
        "ThreadManagementThreadArchivedError" | "ThreadManagementWorktreeRestoreError" => {
            Failure::orchestrator("thread_not_sendable", message)
        }
        "ThreadManagementNoSteerableRunError" => Failure::orchestrator(
            "thread_not_sendable",
            format!("{message} Send with mode: \"auto\" or \"queue\" to start a new turn there."),
        ),
        "ThreadManagementRunOutputRejectedError"
        | "ThreadManagementProviderInstanceDisabledError" => Failure::invalid(message),
        "ThreadManagementThreadNotInterruptibleError" => {
            Failure::orchestrator("thread_not_interruptible", message)
        }
        "OrchestratorDispatchError" => Failure::failed(format!("Unable to {doing}: {message}")),
        _ => Failure::failed(message),
    }
}

/// `assertSendableThread`: a subagent its provider runs takes no message.
pub(super) fn sendable(call: &Call<'_>, thread: &Value, id: &str) -> Result<(), Failure> {
    if thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider"
    {
        let parent = thread["lineage"]["parentThreadId"].as_str();
        let next = match parent {
            Some(parent) if parent == call.caller.thread_id => {
                " It is your own subagent: use your provider's subagent tool if it can still reach it."
                    .to_string()
            }
            Some(parent) => format!(" To change its work, message its parent thread {parent}."),
            None => String::new(),
        };
        return Err(Failure::orchestrator(
            "thread_not_sendable",
            format!(
                "Nothing was sent: thread {id} is a subagent its provider runs, so it is read-only. Do not send to it again. ocean_thread_read shows its work.{next}"
            ),
        ));
    }
    Ok(())
}

async fn send(call: &Call<'_>, arguments: &Value) -> Outcome {
    let id = argument(arguments, "threadId").unwrap_or_default();
    guard_threads(call, &[Some(id)])?;
    let thread = target(call, id)?;
    sendable(call, &thread, id)?;
    if !arguments["outputSchema"].is_null() {
        return Err(Failure::invalid(
            "Ocean cannot do this yet: a message with outputSchema. Nothing was sent.",
        ));
    }
    let key = key(arguments);
    let command_id = stable(call, "command", "thread-send", &key);
    let message_id = stable(call, "message", "thread-send", &key);
    let message = argument(arguments, "message").unwrap_or_default();
    let mut input = json!({
        "projectId": thread["projectId"],
        "commandId": command_id,
        "threadId": id,
        "senderThreadId": call.caller.thread_id,
        "messageId": message_id,
        "text": message,
        "attachments": [],
        "mode": argument(arguments, "mode").unwrap_or("auto"),
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    if arguments["freshContext"] == true {
        input["freshContext"] = json!(true);
    }
    let engine = &chat(call)?.engine;
    let replay = engine.has_receipt(&command_id);
    let sent = engine
        .send_to_thread(input)
        .await
        .map_err(|error| refused(&error, &format!("send to thread {id}")))?;
    // The key alone names the send, so a replay under it would drop a
    // different message unseen.
    if replay && sent["message"]["text"] != message {
        return Err(Failure::invalid(format!(
            "clientRequestId {key} was already used for a different message, so this message was not sent. Use a new clientRequestId."
        )));
    }
    let mut result = json!({
        "threadId": id,
        "link": thread_link(&call.mcp.environment_id, id, text(&thread, "title")),
        "messageId": message_id,
        "runId": sent["run"]["id"],
        "status": sent["run"]["status"],
        "delivery": sent["delivery"],
    });
    for (from, to) in [
        (&sent["run"]["delegatedTaskId"], "taskId"),
        (&sent["read"], "read"),
    ] {
        if !from.is_null() {
            result[to] = from.clone();
        }
    }
    Ok(result)
}

/// `runOutcome`: a turn that ended with work it was awaiting cut off by a
/// restart reads as interrupted.
pub(super) fn outcome(run: &Value) -> Value {
    let ended = matches!(run["status"].as_str(), Some("completed" | "cancelled"));
    let lost = run["restartCancelledBackgroundWork"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|work| {
            work["awaited"] == true || (work["kind"] != "monitor" && work["kind"] != "shell")
        });
    if ended && lost {
        json!("interrupted")
    } else {
        run["status"].clone()
    }
}

fn timeout(arguments: &Value) -> Result<u64, Failure> {
    let Some(asked) = arguments["timeoutMs"].as_f64() else {
        return Ok(DEFAULT_WAIT_MS);
    };
    if asked < 1.0 {
        return Err(Failure::invalid(format!(
            "timeoutMs ({asked}) must be between 1 and {MAX_WAIT_MS} ms for ocean_thread_wait (default {DEFAULT_WAIT_MS})."
        )));
    }
    if asked > MAX_WAIT_MS as f64 {
        return Err(Failure::invalid(format!(
            "timeoutMs ({asked}) exceeds the {MAX_WAIT_MS} ms maximum for ocean_thread_wait. Pass timeoutMs <= {MAX_WAIT_MS} (default {DEFAULT_WAIT_MS}) and call again on timeout."
        )));
    }
    Ok(asked as u64)
}

const RUNNING_TASK_NEXT: &str = "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left.";

/// Whether the caller delegated the thread's work and will be woken when it
/// ends. A child waiting on a question or approval needs an answer, not a wake.
fn wakes(call: &Call<'_>, thread: &Value, run: &Value) -> Result<bool, Failure> {
    let followup = run["delegatedTaskId"].as_str();
    let forked = &thread["forkedFrom"];
    let Some(task_id) = followup.or_else(|| {
        (forked["type"] == "node")
            .then(|| forked["nodeId"].as_str())
            .flatten()
    }) else {
        return Ok(false);
    };
    let records = |id: &str| -> Result<Value, Failure> {
        store(call)?
            .read_thread_snapshot(id)
            .ok()
            .flatten()
            .map(|(_, records)| records)
            .ok_or_else(unavailable)
    };
    let list = |records: &Value, key: &str| records[key].as_array().cloned().unwrap_or_default();
    let owned = list(&records(&call.caller.thread_id)?, "subagents")
        .iter()
        .any(|task| {
            task["id"] == task_id
                && task["origin"] == "app_owned"
                && task["childThreadId"] == thread["id"]
                && task["completionDelivery"]["state"] != "disposed"
                && (followup.is_some() || task["result"].is_null())
        });
    Ok(owned
        && !list(&records(text(thread, "id"))?, "runtimeRequests")
            .iter()
            .any(|request| {
                request["status"] == "pending" && request["responseCapability"]["type"] == "live"
            }))
}

async fn wait(call: &Call<'_>, arguments: &Value) -> Outcome {
    let id = argument(arguments, "threadId").unwrap_or_default();
    let thread = target(call, id)?;
    let mut input = json!({
        "projectId": thread["projectId"],
        "threadId": id,
        "timeoutMs": timeout(arguments)?,
    });
    if let Some(run) = argument(arguments, "runId") {
        input["runId"] = json!(run);
    }
    for flag in ["untilDelegatedWorkSettled", "untilOutput"] {
        if arguments[flag] == true {
            input[flag] = json!(true);
        }
    }
    let waited = chat(call)?
        .engine
        .wait_for_thread(input)
        .await
        .map_err(|error| refused(&error, &format!("wait for thread {id}")))?;
    let run = &waited["run"];
    let mut result = json!({
        "threadId": id,
        "runId": run["id"],
        "status": if run.is_null() { json!("idle") } else { outcome(run) },
        "timedOut": waited["timedOut"],
    });
    if let Some(questions) = waited.get("pendingQuestionRequestIds") {
        result["pendingQuestionRequestIds"] = questions.clone();
    }
    if let Some(answer) = waited.get("resultRun").filter(|run| !run.is_null()) {
        result["resultRun"] = json!({ "runId": answer["id"], "status": outcome(answer) });
    }
    if let Some(output) = run["output"].get("value") {
        result["output"] = output.clone();
    }
    if waited["timedOut"] == true && result["status"] != "waiting" && wakes(call, &thread, run)? {
        result["next"] = json!(RUNNING_TASK_NEXT);
    }
    Ok(result)
}

fn interrupt(call: &Call<'_>, arguments: &Value) -> Outcome {
    let id = argument(arguments, "threadId").unwrap_or_default();
    guard_threads(call, &[Some(id)])?;
    let thread = target(call, id)?;
    let key = key(arguments);
    let reason = match arguments["reason"].as_str() {
        Some(reason) => format!("Stopped by an agent: {reason}"),
        None => "Stopped by an agent".to_string(),
    };
    let stopped_by = json!({ "threadId": call.caller.thread_id });
    let answer =
        |run: Value, status: Value| Ok(json!({ "threadId": id, "runId": run, "status": status }));
    if arguments["stop"] == true {
        let command = json!({
            "type": "thread.stop",
            "commandId": stable(call, "command", "thread-stop", &key),
            "threadId": id,
            // Descendants are stopped below, under the same mode limit.
            "stopDelegatedTasks": false,
            "reason": reason,
            "stoppedBy": stopped_by,
        });
        let command_id = text(&command, "commandId").to_string();
        let stop_failed = || Failure::failed(format!("Unable to stop thread {id}."));
        dispatch(call, command).map_err(|_| stop_failed())?;
        // A retry with the same key repeats only the stops that failed.
        chat(call)?
            .engine
            .stop_delegated_tasks(json!({
                "threadId": id,
                "commandId": command_id,
                "reason": reason,
                "stoppedBy": stopped_by,
            }))
            .map_err(|_| stop_failed())?;
        // The run this stop interrupted, from its own events, so a retry
        // reports the same one.
        let run = chat(call)?
            .writer
            .run(move |conn| {
                conn.query_row(
                    "SELECT json_extract(payload_json,
                              CASE event_type WHEN 'run.updated' THEN '$.id' ELSE '$.runId' END)
                     FROM orchestration_events
                     WHERE command_id = ?1 AND (
                       (event_type = 'run.updated'
                        AND json_extract(payload_json, '$.status') = 'interrupted')
                       OR (event_type = 'turn-item.updated'
                        AND json_extract(payload_json, '$.type') = 'run_interrupt_request'
                        AND json_extract(payload_json, '$.providerTurnId') IS NOT NULL))
                     ORDER BY sequence LIMIT 1",
                    [command_id],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .ok()
            .and_then(Result::ok)
            .flatten();
        let status = json!(if run.is_some() {
            "interrupt_requested"
        } else {
            "no_active_run"
        });
        return answer(json!(run), status);
    }
    let mut input = json!({
        "projectId": thread["projectId"],
        "commandId": stable(call, "command", "thread-interrupt", &key),
        "threadId": id,
        "reason": reason,
        "stoppedBy": stopped_by,
    });
    if let Some(run) = argument(arguments, "runId") {
        input["runId"] = json!(run);
    }
    let interrupted = chat(call)?
        .engine
        .interrupt_thread(input)
        .map_err(|error| refused(&error, &format!("interrupt thread {id}")))?;
    let run = &interrupted["run"];
    match interrupted["type"].as_str() {
        Some("no_active_run") => answer(Value::Null, json!("no_active_run")),
        Some("already_terminal") => answer(run["id"].clone(), run["status"].clone()),
        _ => answer(run["id"].clone(), json!("interrupt_requested")),
    }
}

pub(super) async fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    match name {
        "ocean_thread_send" => send(call, arguments).await,
        "ocean_thread_wait" => wait(call, arguments).await,
        _ => interrupt(call, arguments),
    }
}
