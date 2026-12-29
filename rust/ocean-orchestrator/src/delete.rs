//! `thread.delete`: the thread, its side chats and the subagents working for it
//! (`ThreadDeletion.ts` and `liveDeletionCascadeIds`).

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, not_supported, rejected, rules::*, state::Table,
};

const DELETED: &str = "Thread deleted.";

/// Parents come before their children.
fn cascade(state: &dyn State, thread_id: &str) -> Result<Vec<String>, Refusal> {
    let mut queue = vec![thread_id.to_string()];
    queue.extend(state.side_chats(thread_id)?);
    let mut visited: HashSet<String> = queue.iter().cloned().collect();
    let nested = state.nested_threads(thread_id)?;
    let mut index = 0;
    while index < queue.len() {
        for (child, parent) in &nested {
            if *parent == queue[index] && visited.insert(child.clone()) {
                queue.push(child.clone());
            }
        }
        index += 1;
    }
    Ok(queue.split_off(1))
}

/// The runs a deletion reads: the active ones, the latest and the latest to
/// execute. Older runs' cohorts stay as they are.
fn recent_runs(mut runs: Vec<Value>) -> Vec<Value> {
    let executed = |run: &Value| {
        text(run, "status") != "queued"
            && !(text(run, "status") == "cancelled" && !set(run, "startedAt"))
    };
    let mut kept: HashSet<String> = runs
        .iter()
        .filter(|run| is_active(run) || (executed(run) && !set(run, "completedAt")))
        .map(|run| text(run, "id").to_string())
        .collect();
    let latest = runs.iter().max_by_key(|run| int(run, "ordinal"));
    let last_executed = runs.iter().filter(|run| executed(run)).max_by_key(|run| {
        (
            !set(run, "completedAt"),
            text(run, "completedAt"),
            int(run, "ordinal"),
            text(run, "id"),
        )
    });
    kept.extend(
        latest
            .into_iter()
            .chain(last_executed)
            .map(|run| text(run, "id").to_string()),
    );
    runs.retain(|run| kept.contains(text(run, "id")));
    runs
}

fn is_active(run: &Value) -> bool {
    matches!(
        text(run, "status"),
        "preparing" | "queued" | "starting" | "running" | "waiting"
    )
}

fn patched(record: &Value, fields: Value) -> Value {
    let mut record = record.clone();
    if let (Some(target), Value::Object(fields)) = (record.as_object_mut(), fields) {
        target.extend(fields);
    }
    record
}

pub(crate) fn delete(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let cascaded = cascade(state, thread_id)?;
    // A message sent since the client looked keeps the thread.
    if command.get("onlyIfUnused").and_then(Value::as_bool) == Some(true)
        && (!state.rows(thread_id, Table::Runs)?.is_empty() || state.message_count(thread_id)? > 0)
    {
        return Ok(());
    }
    plan_deletion(state, thread_id, env, emit)?;
    for child in &cascaded {
        let mut part = Emitter::new(&format!("{}:cascade:{child}", emit.command_id()));
        plan_deletion(state, child, env, &mut part)?;
        emit.append(part);
    }
    let mut threads = vec![thread_id.to_string()];
    threads.extend(cascaded);
    // A continuation would hold off the purge, a late title would bring text
    // back, and a start still opening its session would attach it again.
    emit.cancel_effects(
        threads,
        &[
            "provider-runtime.continue",
            "thread-title.generate",
            "provider-turn.start",
            "provider-turn.restart",
            "provider-thread.rollback",
        ],
        DELETED.to_string(),
    );
    Ok(())
}

fn plan_deletion(
    state: &dyn State,
    thread_id: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let Some(thread) = state.thread(thread_id)? else {
        return Err(rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        )));
    };
    let now = env.now_iso();
    let mut runs = recent_runs(state.rows(thread_id, Table::Runs)?);
    let provider = text(&thread, "providerInstanceId");
    let deleted_at = if set(&thread, "deletedAt") {
        thread["deletedAt"].clone()
    } else {
        json!(now)
    };
    emit.event(
        env,
        "thread.deleted",
        thread_id,
        Meta::provider(provider),
        patched(
            &thread,
            json!({ "deletedAt": deleted_at, "titleRegeneration": null, "updatedAt": now }),
        ),
    );

    let active: Vec<Value> = runs.iter().filter(|run| is_active(run)).cloned().collect();
    let by_id: HashMap<&str, &Value> = active.iter().map(|run| (text(run, "id"), run)).collect();
    for run in &active {
        let cancelled = patched(
            run,
            json!({ "status": "cancelled", "queuePosition": null, "completedAt": now }),
        );
        emit.event(
            env,
            "run.updated",
            thread_id,
            Meta::run(text(run, "id"), text(run, "providerInstanceId")),
            cancelled.clone(),
        );
        if let Some(stored) = runs.iter_mut().find(|stored| stored["id"] == run["id"]) {
            *stored = cancelled;
        }
    }
    let cancel =
        |record: &Value| patched(record, json!({ "status": "cancelled", "completedAt": now }));
    let attempts = state.rows(thread_id, Table::Attempts)?;
    for attempt in &attempts {
        let Some(run) = by_id.get(text(attempt, "runId")) else {
            continue;
        };
        if matches!(text(attempt, "status"), "pending" | "running") {
            emit.event(
                env,
                "run-attempt.updated",
                thread_id,
                Meta::run(text(run, "id"), text(run, "providerInstanceId"))
                    .node(text(attempt, "rootNodeId")),
                cancel(attempt),
            );
        }
    }
    for node in state.rows(thread_id, Table::Nodes)? {
        let Some(run) = by_id.get(text(&node, "runId")) else {
            continue;
        };
        if matches!(text(&node, "status"), "pending" | "running" | "waiting") {
            emit.event(
                env,
                "node.updated",
                thread_id,
                Meta::run(text(run, "id"), text(run, "providerInstanceId")).node(text(&node, "id")),
                cancel(&node),
            );
        }
    }
    for turn in state.rows(thread_id, Table::ProviderTurns)? {
        let run = attempts
            .iter()
            .find(|attempt| attempt.get("id") == turn.get("runAttemptId"))
            .and_then(|attempt| by_id.get(text(attempt, "runId")));
        let Some(run) = run else { continue };
        if matches!(text(&turn, "status"), "pending" | "running") {
            emit.event(
                env,
                "provider-turn.updated",
                thread_id,
                Meta::run(text(run, "id"), text(run, "providerInstanceId"))
                    .node(text(&turn, "nodeId")),
                cancel(&turn),
            );
        }
    }
    for request in state.rows(thread_id, Table::RuntimeRequests)? {
        if text(&request, "status") != "pending" {
            continue;
        }
        emit.event(
            env,
            "runtime-request.updated",
            thread_id,
            Meta::default().node(text(&request, "nodeId")),
            patched(
                &request,
                json!({
                    "status": "cancelled",
                    "responseCapability": {
                        "type": "not_resumable",
                        "reason": "The thread was deleted.",
                    },
                    "resolvedAt": now,
                }),
            ),
        );
    }
    dispose_cohorts(state, thread_id, &runs, env, emit)?;

    for session in state.rows(thread_id, Table::ProviderSessions)? {
        // An errored session can still own a reusable live runtime.
        if text(&session, "status") == "stopped" {
            continue;
        }
        let session_id = text(&session, "id");
        emit.event(
            env,
            "provider-session.detached",
            thread_id,
            Meta::provider(text(&session, "providerInstanceId")).driver(text(&session, "driver")),
            json!({ "providerSessionId": session_id, "detachedAt": now, "reason": DELETED }),
        );
        emit.effect(
            thread_id,
            session_id,
            json!({
                "type": "provider-session.detach",
                "providerSessionId": session_id,
                "detail": DELETED,
                "revokeMcpCredential": true,
            }),
        );
    }
    for effect in [
        "scheduled-tasks.cleanup",
        "terminal.cleanup",
        "preview.cleanup",
    ] {
        emit.effect(thread_id, "", json!({ "type": effect }));
    }
    let Some(attachment_ids) = state.attachment_ids(thread_id)? else {
        return Err(not_supported(
            "deleting a thread that stored rendered pages",
        ));
    };
    if !attachment_ids.is_empty() {
        emit.effect(
            thread_id,
            "",
            json!({ "type": "attachment.cleanup", "attachmentIds": attachment_ids }),
        );
    }
    emit.effect(thread_id, "", json!({ "type": "thread-content.purge" }));
    Ok(())
}

/// Delegated results nobody will read now.
fn dispose_cohorts(
    state: &dyn State,
    thread_id: &str,
    runs: &[Value],
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let mut cohort_runs: Vec<&str> = runs
        .iter()
        .filter(|run| run.get("delegatedCompletion").is_some())
        .map(|run| text(run, "id"))
        .collect();
    for task in &subagents {
        let run_id = text(task, "runId");
        if text(task, "origin") == "app_owned"
            && !run_id.is_empty()
            && !cohort_runs.contains(&run_id)
        {
            cohort_runs.push(run_id);
        }
    }
    for run_id in cohort_runs {
        let Some(parent) = runs.iter().find(|run| text(run, "id") == run_id) else {
            continue;
        };
        let generation = parent["delegatedCompletion"]
            .get("nextGeneration")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!(1));
        let provider = text(parent, "providerInstanceId");
        let mut meta = Meta::run(run_id, provider);
        meta.node_id = opt_text(parent, "rootNodeId");
        emit.event(
            env,
            "run.updated",
            thread_id,
            meta,
            patched(
                parent,
                json!({
                    "delegatedCompletion": {
                        "disposition": "disposed",
                        "nextGeneration": generation,
                        "delivery": null,
                    },
                }),
            ),
        );
        for task in &subagents {
            if text(task, "origin") != "app_owned"
                || text(task, "runId") != run_id
                || matches!(
                    text(&task["completionDelivery"], "state"),
                    "acknowledged" | "delivered" | "disposed"
                )
            {
                continue;
            }
            emit.event(
                env,
                "subagent.updated",
                thread_id,
                Meta::run(run_id, text(task, "providerInstanceId"))
                    .node(text(task, "id"))
                    .driver(text(task, "driver")),
                patched(
                    task,
                    json!({
                        "completionDelivery": { "state": "disposed", "observedByRunId": null },
                        "updatedAt": env.now_iso(),
                    }),
                ),
            );
        }
    }
    Ok(())
}
