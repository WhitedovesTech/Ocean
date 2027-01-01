//! Stopping delegated tasks: `stopDelegatedTasks` of
//! `ThreadManagementService.ts` and `cancelDelegatedTask` of `Orchestrator.ts`.

use serde_json::{Value, json};

use crate::{
    Env, Plan, Refusal, State,
    delegated_results::{awaits_work, run_outcome, task_runs},
    emit::{Emitter, Meta},
    progress::{delegated_progress, work_active},
    rules::*,
    state::Table,
};

fn live(run: &Value) -> bool {
    matches!(text(run, "status"), "preparing" | "starting" | "running")
}

fn ended(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

/// Whether a `thread.stop` would still end something in a delegated child:
/// `childNeedsStop`.
pub fn child_needs_stop(state: &dyn State, child_id: &str) -> Result<bool, Refusal> {
    let Some(thread) = state.thread(child_id)? else {
        return Ok(false);
    };
    if set(&thread, "deletedAt") {
        return Ok(false);
    }
    let runs = state.rows(child_id, Table::Runs)?;
    let latest = runs
        .iter()
        .filter(|run| text(run, "status") != "queued")
        .max_by_key(|run| int(run, "ordinal"));
    if runs.iter().any(|run| {
        live(run) || text(run, "status") == "queued" || set(&run["delegatedCompletion"], "delivery")
    }) {
        return Ok(true);
    }
    let recovery = &thread["limitRecovery"];
    let pending_recovery = latest.is_some_and(|run| {
        text(run, "status") == "cancelled"
            || (text(run, "status") == "failed"
                && (set(run, "restartContinuationOfRunId")
                    || recovery["runId"] != run["id"]
                    || recovery["autoResume"] != false))
    });
    let watches = thread["pullRequests"]
        .as_array()
        .is_some_and(|links| links.iter().any(|link| set(link, "watch")));
    if pending_recovery || recovery["autoResume"] == true || watches {
        return Ok(true);
    }
    let items = state.rows(child_id, Table::TurnItems)?;
    // Background work is left once the last run ended.
    let waits = latest
        .is_some_and(|run| ended(text(run, "status")) && text(run, "status") != "rolled_back");
    let active_thread = thread["activeProviderThreadId"].as_str();
    let pending_tasks = state
        .rows(child_id, Table::ProviderThreads)?
        .iter()
        .filter(|provider| active_thread.is_none_or(|id| text(provider, "id") == id))
        .any(|provider| {
            provider["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
        });
    let open_items = items.iter().any(|item| {
        matches!(
            text(item, "type"),
            "command_execution" | "dynamic_tool" | "subagent"
        ) && work_active(text(item, "status"))
            && !runs
                .iter()
                .any(|run| run["id"] == item["runId"] && text(run, "status") == "rolled_back")
    });
    if waits && (pending_tasks || open_items) {
        return Ok(true);
    }
    if items
        .iter()
        .any(|item| text(item, "type") == "link_request" && text(item, "linkStatus") == "pending")
    {
        return Ok(true);
    }
    Ok(state
        .rows(child_id, Table::Subagents)?
        .iter()
        .any(|task| match text(task, "origin") {
            "provider_native" => set(task, "runId") && work_active(text(task, "status")),
            "app_owned" => {
                work_active(text(task, "status"))
                    || (set(task, "runId")
                        && !matches!(
                            text(&task["completionDelivery"], "state"),
                            "acknowledged" | "delivered" | "disposed"
                        ))
            }
            _ => false,
        }))
}

/// `progressAfterTurn`: a waiting run counts as completed.
fn after_turn<'a>(
    runs: &'a [Value],
    state: &dyn State,
    child_id: &str,
) -> Result<(bool, Option<&'a Value>), Refusal> {
    let ended: Vec<Value> = runs
        .iter()
        .map(|run| {
            let mut run = run.clone();
            if text(&run, "status") == "waiting" {
                run["status"] = json!("completed");
            }
            run
        })
        .collect();
    let messages = state.rows(child_id, Table::Messages)?;
    let subagents = state.rows(child_id, Table::Subagents)?;
    let threads = state.rows(child_id, Table::ProviderThreads)?;
    let progress = delegated_progress(&ended, &messages, &subagents, &threads, false);
    let run = progress
        .result_run
        .and_then(|run| by_id(runs, text(run, "id")));
    Ok((progress.result_available, run))
}

fn follow_up<'a>(runs: &'a [Value], task_id: &str) -> Option<&'a Value> {
    runs.iter()
        .filter(|run| run["delegatedTaskId"] == task_id)
        .max_by_key(|run| int(run, "ordinal"))
}

/// Whether the task still has work a cancel would end.
pub fn task_unsettled(state: &dyn State, child_id: &str, task_id: &str) -> Result<bool, Refusal> {
    let Some(thread) = state.thread(child_id)? else {
        return Ok(false);
    };
    let runs = state.rows(child_id, Table::Runs)?;
    let Some(run) = follow_up(&runs, task_id) else {
        return Ok(thread["forkedFrom"]["type"] == "node"
            && thread["forkedFrom"]["nodeId"] == task_id
            && !after_turn(&runs, state, child_id)?.0);
    };
    if !ended(run_outcome(run)) {
        return Ok(true);
    }
    let messages = state.rows(child_id, Table::Messages)?;
    Ok(awaits_work(
        &task_runs(&runs, &messages, task_id),
        &state.rows(child_id, Table::Subagents)?,
        &state.rows(child_id, Table::ProviderThreads)?,
    ))
}

/// The child's run a cancel ends the task with.
pub fn cancelled_run(
    state: &dyn State,
    child_id: &str,
    task_id: &str,
) -> Result<Option<String>, Refusal> {
    let runs = state.rows(child_id, Table::Runs)?;
    let chosen = match follow_up(&runs, task_id).or_else(|| {
        runs.iter()
            .filter(|run| live(run))
            .max_by_key(|run| int(run, "ordinal"))
    }) {
        Some(run) => Some(run),
        None => after_turn(&runs, state, child_id)?.1,
    };
    Ok(chosen.map(|run| text(run, "id").to_string()))
}

/// Adds the cancelled task to its Stop's commit, so both are stored or neither.
/// `cancel` is `{parentThreadId, taskId, childThreadId, unsettled}`, the last
/// as [`task_unsettled`] said before the descendants were stopped.
pub fn mark_cancelled(
    state: &dyn State,
    plan: &mut Plan,
    env: &mut Env<'_>,
    cancel: &Value,
) -> Result<(), Refusal> {
    let parent_id = text(cancel, "parentThreadId");
    let task_id = text(cancel, "taskId");
    let child_id = text(cancel, "childThreadId");
    let task = state
        .rows(parent_id, Table::Subagents)?
        .into_iter()
        .find(|task| {
            task["id"] == task_id
                && text(task, "origin") == "app_owned"
                && task["childThreadId"] == child_id
                && work_active(text(task, "status"))
        });
    let run = cancelled_run(state, child_id, task_id)?;
    let (Some(mut task), Some(run)) = (task.filter(|_| cancel["unsettled"] == true), run) else {
        return Ok(());
    };
    let now = env.now_iso();
    task["cancelledRunId"] = json!(run);
    task["updatedAt"] = json!(now);
    let mut emit = Emitter::new("");
    let meta = Meta {
        node_id: Some(task_id),
        ..Meta::default()
    };
    emit.event_at(env, &now, "subagent.updated", parent_id, meta, task);
    plan.events.extend(emit.finish().events);
    Ok(())
}

/// Rows as the command's own events leave them.
fn current(
    state: &dyn State,
    emit: &Emitter,
    thread_id: &str,
    table: Table,
    event_type: &str,
) -> Result<Vec<Value>, Refusal> {
    let mut rows = state.rows(thread_id, table)?;
    for event in emit.events() {
        if event.thread_id == thread_id
            && event.event_type == event_type
            && let Some(row) = rows.iter_mut().find(|row| row["id"] == event.payload["id"])
        {
            *row = event.payload.clone();
        }
    }
    Ok(rows)
}

/// The parent runs a disposal looks at: those `also` picks among the runs with
/// a wake cohort or a delegated task.
pub(crate) fn cohort_runs(
    runs: &[Value],
    subagents: &[Value],
    also: impl Fn(&Value) -> bool,
) -> Vec<String> {
    let mut found: Vec<String> = runs
        .iter()
        .filter(|run| set(run, "delegatedCompletion") && also(&run["delegatedCompletion"]))
        .map(|run| text(run, "id").to_string())
        .collect();
    for task in subagents {
        let run_id = text(task, "runId");
        if text(task, "origin") == "app_owned"
            && !run_id.is_empty()
            && !matches!(
                text(&task["completionDelivery"], "state"),
                "acknowledged" | "delivered" | "disposed"
            )
            && !found.iter().any(|found| found == run_id)
        {
            found.push(run_id.to_string());
        }
    }
    found
}

pub(crate) struct Disposal<'a> {
    pub disposition: &'a str,
    /// Also cancel the wake that waits in the queue.
    pub cancel_queued: bool,
    /// The tasks of the wake being interrupted: only their results go, and the
    /// cohort stays for the others.
    pub interrupted_wake: Option<&'a Value>,
}

/// `disposeDelegatedCompletionCohort`: nobody is woken for these results.
pub(crate) fn dispose_cohort(
    state: &dyn State,
    thread_id: &str,
    parent_run_id: &str,
    how: &Disposal<'_>,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let runs = current(state, emit, thread_id, Table::Runs, "run.updated")?;
    let Some(parent) = by_id(&runs, parent_run_id) else {
        return Ok(());
    };
    let tasks: Vec<Value> = current(state, emit, thread_id, Table::Subagents, "subagent.updated")?
        .into_iter()
        .filter(|task| text(task, "origin") == "app_owned" && task["runId"] == parent_run_id)
        .collect();
    let cohort = &parent["delegatedCompletion"];
    if cohort.is_null() && tasks.is_empty() {
        return Ok(());
    }
    let owed = |task: &Value| {
        !matches!(
            text(&task["completionDelivery"], "state"),
            "acknowledged" | "delivered" | "disposed"
        )
    };
    let kept = |task: &Value| {
        how.interrupted_wake
            .and_then(Value::as_array)
            .is_some_and(|wake| {
                text(cohort, "disposition") == "open"
                    && !wake.iter().any(|id| *id == task["id"])
                    && owed(task)
            })
    };
    let keep_open = tasks.iter().any(kept);
    let next = if keep_open {
        cohort.clone()
    } else {
        let disposition = if text(cohort, "disposition") == "disposed" {
            "disposed"
        } else {
            how.disposition
        };
        let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
        json!({ "disposition": disposition, "nextGeneration": generation, "delivery": null })
    };
    let mut updated = parent.clone();
    updated["delegatedCompletion"] = next;
    let mut meta = Meta::run(parent_run_id, text(parent, "providerInstanceId"));
    meta.node_id = parent["rootNodeId"].as_str();
    emit.event(env, "run.updated", thread_id, meta, updated);
    for task in tasks.iter().filter(|task| owed(task) && !kept(task)) {
        let mut disposed = task.clone();
        disposed["completionDelivery"] = json!({ "state": "disposed", "observedByRunId": null });
        disposed["updatedAt"] = json!(env.now_iso());
        emit.event(
            env,
            "subagent.updated",
            thread_id,
            Meta::run(parent_run_id, text(task, "providerInstanceId"))
                .node(text(task, "id"))
                .driver(text(task, "driver")),
            disposed,
        );
    }
    if keep_open || !how.cancel_queued {
        return Ok(());
    }
    let Some(message_id) = cohort["delivery"]["messageId"].as_str() else {
        return Ok(());
    };
    let messages = state.rows(thread_id, Table::Messages)?;
    let runs = current(state, emit, thread_id, Table::Runs, "run.updated")?;
    let wake = by_id(&messages, message_id)
        .and_then(|message| message["runId"].as_str())
        .and_then(|run_id| by_id(&runs, run_id))
        .filter(|run| text(run, "status") == "queued");
    if let Some(wake) = wake {
        crate::queue::cancel_run(state, thread_id, wake, env, emit)?;
    }
    Ok(())
}
