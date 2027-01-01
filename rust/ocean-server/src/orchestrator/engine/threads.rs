//! The calls agents' tools make about another thread: sending to it, waiting
//! for it and interrupting it, as `ThreadManagementService.ts`. Inputs and
//! results are Node's JSON; errors are its tagged errors.

use std::time::Duration;

use ocean_orchestrator::time;
use ocean_orchestrator::{
    State, awaits_recovered_question, delegated_progress, holds_work, report_runs,
    state::Table,
    thread_calls::{self, Interrupt},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use super::{Engine, lock, text};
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
        // Turn start would fail on its own after the send reported success. A
        // live steer and a compaction need no workspace, and a replay keeps its
        // answer.
        let needs_workspace = command["dispatchMode"]["type"] != "steer_active"
            && !(text(&command, "text")
                .trim()
                .eq_ignore_ascii_case("/compact")
                && command["attachments"]
                    .as_array()
                    .is_none_or(|list| list.is_empty()));
        if needs_workspace
            && let Err(cause) = crate::worktree_restore::restore(&target.thread).await
            && !self.has_receipt(&command_id)
        {
            return Err(json!({
                "_tag": "ThreadManagementWorktreeRestoreError",
                "threadId": thread_id,
                "message": format!(
                    "Couldn't recreate the missing workspace of thread {thread_id}, so the message was not sent. {cause}"
                ),
            }));
        }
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

/// How long a thread's own request to settle or archive waits for its turn.
const AFTER_RUN_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// What a thread's own request to close compares the thread against.
struct Asked {
    at: String,
    sequence: i64,
    run: Value,
}

impl Engine {
    /// Node's `closeAfterRun`: a thread's own agent asked to settle or archive
    /// it. That happens once this run and its automatic follow-ups end; a
    /// failed turn, a new message or an unsettle leaves the thread as it is.
    pub async fn close_after_run(
        &self,
        action: &str,
        project_id: &str,
        thread_id: &str,
        run_id: &str,
    ) -> Result<(), Value> {
        let load = |error: String| thread_calls::load_failed(project_id, thread_id, &error);
        let at = time::format_iso_ms(lock(&self.inner.host).now_ms);
        let sequence = self.latest_event(thread_id).map_err(load)?;
        let deadline = Instant::now() + AFTER_RUN_WAIT;
        let waited = self
            .wait_for_thread(json!({
                "projectId": project_id,
                "threadId": thread_id,
                "runId": run_id,
                "timeoutMs": AFTER_RUN_WAIT.as_millis() as u64,
            }))
            .await?;
        let run = waited["run"].clone();
        if run["status"] != "completed" {
            return Ok(());
        }
        // A message steered into this run and read after the request supersedes it.
        let steered = Self::rows(&self.inner.reader(), thread_id, Table::TurnItems)
            .map_err(load)?
            .iter()
            .any(|item| {
                item["runId"] == run["id"]
                    && text(item, "type") == "user_message"
                    && matches!(
                        text(item, "inputIntent"),
                        "steer" | "promoted_queued_to_steer"
                    )
                    && !item["completedAt"].is_null()
                    && text(item, "completedAt") >= at.as_str()
            });
        if steered {
            return Ok(());
        }
        let asked = Asked { at, sequence, run };
        let mut commits = self.inner.writer.subscribe_commits();
        while !self.try_close(action, project_id, thread_id, &asked)? {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, commits.recv()).await {
                Err(_) | Ok(Err(RecvError::Closed)) => break,
                Ok(_) => {}
            }
        }
        Ok(())
    }

    fn latest_event(&self, thread_id: &str) -> Result<i64, String> {
        self.inner
            .reader()
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
                 WHERE aggregate_kind = 'thread' AND stream_id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// One attempt: true once the request is carried out or no longer applies.
    fn try_close(
        &self,
        action: &str,
        project_id: &str,
        thread_id: &str,
        asked: &Asked,
    ) -> Result<bool, Value> {
        let load = |error: String| thread_calls::load_failed(project_id, thread_id, &error);
        let sequence = self.latest_event(thread_id).map_err(load)?;
        // An explicit unsettle cancels it; a new run's dispatch unsettles too,
        // without pinning the thread active.
        let unsettled: bool = self
            .inner
            .reader()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_events
                 WHERE aggregate_kind = 'thread' AND stream_id = ?1 AND sequence > ?2
                   AND event_type = 'thread.unsettled'
                   AND json_extract(payload_json, '$.settledOverride') = 'active')",
                rusqlite::params![thread_id, asked.sequence],
                |row| row.get(0),
            )
            .map_err(|error| load(error.to_string()))?;
        if unsettled {
            return Ok(true);
        }
        let records = self.records(project_id, thread_id)?;
        // Both actions end every watch; one started after the request outlives it.
        let watching = records.thread["pullRequests"]
            .as_array()
            .is_some_and(|links| {
                links.iter().any(|link| {
                    !link["watch"].is_null()
                        && text(&link["watch"], "startedAt") >= asked.at.as_str()
                })
            });
        if watching {
            return Ok(true);
        }
        let run = &asked.run;
        let later: Vec<&Value> = records
            .runs
            .iter()
            .filter(|candidate| candidate["ordinal"].as_i64() > run["ordinal"].as_i64())
            .collect();
        // Send now cancels a queued run and moves its message into the running turn.
        let following: Vec<&Value> = later
            .into_iter()
            .filter(|candidate| {
                text(candidate, "status") != "cancelled"
                    || !records.messages.iter().any(|message| {
                        message["id"] == candidate["userMessageId"] && message["runId"] == run["id"]
                    })
            })
            .collect();
        if !following.is_empty() {
            let automatic = |message: &Value| {
                !message["notification"].is_null() || !message["delegatedCompletion"].is_null()
            };
            let sent: Vec<&Value> = records
                .messages
                .iter()
                .filter(|message| {
                    message["role"] == "user"
                        && following.iter().any(|run| run["id"] == message["runId"])
                })
                .collect();
            let asked_something = sent.iter().any(|message| !automatic(message))
                || following.iter().any(|run| {
                    !sent
                        .iter()
                        .any(|message| message["id"] == run["userMessageId"] && automatic(message))
                });
            if asked_something {
                return Ok(true);
            }
            if following
                .iter()
                .any(|run| text(run, "status") != "queued" && !thread_calls::is_terminal_run(run))
            {
                return Ok(false);
            }
            // A wake cancelled before it started did nothing.
            if following.iter().any(|run| {
                !matches!(text(run, "status"), "queued" | "completed")
                    && !(text(run, "status") == "cancelled" && run["startedAt"].is_null())
            }) {
                return Ok(true);
            }
        }
        let Some(latest) = records
            .runs
            .iter()
            .max_by_key(|run| run["ordinal"].as_i64())
        else {
            return Ok(true);
        };
        let mut command = json!({
            "type": format!("thread.{action}"),
            "commandId": format!("server:{action}-after-run:{}:{sequence}", text(run, "id")),
            "threadId": thread_id,
        });
        if action == "archive" {
            if !records.thread["archivedAt"].is_null() {
                return Ok(true);
            }
            if self
                .archive_is_held(thread_id, &records.runs, latest)
                .map_err(load)?
            {
                return Ok(false);
            }
        } else {
            command["expectedLatestRunId"] = latest["id"].clone();
        }
        // A wake can start between the read and the command, which then refuses.
        Ok(self.dispatch(command).is_ok())
    }

    /// `thread.archive` accepts a busy thread and cancels its work, and an
    /// archived thread refuses the follow-ups still on their way.
    fn archive_is_held(
        &self,
        thread_id: &str,
        runs: &[Value],
        latest: &Value,
    ) -> Result<bool, String> {
        let reader = self.inner.reader();
        if runs.iter().any(|run| {
            matches!(
                text(run, "status"),
                "queued" | "preparing" | "starting" | "running" | "waiting"
            ) || run["id"] != latest["id"] && run["ordinal"].as_i64() > latest["ordinal"].as_i64()
        }) {
            return Ok(true);
        }
        // The ended run's reaction still has to requeue these.
        let unread = Self::rows(&reader, thread_id, Table::TurnItems)?
            .iter()
            .any(|item| {
                item["runId"] == latest["id"]
                    && text(item, "status") == "pending"
                    && (text(item, "type") == "notification"
                        && !item["source"]["launchedThreadId"].is_null()
                        || text(item, "type") == "user_message"
                            && matches!(
                                text(item, "inputIntent"),
                                "steer" | "promoted_queued_to_steer"
                            ))
            });
        let owed = runs.iter().any(|run| {
            let cohort = &run["delegatedCompletion"];
            cohort["disposition"] == "open"
                && cohort["delivery"]["taskIds"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
        });
        let working = Self::rows(&reader, thread_id, Table::ProviderThreads)?
            .iter()
            .any(|thread| {
                let own: Vec<Value> = thread["pendingBackgroundTasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|task| !text(task, "taskId").starts_with("pull-request-watch:"))
                    .cloned()
                    .collect();
                holds_work(&Value::Array(own))
            });
        drop(reader);
        Ok(unread || owed || working || self.inner.has_pending_items(thread_id)?)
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

/// The run whose words answer for `last`: a wake that ended without a reply
/// leaves the report of the run before it. Looking back stops at a turn that
/// was asked something and said nothing.
fn reporting_run(records: &Records, items: &[Value], last: Value) -> Value {
    let is_wake = |run: &Value| {
        let mut own = records
            .messages
            .iter()
            .filter(|message| message["runId"] == run["id"] && message["role"] == "user")
            .peekable();
        // A message steered into the wake asks something of it.
        own.peek().is_some() && own.all(|message| !message["notification"].is_null())
    };
    let has_report = |run: &Value| {
        !run["output"].is_null()
            || items.iter().any(|item| {
                item["runId"] == run["id"]
                    && text(item, "type") == "assistant_message"
                    && !text(item, "text").trim().is_empty()
            })
    };
    if text(&last, "status") != "completed" || !is_wake(&last) || has_report(&last) {
        return last;
    }
    for earlier in report_runs(&records.runs, &records.messages, &last) {
        if has_report(earlier) {
            return earlier.clone();
        }
        if !is_wake(earlier) {
            break;
        }
    }
    last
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
            // Its question will be answered by message, which continues it.
            if let Some(answer) = &result_run
                && awaits_recovered_question(&state, answer)
                    .map_err(|error| load(error.to_string()))?
            {
                settled = false;
                result_run = None;
            }
            // Callers read only the named run.
            if progress.result_available
                && let Some(last) = result_run.take()
            {
                let items = Self::rows(&reader, thread_id, Table::TurnItems).map_err(load)?;
                result_run = Some(reporting_run(&records, &items, last));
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
