//! What a parent reads about a delegated task: `readTask` of
//! `OrchestratorMcpService.ts` and `delegatedTaskResultPending`.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    Refusal, State,
    delegated_results::{
        Records, awaits_follow_up, awaits_recovered_question, awaits_work, result_for_run,
        result_run, run_outcome, task_runs,
    },
    progress::{delegated_progress, monitor_update_runs},
    rules::*,
    state::Table,
};

const RUNNING_TASK_NEXT: &str = "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left.";

fn task_status(run: Option<&Value>) -> &str {
    match run.map(run_outcome) {
        Some(status @ ("queued" | "starting" | "waiting" | "completed" | "failed")) => status,
        Some("cancelled" | "rolled_back") => "cancelled",
        Some("interrupted") => "interrupted",
        _ => "running",
    }
}

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn finished(run: &Value) -> bool {
    terminal(text(run, "status")) || text(run, "status") == "rolled_back"
}

fn can_expose(run: &Value) -> bool {
    text(run, "status") != "rolled_back" && terminal(task_status(Some(run)))
}

/// The child's run that is the task itself.
fn original_run<'a>(runs: &'a [Value], transfers: &[Value], task: &Value) -> Option<&'a Value> {
    if let Some(run) = runs.iter().find(|run| run["delegatedTaskId"] == task["id"]) {
        return Some(run);
    }
    let spawn = transfers.iter().find(|transfer| {
        text(transfer, "type") == "subagent_spawn"
            && transfer["sourceThreadId"] == task["threadId"]
            && transfer["targetThreadId"] == task["childThreadId"]
    });
    match spawn {
        None => runs.first(),
        Some(spawn) => spawn["targetRunId"].as_str().and_then(|id| by_id(runs, id)),
    }
}

/// The child's newest run with an outcome. A run a restart cut off has none
/// while a continuation is pending, live, or ran to a result.
fn latest_terminal_run<'a>(
    runs: &'a [Value],
    messages: &[Value],
    delegated: Option<&Value>,
    awaiting_continuation: Option<&Value>,
) -> Option<&'a Value> {
    let every: Vec<&Value> = runs.iter().collect();
    let monitor = monitor_update_runs(messages, &every);
    let mut superseded: HashSet<&str> = HashSet::new();
    let mut supersede = |mut id: Option<&'a str>| {
        while let Some(run_id) = id {
            if !superseded.insert(run_id) {
                break;
            }
            id = by_id(runs, run_id).and_then(|run| run["restartContinuationOfRunId"].as_str());
        }
    };
    if let Some(awaiting) = awaiting_continuation {
        supersede(by_id(runs, text(awaiting, "id")).map(|run| text(run, "id")));
    }
    for run in runs {
        if !finished(run) || (text(run, "status") != "rolled_back" && set(run, "startedAt")) {
            supersede(run["restartContinuationOfRunId"].as_str());
        }
    }
    runs.iter()
        .filter(|run| {
            finished(run)
                && !monitor.contains(text(run, "id"))
                && !superseded.contains(text(run, "id"))
                && text(run, "status") != "rolled_back"
                && (delegated.is_some_and(|delegated| delegated["id"] == run["id"])
                    || set(run, "startedAt"))
        })
        .fold(None, |latest: Option<&Value>, run| {
            if latest.is_none_or(|held| run_ran_after(run, held)) {
                Some(run)
            } else {
                latest
            }
        })
}

/// The oldest approval the task's own runs wait for.
fn pending_approval(
    runs: &[Value],
    nodes: &[Value],
    requests: &[Value],
    task_id: &str,
    original: Option<&Value>,
) -> Value {
    let own: HashSet<&str> = runs
        .iter()
        .filter(|run| {
            !finished(run)
                && (run["delegatedTaskId"] == task_id
                    || (!set(run, "delegatedTaskId")
                        && original.is_some_and(|original| original["id"] == run["id"])))
        })
        .map(|run| text(run, "id"))
        .collect();
    requests
        .iter()
        .filter(|request| {
            text(request, "status") == "pending"
                && request["responseCapability"]["type"] == "live"
                && matches!(
                    text(request, "kind"),
                    "command" | "file-read" | "file-change" | "mcp-elicitation" | "permission"
                )
        })
        .filter_map(|request| {
            let run_id = nodes
                .iter()
                .find(|node| node["id"] == request["nodeId"])?["runId"]
                .as_str()
                .filter(|run_id| own.contains(run_id))?;
            Some((time_ms(request, "createdAt"), request, run_id))
        })
        .min_by_key(|(created, _, _)| *created)
        .map_or(Value::Null, |(_, request, run_id)| {
            json!({ "requestId": request["id"], "kind": request["kind"], "runId": run_id })
        })
}

fn executed_model(provider_turns: &[Value], run: Option<&Value>) -> Value {
    run.and_then(|run| {
        provider_turns
            .iter()
            .filter(|turn| turn["runAttemptId"] == run["activeAttemptId"])
            .max_by_key(|turn| int(turn, "ordinal"))
    })
    .map_or(Value::Null, |turn| turn["model"].clone())
}

/// Whether the child of a task still owes its parent a result: work that runs,
/// an unread steer or a restart continuation to come.
pub fn result_pending(
    state: &dyn State,
    child_id: &str,
    task_id: Option<&str>,
) -> Result<bool, Refusal> {
    let runs = state.rows(child_id, Table::Runs)?;
    let messages = state.rows(child_id, Table::Messages)?;
    let subagents = state.rows(child_id, Table::Subagents)?;
    let provider_threads = state.rows(child_id, Table::ProviderThreads)?;
    let turn_items = state.rows(child_id, Table::TurnItems)?;
    if let Some(task_id) = task_id {
        let own = task_runs(&runs, &messages, task_id);
        let Some(run) = result_run(&own, &messages) else {
            return Ok(true);
        };
        if !terminal(run_outcome(run)) && text(run, "status") != "rolled_back"
            || awaits_work(&own, &subagents, &provider_threads)
        {
            return Ok(true);
        }
        return awaits_follow_up(state, &turn_items, &runs, &own, run, false);
    }
    let progress = delegated_progress(&runs, &messages, &subagents, &provider_threads, false);
    if !progress.result_available {
        return Ok(true);
    }
    let Some(run) = progress.result_run else {
        return Ok(false);
    };
    let every: Vec<&Value> = runs.iter().collect();
    awaits_follow_up(state, &turn_items, &runs, &every, run, false)
}

/// Node's `OrchestratorMcpDelegateTaskResult` for the parent's task, with the
/// child's title in place of the link the tool writes.
pub fn task_result(
    state: &dyn State,
    task: &Value,
    wait_timed_out: bool,
) -> Result<Value, Refusal> {
    let task_id = text(task, "id");
    let parent_id = text(task, "threadId");
    let child_id = text(task, "childThreadId");
    let thread = state.thread(child_id)?.unwrap_or_default();
    let runs = state.rows(child_id, Table::Runs)?;
    let records = Records {
        messages: state.rows(child_id, Table::Messages)?,
        turn_items: state.rows(child_id, Table::TurnItems)?,
        provider_turns: state.rows(child_id, Table::ProviderTurns)?,
    };
    let subagents = state.rows(child_id, Table::Subagents)?;
    let provider_threads = state.rows(child_id, Table::ProviderThreads)?;
    let requests = state.rows(child_id, Table::RuntimeRequests)?;
    // The child's spawn is stored with it, the results it sent with its parent.
    let spawns = state.rows(child_id, Table::ContextTransfers)?;
    let sent: Vec<Value> = state
        .rows(parent_id, Table::ContextTransfers)?
        .into_iter()
        .filter(|transfer| {
            text(transfer, "type") == "subagent_result"
                && transfer["sourceThreadId"] == task["childThreadId"]
                && text(transfer, "targetThreadId") == parent_id
        })
        .collect();

    let has_result = !task["result"].is_null();
    let child_run = original_run(&runs, &spawns, task);
    let progress = delegated_progress(
        &runs,
        &records.messages,
        &subagents,
        &provider_threads,
        !has_result && !set(task, "cancelledRunId"),
    );
    let followups = child_run
        .filter(|run| run["delegatedTaskId"] == task["id"])
        .map(|_| task_runs(&runs, &records.messages, task_id));
    let task_run = match &followups {
        Some(own) if set(task, "cancelledRunId") => result_run(own, &[]),
        Some(own) => result_run(own, &records.messages),
        None => progress.result_run,
    };
    let task_work = match &followups {
        Some(_) if !terminal(task_status(task_run)) => "working",
        Some(own) if awaits_work(own, &subagents, &provider_threads) => "waiting_for_children",
        Some(_) => "result_available",
        None if progress.working => "working",
        None if progress.result_available => "result_available",
        None => "waiting_for_children",
    };
    let held_for_restart = !has_result
        && task_work == "result_available"
        && result_pending(
            state,
            child_id,
            child_run.and_then(|run| run["delegatedTaskId"].as_str()),
        )?;
    let terminal_run = latest_terminal_run(
        &runs,
        &records.messages,
        child_run,
        task_run.filter(|_| held_for_restart),
    );
    let work_state = if has_result {
        "result_available"
    } else if held_for_restart {
        "working"
    } else {
        task_work
    };
    let run_status = task_status(task_run.or(child_run));
    let status = if has_result {
        let settled = text(task, "status");
        if terminal(settled) {
            settled
        } else {
            task_status(child_run)
        }
    } else if work_state == "result_available" {
        // A cancelled task's finished turn settles it as interrupted.
        if set(task, "cancelledRunId") && run_status == "completed" {
            "interrupted"
        } else {
            run_status
        }
    } else if matches!(run_status, "queued" | "starting") {
        run_status
    } else {
        "running"
    };

    let same =
        |a: Option<&Value>, b: Option<&Value>| a.zip(b).is_some_and(|(a, b)| a["id"] == b["id"]);
    let summary_run = task_run.filter(|_| !has_result && terminal(status));
    let latest_summary_run = terminal_run.filter(|run| {
        can_expose(run) && !same(Some(run), child_run) && !same(Some(run), summary_run)
    });
    let every: Vec<&Value> = runs.iter().collect();
    // Only the task's own result looks back for its report.
    let result_text = |run: &Value| {
        let report_from: &[&Value] = if !has_result && same(task_run, Some(run)) {
            &every
        } else {
            &[]
        };
        result_for_run(&records, report_from, run).text
    };
    let summary = match summary_run {
        Some(run) => json!(result_text(run)),
        None => task["result"].clone(),
    };
    let latest_summary = latest_summary_run.map_or(Value::Null, |run| json!(result_text(run)));

    let transfer_of_run = |run: Option<&Value>| {
        let run = run.filter(|run| can_expose(run))?;
        sent.iter()
            .find(|transfer| transfer["sourcePoint"]["runId"] == run["id"])
            .or_else(|| {
                same(Some(run), child_run)
                    .then(|| {
                        sent.iter()
                            .find(|transfer| !set(&transfer["sourcePoint"], "runId"))
                    })
                    .flatten()
            })
    };
    let original_untagged = child_run.is_none_or(|run| !set(run, "delegatedTaskId"));
    let task_transfer =
        sent.iter()
            .find(|transfer| match transfer["sourcePoint"]["runId"].as_str() {
                Some(run_id) => {
                    child_run.is_some_and(|run| run["id"] == run_id)
                        || by_id(&runs, run_id).is_some_and(|run| {
                            run["delegatedTaskId"] == task["id"]
                                || (original_untagged && !set(run, "delegatedTaskId"))
                        })
                }
                None => original_untagged,
            });
    let transfer_id = task_transfer.map_or(Value::Null, |transfer| transfer["id"].clone());
    let latest_transfer_id =
        transfer_of_run(terminal_run).map_or(Value::Null, |transfer| transfer["id"].clone());
    let execution_run = if has_result {
        task_transfer
            .and_then(|transfer| transfer["sourcePoint"]["runId"].as_str())
            .and_then(|id| by_id(&runs, id))
            .or(child_run)
    } else {
        task_run.or(child_run)
    };
    let selection = execution_run
        .map(|run| &run["modelSelection"])
        .filter(|selection| !selection.is_null())
        .or_else(|| Some(&thread["modelSelection"]).filter(|selection| !selection.is_null()))
        .cloned()
        .unwrap_or_else(
            || json!({ "instanceId": task["providerInstanceId"], "model": task["model"] }),
        );
    let terminal_status = terminal_run
        .map(|run| task_status(Some(run)))
        .filter(|status| terminal(status));
    let pending_children = runs.iter().any(|run| {
        !finished(run)
            && !(text(run, "status") == "queued" && flag(run, "queueHeld"))
            && child_run.is_none_or(|child| int(run, "ordinal") > int(child, "ordinal"))
    });
    let recovered = match task_run {
        Some(run) => awaits_recovered_question(state, run)?,
        None => false,
    };
    let has_question = !terminal(status)
        && (recovered
            || requests.iter().any(|request| {
                text(request, "kind") == "user_input"
                    && text(request, "status") == "pending"
                    && request["responseCapability"]["type"] == "live"
            }));
    let disposed = text(&task["completionDelivery"], "state") == "disposed";
    let approval = if terminal(status) || disposed {
        Value::Null
    } else {
        let nodes = state.rows(child_id, Table::Nodes)?;
        pending_approval(&runs, &nodes, &requests, task_id, child_run)
    };
    let ends_wait = has_question || !approval.is_null() || terminal(status);
    let same_summary = latest_summary == summary;
    let same_transfer = latest_transfer_id == transfer_id;

    let mut result = json!({
        "taskId": task["id"],
        "childThreadId": task["childThreadId"],
        "childThreadTitle": thread["title"],
        "childRunId": child_run.map(|run| &run["id"]),
        "childNodeId": task["id"],
        "status": status,
        "workState": work_state,
        "hasPendingChildRuns": pending_children,
        "providerInstanceId": selection["instanceId"],
        "model": selection["model"],
        "executedModel": executed_model(&records.provider_turns, execution_run),
        "options": selection.get("options").cloned().unwrap_or_else(|| json!([])),
        "summary": summary,
        "resultContextTransferId": transfer_id,
        "latestTerminalRunId": terminal_run.map(|run| &run["id"]),
        "latestTerminalStatus": terminal_status,
        "latestTerminalSummary": if same_summary { Value::Null } else { latest_summary },
        "latestTerminalResultContextTransferId":
            if same_transfer { Value::Null } else { latest_transfer_id },
        "hasPendingQuestion": has_question,
        "pendingApproval": approval,
        "waitTimedOut": wait_timed_out,
    });
    if !ends_wait && !disposed {
        result["next"] = json!(RUNNING_TASK_NEXT);
    }
    Ok(result)
}
