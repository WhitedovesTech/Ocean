//! The calls agents' tools make about a task they delegated: reading it,
//! waiting for it and stopping it, as `OrchestratorMcpService.ts`.

use std::time::Duration;

use ocean_orchestrator::{State, delegated_stop, ids::join_id, state::Table, task_result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use super::{Effect, Engine, Inner, text};
use crate::{auth::random_uuid_v4, orchestrator::SqlState};

const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 45_000;
const MAX_LISTED_TASKS: usize = 10;

fn failure(code: &str, message: String) -> Value {
    json!({ "_tag": "OrchestratorMcpFailure", "code": code, "message": message })
}

fn read_failed(thread_id: &str, error: impl std::fmt::Display) -> Value {
    failure(
        "orchestration_error",
        format!("Unable to read thread {thread_id}: {error}"),
    )
}

/// The thread that delegated a task.
fn task_owner(reader: &Connection, task_id: &str) -> rusqlite::Result<Option<String>> {
    reader
        .query_row(
            "SELECT thread_id FROM orchestration_v2_projection_subagents
             WHERE subagent_id = ?1 AND origin = 'app_owned'",
            [task_id],
            |row| row.get(0),
        )
        .optional()
}

/// A user may have raised a child above its parent's modes; an agent may not
/// stop what it could not start.
fn assert_stoppable(state: &SqlState<'_>, parent: &Value, thread_id: &str) -> Result<(), Value> {
    let load = |error| read_failed(thread_id, error);
    let rank = |mode: &Value| match mode.as_str() {
        Some("approval-required") => 0,
        Some("auto-accept-edits") => 1,
        Some("auto") => 2,
        _ => 3,
    };
    let above = |kind: &str, mode: &Value| {
        let code = format!("{kind}_mode_escalation_denied");
        let parent_mode = text(parent, &format!("{kind}Mode"));
        let mode = mode.as_str().unwrap_or_default();
        let message =
            format!("Child {kind} mode {mode} is broader than parent mode {parent_mode}.");
        failure(&code, message)
    };
    if let Some(thread) = state.thread(thread_id).map_err(load)?
        && thread["deletedAt"].is_null()
    {
        if rank(&thread["runtimeMode"]) > rank(&parent["runtimeMode"]) {
            return Err(above("runtime", &thread["runtimeMode"]));
        }
        if thread["interactionMode"] != "plan" && parent["interactionMode"] == "plan" {
            return Err(above("interaction", &thread["interactionMode"]));
        }
    }
    for task in state.rows(thread_id, Table::Subagents).map_err(load)? {
        if task["origin"] == "app_owned"
            && let Some(child) = task["childThreadId"].as_str()
        {
            assert_stoppable(state, parent, child)?;
        }
    }
    Ok(())
}

/// Whether a child's run is the task's: an answer to the open original task's
/// question starts one without a task id.
fn is_task_run(current: &Value, task_id: &str, run: &Value) -> bool {
    run["delegatedTaskId"] == task_id
        || run["id"] == current["childRunId"]
        || (!matches!(
            text(current, "status"),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) && run["delegatedTaskId"].is_null()
            && text(run, "userMessageId").starts_with("async-answer:"))
}

/// Node's `endsTaskWait`: nothing more comes without the parent acting.
fn ends_wait(result: &Value) -> bool {
    result["hasPendingQuestion"] == true
        || !result["pendingApproval"].is_null()
        || matches!(
            text(result, "status"),
            "completed" | "failed" | "cancelled" | "interrupted"
        )
}

impl Engine {
    /// Node's `readTask`: where the task `taskId` of `parentThreadId` stands.
    /// With `acknowledge`, an ended task is marked seen by the parent's running
    /// turn of `providerInstanceId`, so it is not woken for it again. The result
    /// has `childThreadTitle` where Node's has `link`.
    pub async fn task_result(&self, input: Value) -> Result<Value, Value> {
        self.read_task(
            &input,
            input["waitTimedOut"] == true,
            input["acknowledge"] == true,
        )
    }

    /// `awaitTask` up to its answer: waits until the task ends, asks something or
    /// wants an approval. The caller then dispatches the wake policy when the
    /// answer's status is not an ended one, also when the wait is dropped.
    pub async fn wait_for_task(&self, input: Value) -> Result<Value, Value> {
        let timeout = input["timeoutMs"]
            .as_u64()
            .unwrap_or(DEFAULT_WAIT_MS)
            .clamp(1, MAX_WAIT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        // Subscribed before the first read, so no commit is missed between them.
        let mut commits = self.inner.writer.subscribe_commits();
        let parent = text(&input, "parentThreadId").to_string();
        let task_id = text(&input, "taskId").to_string();
        let mut result = self.read_task(&input, false, true)?;
        while !ends_wait(&result) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(notice) = tokio::time::timeout(remaining, commits.recv()).await else {
                return self.read_task(&input, true, true);
            };
            let child = result["childThreadId"].as_str().unwrap_or_default();
            let relevant = match notice {
                Ok(notice) => notice.events.iter().any(|stored| {
                    let event = &stored.event;
                    if event.thread_id == child {
                        matches!(
                            event.event_type.as_str(),
                            "run.updated"
                                | "subagent.updated"
                                | "provider-thread.updated"
                                | "runtime-request.updated"
                        )
                    } else {
                        event.thread_id == parent
                            && event.event_type == "subagent.updated"
                            && event.payload["id"] == task_id.as_str()
                    }
                }),
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return self.read_task(&input, true, true),
            };
            if relevant {
                result = self.read_task(&input, false, true)?;
            }
        }
        Ok(result)
    }

    /// Whether the child still owes the parent a result of the task.
    pub fn delegated_task_result_pending(
        &self,
        child_thread_id: &str,
        task_id: Option<&str>,
    ) -> Result<bool, Value> {
        let reader = self.inner.reader();
        task_result::result_pending(&SqlState(&reader), child_thread_id, task_id)
            .map_err(|error| read_failed(child_thread_id, error))
    }

    fn read_task(
        &self,
        input: &Value,
        wait_timed_out: bool,
        acknowledge: bool,
    ) -> Result<Value, Value> {
        let parent = text(input, "parentThreadId");
        let task_id = text(input, "taskId");
        let load = |error: String| read_failed(parent, error);
        let reader = self.inner.reader();
        let state = SqlState(&reader);
        let tasks = state
            .rows(parent, Table::Subagents)
            .map_err(|error| load(error.to_string()))?;
        let task = tasks
            .iter()
            .find(|task| {
                task["id"] == task_id && task["origin"] == "app_owned" && task["threadId"] == parent
            })
            .filter(|task| !task["childThreadId"].is_null() || !task["remoteChild"].is_null());
        let Some(task) = task else {
            return Err(self.task_not_found(&reader, parent, task_id, &tasks));
        };
        if task["childThreadId"].is_null() {
            return Err(failure(
                "orchestration_error",
                format!(
                    "Delegated task {task_id} runs in a linked environment, which this server cannot read yet."
                ),
            ));
        }
        let result = task_result::task_result(&state, task, wait_timed_out)
            .map_err(|error| load(error.to_string()))?;
        let delivery = text(&task["completionDelivery"], "state");
        if acknowledge
            && matches!(
                text(&result, "status"),
                "completed" | "failed" | "cancelled" | "interrupted"
            )
            && !matches!(delivery, "acknowledged" | "disposed")
        {
            let runs = state
                .rows(parent, Table::Runs)
                .map_err(|error| load(error.to_string()))?;
            let observing = runs
                .iter()
                .filter(|run| {
                    run["providerInstanceId"] == input["providerInstanceId"]
                        && matches!(
                            text(run, "status"),
                            "preparing" | "starting" | "running" | "waiting"
                        )
                })
                .max_by_key(|run| run["ordinal"].as_i64())
                .map(|run| run["id"].clone());
            drop(reader);
            let command_id = match input["acknowledgeCommandId"].as_str() {
                Some(id) => id.to_string(),
                None => format!(
                    "command:task-status-acknowledge:{}",
                    random_uuid_v4().map_err(|error| load(error.to_string()))?
                ),
            };
            self.dispatch(json!({
                "type": "delegated_task.completion-delivery.acknowledge",
                "commandId": command_id,
                "parentThreadId": parent,
                "taskId": task_id,
                "observedByRunId": observing,
            }))
            .map_err(|error| {
                failure(
                    "orchestration_error",
                    format!("Unable to acknowledge delegated task {task_id}: {error}"),
                )
            })?;
        }
        Ok(result)
    }

    fn task_not_found(
        &self,
        reader: &Connection,
        parent: &str,
        task_id: &str,
        tasks: &[Value],
    ) -> Value {
        let runs = SqlState(reader)
            .rows(parent, Table::Runs)
            .unwrap_or_default();
        // Node's unsettled tasks: still running, a result still owed, or
        // started by a turn that still runs.
        let unsettled = |task: &Value| {
            !matches!(
                text(task, "status"),
                "completed" | "failed" | "cancelled" | "interrupted"
            ) || !matches!(
                text(&task["completionDelivery"], "state"),
                "acknowledged" | "delivered" | "disposed"
            ) || runs.iter().any(|run| {
                run["id"] == task["runId"]
                    && matches!(
                        text(run, "status"),
                        "queued" | "preparing" | "starting" | "running" | "waiting"
                    )
            })
        };
        match task_owner(reader, task_id) {
            Err(error) => return read_failed(parent, error),
            Ok(Some(owner)) if owner != parent => {
                return failure(
                    "task_not_found",
                    format!(
                        "Delegated task {task_id} belongs to thread {owner}, not thread {parent}. \
                         Only the thread that delegated a task can check or cancel it."
                    ),
                );
            }
            Ok(_) => {}
        }
        let open: Vec<&Value> = tasks
            .iter()
            .filter(|task| {
                task["origin"] == "app_owned"
                    && (!task["childThreadId"].is_null() || !task["remoteChild"].is_null())
                    && unsettled(task)
            })
            .collect();
        let listed: Vec<String> = open
            .iter()
            .take(MAX_LISTED_TASKS)
            .map(|task| match task["title"].as_str() {
                Some(title) if !title.is_empty() => format!("{} ({title})", text(task, "id")),
                _ => text(task, "id").to_string(),
            })
            .collect();
        let known = if open.is_empty() {
            "This thread has no open delegated tasks.".to_string()
        } else {
            let more = open.len().saturating_sub(MAX_LISTED_TASKS);
            let more = if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            };
            format!(
                "Open delegated tasks on this thread: {}{more}.",
                listed.join(", ")
            )
        };
        failure(
            "task_not_found",
            format!("No delegated task with id {task_id} exists on thread {parent}. {known}"),
        )
    }

    /// `stopDelegatedTasks`: stops every delegated task under the thread, and
    /// theirs. Input `{threadId, commandId, reason?, stoppedBy?}`. A task that
    /// could not be stopped does not keep the others running.
    pub fn stop_delegated_tasks(&self, input: Value) -> Result<(), Value> {
        self.inner.stop_delegated_tasks(input)
    }

    /// `task_cancel`: stops the task's child and every task under it, drops the
    /// child's queued turns for it and wakes nobody. Input `{parentThreadId,
    /// taskId, providerInstanceId, reason?, requestNamespace, requestKey}`, the
    /// last two for the command ids. Result `{taskId, status}`.
    pub fn cancel_task(&self, input: Value) -> Result<Value, Value> {
        let parent = text(&input, "parentThreadId");
        let task_id = text(&input, "taskId");
        let current = self.read_task(&input, false, false)?;
        let child = text(&current, "childThreadId");
        let command_id = |operation: &str| {
            join_id(
                "command:mcp",
                &[
                    text(&input, "requestNamespace"),
                    operation,
                    text(&input, "requestKey"),
                ],
            )
        };
        let task = {
            let reader = self.inner.reader();
            let state = SqlState(&reader);
            let thread = state
                .thread(parent)
                .map_err(|error| read_failed(parent, error))?
                .unwrap_or_default();
            // All of them are checked before anything is stopped.
            assert_stoppable(&state, &thread, child)?;
            state
                .rows(parent, Table::Subagents)
                .map_err(|error| read_failed(parent, error))?
                .into_iter()
                .find(|task| task["id"] == task_id && task["origin"] == "app_owned")
                .unwrap_or_default()
        };
        let reason = match input["reason"].as_str() {
            Some(reason) => format!("Stopped by an agent: {reason}"),
            None => "Stopped by an agent".to_string(),
        };
        let dispose = || {
            if task["completionDelivery"]["state"] == "disposed" {
                return Ok(());
            }
            self.dispatch(json!({
                "type": "delegated_task.completion-delivery.dispose",
                "commandId": command_id("cancel-task-completion-delivery"),
                "parentThreadId": parent,
                "taskId": task_id,
            }))
            .map(drop)
            .map_err(|error| {
                failure(
                    "orchestration_error",
                    format!(
                        "Unable to dispose delegated task {task_id} completion delivery: {error}"
                    ),
                )
            })
        };
        let stop_child = || {
            let command = json!({
                "type": "thread.stop",
                "commandId": command_id("cancel-task"),
                "threadId": child,
                "stopDelegatedTasks": false,
                "reason": reason,
                "stoppedBy": { "threadId": parent },
            });
            self.cancel_delegated_task(parent, task_id, command)
                .and_then(|()| self.cancel_queued(&input, &current, &command_id))
                .map_err(|error| {
                    failure(
                        "task_not_cancellable",
                        format!(
                            "Unable to stop delegated task {task_id}: {}",
                            text(&error, "message")
                        ),
                    )
                })
        };
        // A follow-up that lost its child run stays running on the parent.
        let cancel_orphan = || {
            let Some(run_id) = task["runId"]
                .as_str()
                .filter(|_| matches!(text(&task, "status"), "pending" | "running" | "waiting"))
            else {
                return Ok::<bool, Value>(false);
            };
            self.dispatch(json!({
                "type": "subagent.stop",
                "commandId": command_id("cancel-task-orphan"),
                "threadId": parent,
                "runId": run_id,
                "subagentId": task_id,
            }))
            .map_err(|error| failure("orchestration_error", error.to_string()))?;
            let tasks = SqlState(&self.inner.reader())
                .rows(parent, Table::Subagents)
                .map_err(|error| read_failed(parent, error))?;
            Ok(tasks
                .iter()
                .any(|task| task["id"] == task_id && task["status"] == "cancelled"))
        };
        let answer = |status: &str| json!({ "taskId": task_id, "status": status });
        let status = text(&current, "status");
        if matches!(status, "completed" | "failed" | "cancelled" | "interrupted") {
            // The child can still run work for another turn, so it is stopped either way.
            stop_child()?;
            let cancelled = cancel_orphan()?;
            dispose()?;
            return Ok(answer(if cancelled { "cancelled" } else { status }));
        }
        let runs = SqlState(&self.inner.reader())
            .rows(child, Table::Runs)
            .map_err(|error| read_failed(child, error))?;
        let busy = current["hasPendingQuestion"] == true
            || current["workState"] == "waiting_for_children"
            || runs.iter().any(|run| {
                matches!(
                    text(run, "status"),
                    "preparing" | "starting" | "running" | "waiting"
                ) || (text(run, "status") == "queued" && is_task_run(&current, task_id, run))
            });
        if !busy {
            if cancel_orphan()? {
                return Ok(answer("cancelled"));
            }
            return Err(failure(
                "task_not_cancellable",
                format!("Delegated task {task_id} has no interruptible child run."),
            ));
        }
        stop_child()?;
        if let Err(error) = dispose() {
            eprintln!("{}", text(&error, "message"));
        }
        Ok(answer("cancel_requested"))
    }

    /// `cancelDelegatedTask`: stops the child's descendants, then the child, and
    /// records with that Stop that the task was cancelled.
    fn cancel_delegated_task(
        &self,
        parent: &str,
        task_id: &str,
        command: Value,
    ) -> Result<(), Value> {
        let child = text(&command, "threadId");
        let unsettled =
            delegated_stop::task_unsettled(&SqlState(&self.inner.reader()), child, task_id)
                .map_err(|error| read_failed(child, error))?;
        self.inner.stop_delegated_tasks(command.clone())?;
        let cancel = json!({
            "parentThreadId": parent,
            "taskId": task_id,
            "childThreadId": child,
            "unsettled": unsettled,
        });
        self.inner
            .dispatch_cancelling(command.clone(), Some(cancel))
            .map_err(|error| failure("orchestration_error", error.to_string()))?;
        self.inner.finalise_delegated(child)
    }

    /// Stop keeps the queue for Resume; a cancelled task's turns go too,
    /// including the parent's follow-ups and held ones.
    fn cancel_queued(
        &self,
        input: &Value,
        current: &Value,
        command_id: &dyn Fn(&str) -> String,
    ) -> Result<(), Value> {
        let child = text(current, "childThreadId");
        let reader = self.inner.reader();
        let state = SqlState(&reader);
        let runs = state
            .rows(child, Table::Runs)
            .map_err(|error| read_failed(child, error))?;
        let messages = state
            .rows(child, Table::Messages)
            .map_err(|error| read_failed(child, error))?;
        drop(reader);
        let sent_by_parent = |id: &Value| {
            messages.iter().any(|message| {
                message["id"] == *id && message["senderThreadId"] == input["parentThreadId"]
            })
        };
        for run in runs.iter().filter(|run| {
            text(run, "status") == "queued"
                && (is_task_run(current, text(input, "taskId"), run)
                    || sent_by_parent(&run["userMessageId"]))
        }) {
            let run_id = text(run, "id");
            self.dispatch(json!({
                "type": "queued-run.cancel",
                "commandId": command_id(&format!("cancel-task-queued-run:{run_id}")),
                "threadId": child,
                "runId": run_id,
            }))
            .map_err(|error| failure("orchestration_error", error.to_string()))?;
        }
        Ok(())
    }
}

impl Inner {
    fn stop_delegated_tasks(&self, input: Value) -> Result<(), Value> {
        let parent = text(&input, "threadId");
        let tasks = SqlState(&self.reader())
            .rows(parent, Table::Subagents)
            .map_err(|error| read_failed(parent, error))?;
        let children = || {
            tasks
                .iter()
                .filter(|task| task["origin"] == "app_owned" && !task["childThreadId"].is_null())
        };
        let mut failed = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        for task in children() {
            let child = text(task, "childThreadId");
            // Follow-up tasks reuse a child thread; walk its subtree only once.
            if seen.contains(&child) {
                continue;
            }
            seen.push(child);
            let active = children().any(|other| {
                other["childThreadId"] == child
                    && matches!(text(other, "status"), "pending" | "running" | "waiting")
            });
            if let Err(error) = self.stop_child(&input, child, active) {
                failed.push(error);
            }
        }
        failed.into_iter().next().map_or(Ok(()), Err)
    }

    fn stop_child(&self, input: &Value, child: &str, active: bool) -> Result<(), Value> {
        let (stop, nested) = {
            let reader = self.reader();
            let state = SqlState(&reader);
            let stop = active
                || delegated_stop::child_needs_stop(&state, child)
                    .map_err(|error| read_failed(child, error))?;
            let nested = state
                .rows(child, Table::Subagents)
                .map_err(|error| read_failed(child, error))?
                .iter()
                .any(|task| task["origin"] == "app_owned");
            (stop, nested)
        };
        let command_id = text(input, "commandId");
        if stop {
            let mut command = json!({
                "type": "thread.stop",
                "commandId": format!("{command_id}:stop:{child}"),
                "threadId": child,
                "stopDelegatedTasks": false,
            });
            for key in ["reason", "stoppedBy"] {
                if let Some(value) = input.get(key).filter(|value| !value.is_null()) {
                    command[key] = value.clone();
                }
            }
            self.dispatch(command).map_err(|error| {
                failure(
                    "orchestration_error",
                    format!("Unable to stop thread {child}: {error}"),
                )
            })?;
        }
        if nested {
            let mut below = input.clone();
            below["threadId"] = json!(child);
            self.stop_delegated_tasks(below)?;
        }
        Ok(())
    }

    /// The effect a Stop queues behind its interrupt.
    pub(super) fn stop_children(&self, effect: &Effect) -> Result<(), String> {
        let mut input = json!({
            "threadId": effect.thread_id,
            "commandId": effect.command_id,
        });
        if let Some(reason) = effect.payload.get("reason") {
            input["reason"] = reason.clone();
        }
        self.stop_delegated_tasks(input)
            .map_err(|error| text(&error, "message").to_string())
    }
}
