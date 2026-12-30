//! Where a thread's work stands, for whoever waits on it: the rules of
//! `subagentProjection.ts`.

use std::collections::HashSet;

use serde_json::Value;

use crate::rules::*;

/// A task or node that still runs.
pub fn work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

/// Commands and monitors are as often a dev server as a wait, so they hold
/// only when the agent marks them awaited.
pub fn holds_work(tasks: &Value) -> bool {
    background_work_holds(tasks)
}

pub(crate) fn background_work_holds(tasks: &Value) -> bool {
    tasks.as_array().into_iter().flatten().any(|task| {
        flag(task, "awaited") || matches!(text(task, "kind"), "subagent" | "background_task")
    })
}

/// Publishing a child's result precedes scheduling its parent's wake, so a
/// task whose wake is still owed holds too.
pub(crate) fn subagent_holds(task: &Value) -> bool {
    let status = text(task, "status");
    work_active(status)
        || (status != "idle"
            && matches!(
                text(&task["completionDelivery"], "state"),
                "pending" | "claimed"
            ))
}

/// The runs a Monitor's news woke, which are its waiting and not its work.
pub(crate) fn monitor_update_runs<'a>(
    messages: &'a [Value],
    runs: &[&'a Value],
) -> HashSet<&'a str> {
    let woken: HashSet<&str> = messages
        .iter()
        .filter(|message| {
            message["notification"]["source"]["kind"] == "monitor"
                && message["notification"]["outcome"] == "updated"
        })
        .filter_map(|message| message["runId"].as_str())
        .collect();
    runs.iter()
        .filter(|run| matches!(text(run, "status"), "completed" | "queued"))
        .filter_map(|run| run["id"].as_str())
        .filter(|id| woken.contains(id))
        .collect()
}

/// Where the work stands.
pub struct Progress<'a> {
    /// Nothing runs and no child is owed: `result_run` holds the answer.
    pub result_available: bool,
    /// Work runs, or a message the user wrote waits its turn.
    pub working: bool,
    pub result_run: Option<&'a Value>,
    /// Working only because of a held message the user wrote, which a cancel
    /// does not wait for.
    pub only_awaits_user_run: bool,
}

/// `delegatedTaskProgress`. `unsettled`: the task has no result and no cancel,
/// so a Monitor-woken run that completed continued its wait and is its work.
pub fn delegated_progress<'a>(
    runs: &'a [Value],
    messages: &'a [Value],
    subagents: &[Value],
    provider_threads: &[Value],
    unsettled: bool,
) -> Progress<'a> {
    let terminal = |run: &Value| {
        matches!(
            text(run, "status"),
            "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
        )
    };
    let watched: Vec<&Value> = runs
        .iter()
        .filter(|run| !unsettled || text(run, "status") == "queued")
        .collect();
    let monitor = monitor_update_runs(messages, &watched);
    let work: Vec<&Value> = runs
        .iter()
        .filter(|run| !monitor.contains(text(run, "id")) && text(run, "status") != "rolled_back")
        .collect();
    let held = |run: &Value| text(run, "status") == "queued" && flag(run, "queueHeld");
    let active = work.iter().any(|run| !terminal(run) && !held(run));
    // Held wakes wait on nobody, but a held message the user wrote is next.
    let written: HashSet<&str> = messages
        .iter()
        .filter(|message| message["createdBy"] == "user" && message["notification"].is_null())
        .filter_map(|message| message["runId"].as_str())
        .collect();
    let awaits_user = work
        .iter()
        .any(|run| held(run) && written.contains(text(run, "id")));
    let children = subagents.iter().any(subagent_holds)
        || provider_threads
            .iter()
            .any(|thread| background_work_holds(&thread["pendingBackgroundTasks"]));
    let result_run = work
        .iter()
        .filter(|run| terminal(run) && (set(run, "startedAt") || int(run, "ordinal") == 1))
        .copied()
        .fold(None, |latest: Option<&Value>, run| {
            if latest.is_none_or(|held| run_ran_after(run, held)) {
                Some(run)
            } else {
                latest
            }
        });
    let working = active || awaits_user || result_run.is_none();
    Progress {
        result_available: !working && !children,
        working,
        result_run,
        only_awaits_user_run: awaits_user && !active && result_run.is_some(),
    }
}
