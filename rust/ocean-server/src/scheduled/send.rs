//! A scheduled message into a thread that has one already
//! (`ThreadManagementService.sendToThread`), and the steer that sends a waiting
//! copy now.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{Host, store};
use crate::writer::WriterHandle;

#[derive(Debug, Clone)]
pub(crate) struct Outbound {
    pub project_id: String,
    pub command_id: String,
    pub thread_id: String,
    pub message_id: String,
    pub task_id: String,
    pub text: String,
    /// `auto` joins a running turn that can take the text; `queue` waits.
    pub mode: String,
    pub fresh_context: bool,
    pub created_by: String,
    pub creation_source: String,
}

#[derive(Debug)]
pub(crate) enum SendError {
    /// Not in this project, or deleted.
    NotFound,
    Failed(String),
}

enum Target {
    NotFound,
    Archived,
    Unreadable,
    /// The running run that could be steered.
    Ready(Option<String>),
}

/// The running run with a running provider turn, newest first.
fn steerable_run(conn: &Connection, thread_id: &str) -> rusqlite::Result<Option<Value>> {
    let turns = store::records(
        conn,
        "orchestration_v2_projection_provider_turns",
        thread_id,
    )?;
    let mut runs = store::records(conn, "orchestration_v2_projection_runs", thread_id)?;
    runs.retain(|run| {
        run["status"] == "running"
            && run["activeAttemptId"].is_string()
            && turns.iter().any(|turn| {
                turn["runAttemptId"] == run["activeAttemptId"] && turn["status"] == "running"
            })
    });
    runs.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_i64()));
    Ok(runs.into_iter().next())
}

/// Whether the message now waits as its own turn.
fn waits(conn: &Connection, send: &Outbound) -> rusqlite::Result<bool> {
    let items = store::records(
        conn,
        "orchestration_v2_projection_turn_items",
        &send.thread_id,
    )?;
    let item = items.iter().find(|item| {
        item["type"] == "user_message" && item["messageId"] == send.message_id.as_str()
    });
    Ok(item.is_none_or(|item| item["inputIntent"] == "queued_turn"))
}

pub(crate) fn send(
    writer: &WriterHandle,
    host: &dyn Host,
    send: &Outbound,
) -> Result<bool, SendError> {
    let unable = || {
        SendError::Failed(format!(
            "Unable to load thread {} in project {}.",
            send.thread_id, send.project_id
        ))
    };
    let queue = send.mode == "queue";
    let asked = send.clone();
    let target = writer
        .run(move |conn| -> rusqlite::Result<Target> {
            let Some(thread) = store::thread(conn, &asked.thread_id)? else {
                return Ok(Target::Unreadable);
            };
            if thread["projectId"] != asked.project_id.as_str() || !thread["deletedAt"].is_null() {
                return Ok(Target::NotFound);
            }
            if !thread["archivedAt"].is_null() {
                return Ok(Target::Archived);
            }
            let run = if queue {
                None
            } else {
                steerable_run(conn, &asked.thread_id)?
                    .and_then(|run| run["id"].as_str().map(String::from))
            };
            Ok(Target::Ready(run))
        })
        .map_err(|_| unable())?
        .map_err(|_| unable())?;
    let steerable = match target {
        Target::Ready(run) => run,
        Target::NotFound => return Err(SendError::NotFound),
        Target::Unreadable => return Err(unable()),
        Target::Archived => {
            return Err(SendError::Failed(format!(
                "Thread {} is archived and cannot receive messages.",
                send.thread_id
            )));
        }
    };
    // A fresh session never joins a running turn.
    let dispatch_mode = match &steerable {
        Some(run) if !send.fresh_context && send.mode == "auto" => {
            json!({ "type": "steer_active", "targetRunId": run })
        }
        _ if queue || (send.fresh_context && steerable.is_some()) => {
            json!({ "type": "queue_after_active" })
        }
        _ => json!({ "type": "start_immediately" }),
    };
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": send.command_id,
        "threadId": send.thread_id,
        "messageId": send.message_id,
        "scheduledTaskId": send.task_id,
        "text": send.text,
        "attachments": [],
        "dispatchMode": dispatch_mode,
        "createdBy": send.created_by,
        "creationSource": send.creation_source,
    });
    if send.fresh_context {
        command["freshContext"] = json!(true);
    }
    if send.mode == "auto" {
        command["deliveryIntent"] = json!("auto");
    }
    if queue {
        command["explicitQueue"] = json!(true);
    }
    host.dispatch(command).map_err(SendError::Failed)?;
    let asked = send.clone();
    writer
        .run(move |conn| waits(conn, &asked))
        .map_err(|_| unable())?
        .map_err(|_| unable())
}

/// Sends a queued run's message into the running turn instead. `false` leaves
/// it queued.
pub(crate) fn steer_queued(
    writer: &WriterHandle,
    host: &dyn Host,
    thread_id: &str,
    command_id: &str,
    queued_run_id: &str,
) -> bool {
    let thread = thread_id.to_string();
    let found = writer.run(move |conn| -> rusqlite::Result<Option<(Value, Value)>> {
        let Some(run) = steerable_run(conn, &thread)? else {
            return Ok(None);
        };
        let requests = store::records(
            conn,
            "orchestration_v2_projection_runtime_requests",
            &thread,
        )?;
        if requests
            .iter()
            .any(|request| request["status"] == "pending")
        {
            return Ok(None);
        }
        Ok(store::thread(conn, &thread)?.map(|thread| (thread, run)))
    });
    let Ok(Ok(Some((thread, run)))) = found else {
        return false;
    };
    let project = thread["projectId"].as_str().unwrap_or_default();
    let instance = run["providerInstanceId"].as_str().unwrap_or_default();
    if !host.instance_enabled(project, instance) {
        return false;
    }
    // The engine refuses a turn that cannot take the message as it stands.
    let sent = host.dispatch(json!({
        "type": "queued-message.promote-to-steer",
        "commandId": command_id,
        "threadId": thread_id,
        "queuedRunId": queued_run_id,
        "targetRunId": run["id"],
        "unattended": true,
    }));
    if let Err(error) = &sent {
        eprintln!("could not steer a queued scheduled task: {error}");
    }
    sent.is_ok()
}
