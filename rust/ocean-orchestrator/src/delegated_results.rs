//! What a delegated child's run means for its parent: the task's status while
//! it goes on, and its result once it ends, as `finalizeAppOwnedSubagent` in
//! `Orchestrator.ts` and `subagentResultForRun`.

use serde_json::{Value, json};

use crate::{
    Env, Plan, Refusal, State,
    delegated_delivery::{Parent, plan_wake},
    emit::{Emitter, Meta},
    ids,
    progress::{background_work_holds, delegated_progress, subagent_holds},
    rules::*,
    state::Table,
};

fn awaited_work(work: &Value) -> bool {
    flag(work, "awaited") || !matches!(text(work, "kind"), "shell" | "monitor")
}

/// A run a restart cut off with awaited work did not complete it.
pub(crate) fn run_outcome(run: &Value) -> &str {
    let status = text(run, "status");
    let lost = run["restartCancelledBackgroundWork"]
        .as_array()
        .is_some_and(|work| work.iter().any(awaited_work));
    if matches!(status, "completed" | "cancelled") && lost {
        "interrupted"
    } else {
        status
    }
}

fn terminal_status(status: &str) -> Option<&'static str> {
    match status {
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        "cancelled" | "rolled_back" => Some("cancelled"),
        "interrupted" => Some("interrupted"),
        _ => None,
    }
}

/// A follow-up task's runs: those tagged with it, and the untagged wakes for
/// subagents they started.
pub(crate) fn task_runs<'a>(
    runs: &'a [Value],
    messages: &[Value],
    task_id: &str,
) -> Vec<&'a Value> {
    let mut owned: Vec<&str> = runs
        .iter()
        .filter(|run| text(run, "delegatedTaskId") == task_id)
        .map(|run| text(run, "id"))
        .collect();
    let mut grew = !owned.is_empty();
    while grew {
        grew = false;
        for message in messages {
            let Some(run_id) = message["runId"].as_str() else {
                continue;
            };
            let untagged = by_id(runs, run_id).is_some_and(|run| !set(run, "delegatedTaskId"));
            if untagged
                && !owned.contains(&run_id)
                && owned.contains(&text(&message["delegatedCompletion"], "parentRunId"))
            {
                owned.push(run_id);
                grew = true;
            }
        }
    }
    runs.iter()
        .filter(|run| owned.contains(&text(run, "id")))
        .collect()
}

/// A follow-up's latest run, passing over queued work it no longer waits on. A
/// held answer to its question is still its next work; a cancelled task passes
/// no messages, as it waits for none.
pub(crate) fn result_run<'a>(runs: &[&'a Value], messages: &[Value]) -> Option<&'a Value> {
    let mut ordered: Vec<&Value> = runs.to_vec();
    ordered.sort_by_key(|run| std::cmp::Reverse(int(run, "ordinal")));
    let awaited: Vec<&Value> = ordered
        .iter()
        .copied()
        .filter(|run| {
            !cancelled_before_start(run)
                && !(text(run, "status") == "queued"
                    && flag(run, "queueHeld")
                    && !messages.iter().any(|message| {
                        message["runId"] == run["id"]
                            && text(message, "id").starts_with("async-answer:")
                    }))
        })
        .collect();
    awaited
        .iter()
        .find(|run| is_active_run(run))
        .or_else(|| awaited.iter().find(|run| text(run, "status") == "queued"))
        .or_else(|| awaited.first())
        .or_else(|| ordered.first())
        .copied()
}

/// `delegatedTaskAwaitsWork`.
pub(crate) fn awaits_work(
    runs: &[&Value],
    subagents: &[Value],
    provider_threads: &[Value],
) -> bool {
    let ids: Vec<&str> = runs.iter().map(|run| text(run, "id")).collect();
    subagents
        .iter()
        .any(|task| ids.contains(&text(task, "runId")) && subagent_holds(task))
        || provider_threads.iter().any(|thread| {
            let own: Vec<Value> = thread["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|task| ids.contains(&text(task, "runId")))
                .cloned()
                .collect();
            background_work_holds(&Value::Array(own))
        })
}

/// The same task's completed runs before `run`, latest first: where its report
/// is when `run` completed without saying anything.
pub fn report_runs<'a>(runs: &'a [Value], messages: &[Value], run: &Value) -> Vec<&'a Value> {
    if text(run, "status") != "completed" {
        return Vec::new();
    }
    let woken: Vec<&str> = messages
        .iter()
        .filter(|message| {
            message["notification"]["source"]["kind"] == "monitor"
                && message["notification"]["outcome"] == "updated"
        })
        .filter_map(|message| message["runId"].as_str())
        .collect();
    let mut earlier: Vec<&Value> = runs
        .iter()
        .filter(|candidate| {
            candidate["id"] != run["id"]
                && set(candidate, "startedAt")
                && text(candidate, "status") != "rolled_back"
                && !(woken.contains(&text(candidate, "id"))
                    && matches!(text(candidate, "status"), "completed" | "queued"))
                && run_ran_after(run, candidate)
        })
        .collect();
    earlier.sort_by(|a, b| {
        if run_ran_after(a, b) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    });
    let end = earlier.iter().position(|candidate| {
        text(candidate, "status") != "completed"
            || candidate["delegatedTaskId"] != run["delegatedTaskId"]
    });
    if let Some(end) = end {
        earlier.truncate(end);
    }
    earlier
}

/// The item carrying a provider's stop reason for a run.
fn stop_notice<'a>(turn_items: &'a [Value], run: &Value) -> Option<&'a Value> {
    let run_id = text(run, "id");
    let wanted = [
        ids::run_signal_turn_item(run_id, "provider-stop-reason"),
        ids::run_signal_turn_item(run_id, "interrupt-result"),
    ];
    turn_items.iter().find(|item| {
        wanted.iter().any(|id| id == text(item, "id"))
            && text(item, "status") != "cancelled"
            && matches!(text(item, "type"), "system_notice" | "run_interrupt_result")
    })
}

/// Some agents report the model with its thinking level appended.
fn reports_requested(requested: &str, executed: &str) -> bool {
    executed == requested
        || executed
            .strip_prefix(requested)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|level| {
                matches!(
                    level,
                    "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                )
            })
}

pub(crate) struct Records {
    pub messages: Vec<Value>,
    pub turn_items: Vec<Value>,
    pub provider_turns: Vec<Value>,
}

pub(crate) struct Said {
    pub text: String,
    message_id: Value,
    turn_item_id: Value,
}

fn result_of_run(records: &Records, run: &Value) -> Said {
    let run_id = text(run, "id");
    let item = records
        .turn_items
        .iter()
        .filter(|item| {
            text(item, "runId") == run_id
                && text(item, "type") == "assistant_message"
                && !text(item, "text").trim().is_empty()
        })
        .max_by_key(|item| int(item, "ordinal"));
    let messages: Vec<&Value> = records
        .messages
        .iter()
        .filter(|message| {
            text(message, "runId") == run_id
                && text(message, "role") == "assistant"
                && !text(message, "text").trim().is_empty()
        })
        .collect();
    let message = item
        .and_then(|item| {
            messages
                .iter()
                .find(|message| message["id"] == item["messageId"])
        })
        .or_else(|| {
            messages.iter().max_by_key(|message| {
                (time_ms(message, "updatedAt"), time_ms(message, "createdAt"))
            })
        })
        .copied();
    let failure = (text(run, "status") == "failed")
        .then(|| {
            records
                .turn_items
                .iter()
                .filter(|item| text(item, "runId") == run_id && text(item, "type") == "error")
                .max_by_key(|item| int(item, "ordinal"))
        })
        .flatten();
    let report = message
        .map(|message| text(message, "text"))
        .or_else(|| item.map(|item| text(item, "text")));
    let said = match failure {
        Some(failure) => {
            let error = text(&failure["failure"], "message");
            match item.filter(|item| int(item, "ordinal") < int(failure, "ordinal")) {
                Some(_) => format!(
                    "{error}\n\nLast assistant message before the run failed:\n\n{}",
                    report.unwrap_or_default()
                ),
                None => error.to_string(),
            }
        }
        None => {
            let said = match report {
                Some(report) => report.to_string(),
                None if text(run, "status") == "completed" => {
                    "Child task completed without an assistant result.".to_string()
                }
                None => format!("Child task ended with status {}.", text(run, "status")),
            };
            match stop_notice(&records.turn_items, run) {
                Some(notice) => format!("{said}\n\n{}", text(notice, "message")),
                None => said,
            }
        }
    };
    let requested = text(&run["modelSelection"], "model");
    let executed = records
        .provider_turns
        .iter()
        .filter(|turn| turn["runAttemptId"] == run["activeAttemptId"])
        .max_by_key(|turn| int(turn, "ordinal"))
        .and_then(|turn| turn["model"].as_str())
        .filter(|executed| !reports_requested(requested, executed));
    let text_said = match executed {
        Some(executed) => format!(
            "Requested model {requested}; the provider reported running {executed}.\n\n{said}"
        ),
        None => said,
    };
    Said {
        text: text_said,
        message_id: match failure {
            Some(_) => Value::Null,
            None => message
                .map(|message| message["id"].clone())
                .or_else(|| item.map(|item| item["messageId"].clone()))
                .unwrap_or_default(),
        },
        turn_item_id: failure
            .or(item)
            .map(|item| item["id"].clone())
            .unwrap_or_default(),
    }
}

/// `subagentResultForRun`: a run that completed saying nothing is reported by
/// an earlier one of its task.
pub(crate) fn result_for_run(records: &Records, runs: &[&Value], run: &Value) -> Said {
    let result = result_of_run(records, run);
    if text(run, "status") != "completed"
        || !result.message_id.is_null()
        || !result.turn_item_id.is_null()
        || stop_notice(&records.turn_items, run).is_some()
    {
        return result;
    }
    let owned: Vec<Value> = runs.iter().map(|run| (*run).clone()).collect();
    for earlier in report_runs(&owned, &records.messages, run) {
        let report = result_of_run(records, earlier);
        if !report.message_id.is_null() || !report.turn_item_id.is_null() {
            return report;
        }
    }
    result
}

/// Whether a task's cancel covers `run`: the run it cancelled, or an earlier one
/// when the cancelled run never gave a result.
fn cancel_covers(runs: &[Value], messages: &[Value], cancelled: &Value, run: &Value) -> bool {
    let Some(cancelled_id) = cancelled.as_str() else {
        return false;
    };
    if run["id"] == cancelled_id {
        return true;
    }
    let Some(cancelled) = by_id(runs, cancelled_id).filter(|run| set(run, "completedAt")) else {
        return false;
    };
    let never = !set(cancelled, "startedAt")
        || (text(cancelled, "status") == "completed"
            && messages.iter().any(|message| {
                message["runId"] == cancelled["id"]
                    && message["notification"]["source"]["kind"] == "monitor"
                    && message["notification"]["outcome"] == "updated"
            }));
    never && run_ran_after(cancelled, run)
}

/// `awaitsRecoveredQuestion`: a restart cut the run while it asked a question,
/// which is now answered by message. Stop on the run ends the wait.
pub fn awaits_recovered_question(state: &dyn State, run: &Value) -> Result<bool, Refusal> {
    if text(run, "status") != "cancelled" {
        return Ok(false);
    }
    let thread_id = text(run, "threadId");
    let asking: Vec<Value> = state
        .rows(thread_id, Table::RuntimeRequests)?
        .into_iter()
        .filter(|request| {
            text(request, "status") == "pending"
                && text(request, "kind") == "user_input"
                && request["responseCapability"]["type"] == "message"
        })
        .collect();
    if asking.is_empty()
        || state
            .rows(thread_id, Table::TurnItems)?
            .iter()
            .any(|item| text(item, "type") == "run_interrupt_request" && item["runId"] == run["id"])
    {
        return Ok(false);
    }
    let nodes = state.rows(thread_id, Table::Nodes)?;
    Ok(asking.iter().any(|request| {
        nodes
            .iter()
            .any(|node| node["id"] == request["nodeId"] && node["runId"] == run["id"])
    }))
}

/// An unread steer, a recovered question or a restart continuation still to
/// come means the child has more to say about this run.
pub(crate) fn awaits_follow_up(
    state: &dyn State,
    turn_items: &[Value],
    runs: &[Value],
    own: &[&Value],
    result: &Value,
    task_cancelled: bool,
) -> Result<bool, Refusal> {
    if turn_items.iter().any(|item| {
        item["runId"] == result["id"]
            && text(item, "type") == "user_message"
            && text(item, "status") == "pending"
            && matches!(
                text(item, "inputIntent"),
                "steer" | "promoted_queued_to_steer"
            )
    }) {
        return Ok(true);
    }
    if !task_cancelled && awaits_recovered_question(state, result)? {
        return Ok(true);
    }
    let owned: Vec<&str> = own.iter().map(|run| text(run, "id")).collect();
    for run in runs {
        let relevant = if owned.contains(&text(run, "id")) {
            run["id"] == result["id"] || run_ran_after(run, result)
        } else {
            run["restartCancelledBackgroundWork"]
                .as_array()
                .is_some_and(|work| {
                    work.iter()
                        .any(|work| awaited_work(work) && owned.contains(&text(work, "runId")))
                })
        };
        if relevant
            && state
                .effect_unsettled(&format!("effect:restart-continuation:{}", text(run, "id")))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The child's records a finalisation reads.
struct Child {
    thread: Value,
    runs: Vec<Value>,
    messages: Vec<Value>,
    subagents: Vec<Value>,
    provider_threads: Vec<Value>,
    turn_items: Vec<Value>,
    provider_turns: Vec<Value>,
}

/// What to do after a child's records changed.
#[derive(Default)]
pub struct Finalised {
    /// Each is one commit.
    pub plans: Vec<Plan>,
    /// Parent runs whose wake is to be sent now.
    pub wakes: Vec<(String, String)>,
    /// A finished child's session that only it used, to let go of:
    /// `(result run, session)`.
    pub releases: Vec<(String, String)>,
}

/// `finalizeAppOwnedSubagent`: brings the parent's tasks for `child_id` up to
/// what its runs say. `sync_run_id` is the run that changed, when one did.
/// `id` names each commit's command.
pub fn finalise_child(
    state: &dyn State,
    child_id: &str,
    sync_run_id: Option<&str>,
    env: &mut Env<'_>,
) -> Result<Finalised, Refusal> {
    let mut done = Finalised::default();
    let Some(thread) = state.thread(child_id)? else {
        return Ok(done);
    };
    let lineage = &thread["lineage"];
    let parent_id = text(lineage, "parentThreadId").to_string();
    let node_id = text(&thread["forkedFrom"], "nodeId").to_string();
    if text(lineage, "relationshipToParent") != "subagent"
        || parent_id.is_empty()
        || thread["forkedFrom"]["type"] != "node"
    {
        return Ok(done);
    }
    // A transfer is read by its target; these are the child's to this parent.
    let sent: Vec<Value> = state
        .rows(&parent_id, Table::ContextTransfers)?
        .into_iter()
        .filter(|transfer| {
            text(transfer, "type") == "subagent_result"
                && text(transfer, "sourceThreadId") == child_id
        })
        .collect();
    let result_sent = !sent.is_empty();
    let open: Vec<Value> = state
        .rows(&parent_id, Table::Subagents)?
        .into_iter()
        .filter(|task| {
            text(task, "origin") == "app_owned"
                && text(task, "childThreadId") == child_id
                && !(!task["result"].is_null() && result_sent)
        })
        .collect();
    if open.is_empty() {
        return Ok(done);
    }
    let child = Child {
        runs: state.rows(child_id, Table::Runs)?,
        messages: state.rows(child_id, Table::Messages)?,
        subagents: state.rows(child_id, Table::Subagents)?,
        provider_threads: state.rows(child_id, Table::ProviderThreads)?,
        turn_items: state.rows(child_id, Table::TurnItems)?,
        provider_turns: state.rows(child_id, Table::ProviderTurns)?,
        thread,
    };
    let unsettled = open
        .iter()
        .any(|task| text(task, "id") == node_id && !set(task, "cancelledRunId"));
    let progress = delegated_progress(
        &child.runs,
        &child.messages,
        &child.subagents,
        &child.provider_threads,
        unsettled,
    );
    let cancel_awaits = progress.working && !progress.only_awaits_user_run;
    for task in &open {
        // A cancelled task does not wait for the work its cancel is stopping.
        let cancelled = set(task, "cancelledRunId");
        if text(task, "id") == node_id
            && if cancelled {
                cancel_awaits
            } else {
                !progress.result_available
            }
        {
            continue;
        }
        finalise_task(
            state,
            &child,
            task,
            &parent_id,
            &node_id,
            progress.result_run,
            &sent,
            sync_run_id,
            env,
            &mut done,
        )?;
    }
    Ok(done)
}

#[allow(clippy::too_many_arguments)]
fn finalise_task(
    state: &dyn State,
    child: &Child,
    task: &Value,
    parent_id: &str,
    node_id: &str,
    progress_run: Option<&Value>,
    sent: &[Value],
    sync_run_id: Option<&str>,
    env: &mut Env<'_>,
    done: &mut Finalised,
) -> Result<(), Refusal> {
    let child_id = text(&child.thread, "id");
    let task_id = text(task, "id");
    let own = task_runs(&child.runs, &child.messages, task_id);
    let child_run = if own.is_empty() {
        (task_id == node_id).then_some(progress_run).flatten()
    } else {
        let messages: &[Value] = if set(task, "cancelledRunId") {
            &[]
        } else {
            &child.messages
        };
        result_run(&own, messages)
    };
    let Some(child_run) = child_run else {
        return Ok(());
    };
    let child_run_id = text(child_run, "id");
    let mut outcome = run_outcome(child_run).to_string();
    let parent_scope = || Meta {
        run_id: task["runId"].as_str(),
        node_id: Some(task_id),
        ..Meta::default()
    };
    let now = env.now_iso();
    let Some(mut status) = terminal_status(&outcome) else {
        if !set(child_run, "delegatedTaskId") || Some(child_run_id) != sync_run_id {
            return Ok(());
        }
        // A held answer continues started work, so the task stays active for
        // Stop and cancel to reach.
        if flag(child_run, "queueHeld") && own.iter().any(|run| set(run, "startedAt")) {
            return Ok(());
        }
        let status = match text(child_run, "status") {
            "queued" if flag(child_run, "queueHeld") => "idle",
            "queued" => "pending",
            "waiting" => "waiting",
            _ => "running",
        };
        if !task["result"].is_null() || text(task, "status") == status {
            return Ok(());
        }
        let nodes = state.rows(parent_id, Table::Nodes)?;
        let items = state.rows(parent_id, Table::TurnItems)?;
        let mut emit = Emitter::new("");
        let mut updated = task.clone();
        updated["status"] = json!(status);
        updated["completedAt"] = Value::Null;
        updated["updatedAt"] = json!(now);
        let provider = text(task, "providerInstanceId");
        let meta = || Meta {
            provider_instance_id: Some(provider),
            ..parent_scope()
        };
        emit.event_at(env, &now, "subagent.updated", parent_id, meta(), updated);
        if let Some(node) = by_id(&nodes, task_id) {
            let mut node = node.clone();
            node["status"] = json!(status);
            node["completedAt"] = Value::Null;
            emit.event_at(env, &now, "node.updated", parent_id, meta(), node);
        }
        if let Some(item) = items
            .iter()
            .find(|item| text(item, "type") == "subagent" && text(item, "subagentId") == task_id)
        {
            let mut item = item.clone();
            item["status"] = json!(status);
            item["completedAt"] = Value::Null;
            item["updatedAt"] = json!(now);
            emit.event_at(env, &now, "turn-item.updated", parent_id, meta(), item);
        }
        done.plans.push(emit.finish());
        return Ok(());
    };
    // A follow-up ends with the work it awaits, as the original task does.
    let held: &[Value] = if set(task, "cancelledRunId") {
        &[]
    } else {
        &child.provider_threads
    };
    if awaits_work(&own, &child.subagents, held) {
        return Ok(());
    }
    let all: Vec<&Value> = child.runs.iter().collect();
    let asked: &[&Value] = if own.is_empty() { &all } else { &own };
    // A cancelled task's completed run ends it interrupted, as does one whose
    // turn its parent's Stop interrupted.
    let cancelled = cancel_covers(
        &child.runs,
        &child.messages,
        &task["cancelledRunId"],
        child_run,
    );
    if awaits_follow_up(
        state,
        &child.turn_items,
        &child.runs,
        asked,
        child_run,
        cancelled,
    )? {
        return Ok(());
    }
    let stopped = text(&task["completionDelivery"], "state") == "disposed"
        && child.turn_items.iter().any(|item| {
            item["runId"] == child_run["id"]
                && text(item, "type") == "run_interrupt_request"
                && set(item, "providerTurnId")
        });
    if (cancelled || stopped) && status == "completed" {
        outcome = "interrupted".to_string();
        status = "interrupted";
    }
    let forked_task = task_id == node_id;
    let existing = sent.iter().any(|transfer| {
        transfer["sourcePoint"]["runId"] == child_run["id"]
            || (forked_task && !set(&transfer["sourcePoint"], "runId"))
    });
    // Follow-ups can settle from one merged wake run, so another task's result
    // from it does not settle an open one.
    if existing && (forked_task || set(task, "completedAt")) {
        return Ok(());
    }
    let mut ended = child_run.clone();
    ended["status"] = json!(outcome);
    let records = Records {
        messages: child.messages.clone(),
        turn_items: child.turn_items.clone(),
        provider_turns: child.provider_turns.clone(),
    };
    let result = result_for_run(&records, &all, &ended);
    let parent_thread = state
        .thread(parent_id)?
        .ok_or_else(|| crate::rejected(format!("Thread {parent_id} was not found.")))?;
    let parent_runs = state.rows(parent_id, Table::Runs)?;
    let parent_messages = state.rows(parent_id, Table::Messages)?;
    let parent_tasks = state.rows(parent_id, Table::Subagents)?;
    let parent_run = task["runId"]
        .as_str()
        .and_then(|id| by_id(&parent_runs, id));
    let mut updated = task.clone();
    updated["providerThreadId"] = child_run["providerThreadId"].clone();
    updated["status"] = json!(status);
    updated["result"] = json!(result.text);
    updated["completedAt"] = json!(now);
    updated["updatedAt"] = json!(now);
    // The cancelling parent gets no wake.
    if cancelled {
        updated["cancelledRunId"] = child_run["id"].clone();
        updated["completionDelivery"] = json!({ "state": "disposed", "observedByRunId": null });
    }
    let parent = Parent {
        thread: &parent_thread,
        runs: &parent_runs,
        messages: &parent_messages,
        subagents: &parent_tasks,
    };
    let plan = plan_wake(&parent, parent_run, task, &updated, &now, &mut || {
        env.ids.uuid_v4()
    });
    let mut point = json!({ "threadId": child_id, "runId": child_run["id"] });
    if set(child_run, "checkpointId") {
        point["checkpointId"] = child_run["checkpointId"].clone();
    }
    if let Some(native) = by_id(&child.provider_threads, text(child_run, "providerThreadId"))
        && set(native, "nativeThreadRef")
    {
        point["providerThreadRef"] = native["nativeThreadRef"].clone();
    }
    if let Some(turn) = records
        .provider_turns
        .iter()
        .filter(|turn| turn["runAttemptId"] == child_run["activeAttemptId"])
        .max_by_key(|turn| int(turn, "ordinal"))
        && set(turn, "nativeTurnRef")
    {
        point["providerTurnRef"] = turn["nativeTurnRef"].clone();
    }
    if !result.turn_item_id.is_null() {
        point["turnItemId"] = result.turn_item_id.clone();
    }
    let transfer = json!({
        "id": ids::join_id(
            "context-transfer",
            &[
                "type",
                "subagent_result",
                "source-thread",
                child_id,
                "target-thread",
                parent_id,
                &env.ids.uuid_v4(),
            ],
        ),
        "type": "subagent_result",
        "sourceThreadId": child_id,
        "targetThreadId": parent_id,
        "sourcePoint": point,
        "basePoint": null,
        "sourceProviderInstanceId": child_run["providerInstanceId"],
        "targetProviderInstanceId": parent_run
            .map_or(&parent_thread["providerInstanceId"], |run| &run["providerInstanceId"]),
        "targetRunId": parent_run.map(|run| &run["id"]),
        "status": "consumed",
        "resolution": null,
        "createdBy": "system",
        "error": null,
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": now,
    });
    let nodes = state.rows(parent_id, Table::Nodes)?;
    let items = state.rows(parent_id, Table::TurnItems)?;
    let driver = text(task, "driver");
    let mut emit = Emitter::new("");
    emit.event_at(
        env,
        &now,
        "subagent.updated",
        parent_id,
        parent_scope().driver(driver),
        plan.task,
    );
    if let Some(run) = &plan.parent_run {
        let meta = Meta {
            run_id: run["id"].as_str(),
            node_id: run["rootNodeId"].as_str(),
            provider_instance_id: run["providerInstanceId"].as_str(),
            driver: None,
        };
        emit.event_at(env, &now, "run.updated", parent_id, meta, run.clone());
    }
    if let Some(message) = &plan.message {
        let meta = Meta {
            run_id: message["runId"].as_str(),
            node_id: message["nodeId"].as_str(),
            provider_instance_id: plan
                .parent_run
                .as_ref()
                .map_or(
                    &parent_thread["providerInstanceId"],
                    |run| &run["providerInstanceId"],
                )
                .as_str(),
            driver: None,
        };
        emit.event_at(
            env,
            &now,
            "message.updated",
            parent_id,
            meta,
            message.clone(),
        );
    }
    if let Some(node) = by_id(&nodes, task_id) {
        let meta = Meta {
            run_id: node["runId"].as_str(),
            node_id: node["id"].as_str(),
            driver: Some(driver),
            ..Meta::default()
        };
        let mut updated = node.clone();
        updated["status"] = json!(status);
        updated["providerThreadId"] = child_run["providerThreadId"].clone();
        updated["completedAt"] = json!(now);
        emit.event_at(env, &now, "node.updated", parent_id, meta, updated);
    }
    if let Some(item) = items
        .iter()
        .find(|item| text(item, "type") == "subagent" && text(item, "subagentId") == task_id)
    {
        let meta = Meta {
            run_id: item["runId"].as_str(),
            node_id: item["nodeId"].as_str(),
            driver: Some(driver),
            ..Meta::default()
        };
        let mut updated = item.clone();
        updated["status"] = json!(status);
        updated["result"] = json!(result.text);
        updated["completedAt"] = json!(now);
        updated["updatedAt"] = json!(now);
        emit.event_at(env, &now, "turn-item.updated", parent_id, meta, updated);
    }
    let transfer_meta = Meta {
        run_id: parent_run.and_then(|run| run["id"].as_str()),
        provider_instance_id: child_run["providerInstanceId"].as_str(),
        ..Meta::default()
    };
    emit.event_at(
        env,
        &now,
        "context-transfer.created",
        parent_id,
        transfer_meta,
        transfer,
    );
    done.plans.push(emit.finish());
    if plan.offer
        && let Some(run) = parent_run
    {
        done.wakes
            .push((parent_id.to_string(), text(run, "id").to_string()));
    }
    // A finished child otherwise keeps its process until the idle timeout.
    let progress = delegated_progress(
        &child.runs,
        &child.messages,
        &child.subagents,
        &child.provider_threads,
        false,
    );
    let listening = child.provider_threads.iter().any(|thread| {
        thread["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
    });
    if progress.result_available && !listening {
        for session in state.rows(child_id, Table::ProviderSessions)? {
            let shared = flag(
                &session["capabilities"]["sessions"],
                "supportsMultipleProviderThreadsPerSession",
            );
            if !shared && !matches!(text(&session, "status"), "stopped" | "error") {
                done.releases
                    .push((child_run_id.to_string(), text(&session, "id").to_string()));
            }
        }
    }
    Ok(())
}
