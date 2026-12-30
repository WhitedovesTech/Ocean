//! The calls agents' tools make about another thread: sending to it, waiting
//! for it and interrupting it, as `ThreadManagementService.ts`. Inputs and
//! results are Node's JSON; errors are its tagged errors.

use std::time::Duration;

use ocean_orchestrator::{
    State, delegated_progress,
    state::Table,
    thread_calls::{self, Interrupt},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use super::{Engine, text};
use crate::{orchestrator::SqlState, writer};

/// How often a waiting call looks again when nothing was committed: an effect
/// settles without an event.
const WAIT_POLL: Duration = Duration::from_secs(1);

/// What one thread's calls read.
struct Records {
    thread: Value,
    runs: Vec<Value>,
    messages: Vec<Value>,
}

impl Engine {
    /// Whether the command was taken or refused before.
    pub fn has_receipt(&self, command_id: &str) -> bool {
        self.receipt(command_id).is_some()
    }

    /// Whether the command was taken.
    pub fn has_accepted_receipt(&self, command_id: &str) -> bool {
        self.receipt(command_id)
            .is_some_and(|status| status == "accepted")
    }

    fn receipt(&self, command_id: &str) -> Option<String> {
        let reader = self.inner.reader();
        writer::read_receipt(&reader, command_id)
            .ok()
            .flatten()
            .map(|receipt| receipt.status)
    }

    fn rows(reader: &Connection, thread_id: &str, table: Table) -> Result<Vec<Value>, String> {
        SqlState(reader)
            .rows(thread_id, table)
            .map_err(|error| error.to_string())
    }

    /// `getProjectThreadRecords`: the thread, when it is in the project.
    fn records(&self, project_id: &str, thread_id: &str) -> Result<Records, Value> {
        let reader = self.inner.reader();
        let load = |error: String| thread_calls::load_failed(project_id, thread_id, &error);
        let thread = SqlState(&reader)
            .thread(thread_id)
            .map_err(|error| load(error.to_string()))?
            .ok_or_else(|| load("no projection".to_string()))?;
        if thread["projectId"] != project_id || !thread["deletedAt"].is_null() {
            return Err(thread_calls::thread_not_found(project_id, thread_id));
        }
        let runs = Self::rows(&reader, thread_id, Table::Runs).map_err(load)?;
        let messages = Self::rows(&reader, thread_id, Table::Messages).map_err(load)?;
        Ok(Records {
            thread,
            runs,
            messages,
        })
    }

    /// Starts a delegated task: `command` is Node's `delegated_task.request`,
    /// and the answer is `{taskId, childThreadId, childRunId, sequence}`. The
    /// child works in the parent's folder, or with `workspaceStrategy` in a
    /// new worktree: its run then waits until the caller prepares it
    /// (`Chat::preparation_of`).
    pub fn delegate_task(&self, command: Value) -> Result<Value, Value> {
        let outcome = self
            .dispatch(command.clone())
            .map_err(|error| thread_calls::dispatch_failed(&command, &error.to_string()))?;
        let events = || outcome.stored_events.iter().map(|stored| &stored.event);
        let task = events()
            .find(|event| {
                event.event_type == "subagent.updated" && event.payload["origin"] == "app_owned"
            })
            .ok_or_else(|| {
                thread_calls::dispatch_failed(
                    &command,
                    "Delegated task command did not produce a task projection.",
                )
            })?;
        let child = &task.payload["childThreadId"];
        let run = events()
            .find(|event| {
                event.event_type == "run.created"
                    && Some(event.thread_id.as_str()) == child.as_str()
            })
            .map(|event| event.payload["id"].clone());
        Ok(json!({
            "taskId": task.payload["id"],
            "childThreadId": child,
            "childRunId": run,
            "sequence": outcome.receipt.result_sequence,
        }))
    }

    /// `sendToThread`: a message into another thread, and how it was delivered.
    pub async fn send_to_thread(&self, input: Value) -> Result<Value, Value> {
        let project_id = text(&input, "projectId").to_string();
        let thread_id = text(&input, "threadId").to_string();
        let command_id = text(&input, "commandId").to_string();
        let load = |error: String| thread_calls::load_failed(&project_id, &thread_id, &error);
        let target = self.records(&project_id, &thread_id)?;
        let turns =
            Self::rows(&self.inner.reader(), &thread_id, Table::ProviderTurns).map_err(load)?;
        let command = thread_calls::send_command(
            &input,
            &target.thread,
            &target.runs,
            &turns,
            self.has_receipt(&command_id),
        )?;
        let outcome = self
            .dispatch(command.clone())
            .map_err(|error| thread_calls::dispatch_failed(&command, &error.to_string()))?;
        let after = self.records(&project_id, &thread_id)?;
        let items = Self::rows(&self.inner.reader(), &thread_id, Table::TurnItems).map_err(load)?;
        let events: Vec<(&str, &Value)> = outcome
            .stored_events
            .iter()
            .map(|stored| (stored.event.event_type.as_str(), &stored.event.payload))
            .collect();
        thread_calls::send_result(
            &input,
            &after.runs,
            &after.messages,
            &items,
            &events,
            outcome.receipt.result_sequence,
        )
    }

    /// `interruptThread`: stops the thread's running turn, or cancels the queued
    /// run it names.
    pub fn interrupt_thread(&self, input: Value) -> Result<Value, Value> {
        let project_id = text(&input, "projectId").to_string();
        let thread_id = text(&input, "threadId").to_string();
        let target = self.records(&project_id, &thread_id)?;
        let mut runs = target.runs;
        let mut input = input;
        // The run a restart continued the named one as is the one to stop.
        if input["followRestart"] == true
            && let Some(source) = runs.iter().find(|run| run["id"] == input["runId"])
        {
            let current = thread_calls::latest_restart_continuation(&runs, source)["id"].clone();
            input["runId"] = current;
        }
        runs.sort_by_key(|run| run["ordinal"].as_i64());
        match thread_calls::interrupt_plan(&input, &runs)? {
            Interrupt::Answer(answer) => Ok(answer),
            Interrupt::Dispatch { command, run } => {
                let outcome = self
                    .dispatch(command.clone())
                    .map_err(|error| thread_calls::dispatch_failed(&command, &error.to_string()))?;
                Ok(json!({
                    "type": "interrupt_requested",
                    "run": run,
                    "dispatch": { "sequence": outcome.receipt.result_sequence },
                }))
            }
        }
    }

    /// `waitForThread`: waits until the run has ended and, when asked, until
    /// the work it delegated has too.
    pub async fn wait_for_thread(&self, input: Value) -> Result<Value, Value> {
        let project_id = text(&input, "projectId").to_string();
        let thread_id = text(&input, "threadId").to_string();
        let timeout = input["timeoutMs"].as_u64().unwrap_or(0);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        // Subscribed before the first read, so no commit is missed between them.
        let mut commits = self.inner.writer.subscribe_commits();
        let first = self.records(&project_id, &thread_id)?;
        let named = input["runId"].as_str().map(String::from);
        let selected = match &named {
            Some(id) => Some(
                first
                    .runs
                    .iter()
                    .find(|run| run["id"] == id.as_str())
                    .ok_or_else(|| thread_calls::run_not_found(&thread_id, id))?,
            ),
            None => thread_calls::latest_unheld_run(&first.runs),
        };
        let Some(selected) = selected else {
            return Ok(json!({ "threadId": thread_id, "run": null, "timedOut": false }));
        };
        let mut waiting = Waiting {
            target: text(selected, "id").to_string(),
            anchor: selected.clone(),
            selected: selected.clone(),
        };
        let mut records = first;
        loop {
            let seen = self.evaluate(&input, &mut waiting, records)?;
            if seen.settled || Instant::now() >= deadline {
                let mut result = json!({
                    "threadId": thread_id,
                    "run": seen.run,
                    "timedOut": !seen.settled,
                });
                if let Some(questions) = seen.questions {
                    result["pendingQuestionRequestIds"] = json!(questions);
                }
                if let Some(run) = seen.result_run {
                    result["resultRun"] = run;
                }
                return Ok(result);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Ok(Err(RecvError::Closed)) =
                tokio::time::timeout(remaining.min(WAIT_POLL), commits.recv()).await
            {
                tokio::time::sleep(remaining.min(WAIT_POLL)).await;
            }
            records = self.records(&project_id, &thread_id)?;
        }
    }
}

/// What a wait follows from one look to the next.
struct Waiting {
    /// The run that answers, as restarts and moved messages change it.
    target: String,
    /// The run the thread's later work counts from.
    anchor: Value,
    selected: Value,
}

struct Seen {
    run: Value,
    settled: bool,
    result_run: Option<Value>,
    questions: Option<Vec<String>>,
}

impl Engine {
    /// One look at the thread, as Node's `outcome` and `evaluate`.
    fn evaluate(
        &self,
        input: &Value,
        waiting: &mut Waiting,
        records: Records,
    ) -> Result<Seen, Value> {
        let project_id = text(input, "projectId");
        let thread_id = text(input, "threadId");
        let load = |error: String| thread_calls::load_failed(project_id, thread_id, &error);
        let runs = &records.runs;
        let named = input["runId"].as_str();
        let requested = named.unwrap_or(&waiting.target).to_string();
        let found = runs
            .iter()
            .find(|run| run["id"] == requested.as_str())
            .ok_or_else(|| thread_calls::run_not_found(thread_id, &requested))?;
        let mut current = found;
        if named.is_none() && text(found, "status") == "cancelled" {
            let earlier: Vec<Value> = runs
                .iter()
                .filter(|run| run["ordinal"].as_i64() <= found["ordinal"].as_i64())
                .cloned()
                .collect();
            if let Some(shown) = thread_calls::latest_unheld_run(&earlier)
                && let Some(shown) = runs.iter().find(|run| run["id"] == shown["id"])
            {
                current = shown;
            }
        } else if text(found, "status") == "cancelled" {
            // Send now cancels the queued run and moves its message, maybe more
            // than once, so the message is followed.
            let moved = records
                .messages
                .iter()
                .find(|message| message["id"] == found["userMessageId"])
                .and_then(|message| runs.iter().find(|run| run["id"] == message["runId"]));
            if let Some(moved) = moved {
                current = moved;
            }
            waiting.anchor = current.clone();
        }
        waiting.target = text(current, "id").to_string();
        let run = thread_calls::latest_restart_continuation(runs, current).clone();
        let terminal = thread_calls::is_terminal_run(&run);
        let reader = self.inner.reader();
        let state = SqlState(&reader);
        let pending = terminal
            && state
                .effect_unsettled(&format!("effect:restart-continuation:{}", text(&run, "id")))
                .map_err(|error| load(error.to_string()))?;
        let delegated_asked = input["untilDelegatedWorkSettled"] == true;
        let mut held = false;
        let started_is_enough = input["untilStarted"] == true && text(&run, "status") != "queued";
        // The turn can end before an unread steer is requeued.
        if terminal
            && (input["untilStarted"] != true || delegated_asked)
            && named.is_some()
            && waiting.anchor["userMessageId"] != waiting.selected["userMessageId"]
        {
            let message = &waiting.selected["userMessageId"];
            let unread = Self::rows(&reader, thread_id, Table::TurnItems)
                .map_err(load)?
                .iter()
                .any(|item| {
                    item["messageId"] == *message
                        && text(item, "status") == "pending"
                        && matches!(
                            text(item, "inputIntent"),
                            "steer" | "promoted_queued_to_steer"
                        )
                });
            let moved = records
                .messages
                .iter()
                .find(|entry| entry["id"] == *message)
                .is_some_and(|entry| entry["runId"] != waiting.anchor["id"]);
            held = unread || moved;
        }
        let owes_output = input["untilOutput"] == true
            && text(&run, "status") == "completed"
            && !run["outputSchema"].is_null()
            && run["output"].is_null();
        let mut settled = !held && ((terminal && !pending && !owes_output) || started_is_enough);
        let mut result_run = None;
        if settled && delegated_asked {
            let subagents = Self::rows(&reader, thread_id, Table::Subagents).map_err(load)?;
            let threads = Self::rows(&reader, thread_id, Table::ProviderThreads).map_err(load)?;
            let progress = delegated_progress(
                &records.runs,
                &records.messages,
                &subagents,
                &threads,
                false,
            );
            match (progress.result_available, progress.result_run) {
                (true, Some(answer)) => result_run = Some(answer.clone()),
                // Rolled back past all its work, with nothing running: no
                // answer is coming.
                (_, None) if records.runs.iter().all(thread_calls::is_terminal_run) => {
                    result_run = records
                        .runs
                        .iter()
                        .max_by_key(|run| run["ordinal"].as_i64())
                        .cloned();
                }
                _ => settled = false,
            }
        }
        let mut questions = None;
        if let Some(cursor) = input["questionCursor"].as_str()
            && !held
        {
            let pending = self.blocking_questions(&reader, thread_id, &run)?;
            if thread_calls::questions_digest(&pending) != cursor {
                questions = Some(pending);
                settled = true;
                result_run = None;
            }
        }
        Ok(Seen {
            run,
            settled,
            result_run,
            questions,
        })
    }

    /// The questions a running turn of these runs waits on an answer to.
    fn blocking_questions(
        &self,
        reader: &Connection,
        thread_id: &str,
        run: &Value,
    ) -> Result<Vec<String>, Value> {
        let load = |error: String| thread_calls::load_failed("", thread_id, &error);
        if thread_calls::is_terminal_run(run) || text(run, "status") == "queued" {
            return Ok(Vec::new());
        }
        let nodes = Self::rows(reader, thread_id, Table::Nodes).map_err(load)?;
        let mut ids: Vec<String> = Self::rows(reader, thread_id, Table::RuntimeRequests)
            .map_err(load)?
            .iter()
            .filter(|request| {
                text(request, "status") == "pending"
                    && text(request, "kind") == "user_input"
                    && request["responseCapability"]["type"] == "live"
                    && nodes
                        .iter()
                        .any(|node| node["id"] == request["nodeId"] && node["runId"] == run["id"])
            })
            .map(|request| text(request, "id").to_string())
            .collect();
        ids.sort();
        Ok(ids)
    }
}
