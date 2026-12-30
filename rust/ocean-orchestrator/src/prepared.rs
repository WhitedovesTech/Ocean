//! `prepared-run.*`: a run that waits for its workspace. The server prepares
//! the folder; these commands record how far it got.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, ids, messages::checkpoint_cwd, not_supported,
    rejected, rules::*, state::Table,
};

const INPUT: &str = "Preparing workspace";
const FAILURE_CODE: &str = "workspace_preparation_failed";

/// Commands this module decides.
pub(crate) fn handles(command_type: &str) -> bool {
    matches!(
        command_type,
        "prepared-run.release"
            | "prepared-run.progress"
            | "prepared-run.fail"
            | "prepared-run.retry"
    )
}

/// The records of a run whose workspace is being prepared.
struct Prepared {
    run: Value,
    attempt: Value,
    root_node: Value,
    provider_thread: Value,
    item: Value,
}

fn find(rows: Vec<Value>, id: &Value) -> Option<Value> {
    rows.into_iter().find(|row| &row["id"] == id)
}

fn prepared(
    state: &dyn State,
    thread_id: &str,
    run_id: &str,
    retry: bool,
) -> Result<Option<Prepared>, Refusal> {
    let run = find(state.rows(thread_id, Table::Runs)?, &json!(run_id));
    let Some(run) = run.filter(|run| {
        if retry {
            matches!(text(run, "status"), "failed" | "interrupted")
        } else {
            text(run, "status") == "preparing"
        }
    }) else {
        return Ok(None);
    };
    let attempt = find(
        state.rows(thread_id, Table::Attempts)?,
        &run["activeAttemptId"],
    );
    let root_node = find(state.rows(thread_id, Table::Nodes)?, &run["rootNodeId"]);
    let provider_thread = find(
        state.rows(thread_id, Table::ProviderThreads)?,
        &run["providerThreadId"],
    );
    let item = state
        .rows(thread_id, Table::TurnItems)?
        .into_iter()
        .find(|item| {
            text(item, "runId") == run_id
                && text(item, "type") == "command_execution"
                && text(item, "input") == INPUT
        });
    Ok(match (attempt, root_node, provider_thread, item) {
        (Some(attempt), Some(root_node), Some(provider_thread), Some(item)) => Some(Prepared {
            run,
            attempt,
            root_node,
            provider_thread,
            item,
        }),
        _ => None,
    })
}

fn patched(record: &Value, fields: Value) -> Value {
    let mut record = record.clone();
    if let (Some(target), Value::Object(fields)) = (record.as_object_mut(), fields) {
        target.extend(fields);
    }
    record
}

pub(crate) fn decide(
    state: &dyn State,
    command: &Value,
    command_type: &str,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let retry = command_type == "prepared-run.retry";
    let Some(thread) = state.thread(thread_id)? else {
        return Err(rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        )));
    };
    let handoff = &thread["handoff"];
    if retry && matches!(text(handoff, "state"), "departing" | "departed") {
        let label = text(handoff, "label");
        return Err(rejected(if text(handoff, "state") == "departed" {
            format!("This thread moved to {label}. Continue it there.")
        } else {
            format!("This thread is moving to {label}.")
        }));
    }
    let found = prepared(state, thread_id, run_id, retry)?;
    if retry {
        return retry_run(state, command, &thread, found, env, emit);
    }
    let Some(found) = found else {
        return Err(rejected(format!(
            "Run {run_id} is not awaiting workspace preparation."
        )));
    };
    let now = env.now_iso();
    let provider = text(&found.run, "providerInstanceId").to_string();
    let node_id = text(&found.root_node, "id").to_string();
    let meta = Meta::run(run_id, &provider).node(&node_id);
    match command_type {
        "prepared-run.progress" => {
            let title = if command["phase"] == json!("worktree") {
                "Preparing worktree"
            } else {
                "Starting setup script"
            };
            emit.event(
                env,
                "turn-item.updated",
                thread_id,
                meta,
                patched(&found.item, json!({ "title": title, "updatedAt": now })),
            );
        }
        "prepared-run.release" => {
            limits_of(env, &thread)?;
            // Node falls back to its own working folder, which means nothing here.
            let cwd = checkpoint_cwd(state, env, &thread)?
                .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?;
            let scope_id = ids::checkpoint_scope(thread_id, "root");
            let scope = json!({
                "id": scope_id,
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": node_id,
                "parentScopeId": null,
                "providerThreadId": found.provider_thread["id"],
                "kind": "root_run",
                "ordinalWithinParent": 0,
                "advancesAppRunCount": true,
                "cwd": cwd,
                "createdAt": now,
            });
            emit.event(
                env,
                "checkpoint-scope.created",
                thread_id,
                meta.clone(),
                scope,
            );
            emit.event(
                env,
                "node.updated",
                thread_id,
                meta.clone(),
                patched(&found.root_node, json!({ "checkpointScopeId": scope_id })),
            );
            emit.event(
                env,
                "turn-item.updated",
                thread_id,
                meta.clone(),
                patched(
                    &found.item,
                    json!({
                        "status": "completed",
                        "title": "Workspace ready",
                        "output": "Workspace preparation completed.",
                        "exitCode": 0,
                        "completedAt": now,
                        "updatedAt": now,
                    }),
                ),
            );
            emit.event(
                env,
                "run.updated",
                thread_id,
                meta,
                patched(&found.run, json!({ "status": "starting" })),
            );
            emit.effect(
                thread_id,
                run_id,
                json!({ "type": "provider-turn.start", "runId": run_id }),
            );
        }
        _ => fail(state, command, &found, env, emit)?,
    }
    Ok(())
}

/// A turn may not start above the machine's ceiling.
fn limits_of(env: &Env<'_>, thread: &Value) -> Result<(), Refusal> {
    crate::limits::refuse_turn_above_ceiling(env, text(thread, "runtimeMode"))
}

fn fail(
    state: &dyn State,
    command: &Value,
    found: &Prepared,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let now = env.now_iso();
    let provider = text(&found.run, "providerInstanceId");
    let node_id = text(&found.root_node, "id");
    let meta = Meta::run(run_id, provider).node(node_id);
    let ended = json!({ "status": "failed", "completedAt": now });
    emit.event(
        env,
        "run-attempt.updated",
        thread_id,
        meta.clone(),
        patched(&found.attempt, ended.clone()),
    );
    emit.event(
        env,
        "node.updated",
        thread_id,
        meta.clone(),
        patched(&found.root_node, ended.clone()),
    );
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        meta.clone(),
        patched(
            &found.item,
            json!({
                "status": "failed",
                "title": "Workspace preparation failed",
                "output": command["failure"]["message"],
                "exitCode": 1,
                "completedAt": now,
                "updatedAt": now,
            }),
        ),
    );
    let mut failure = command["failure"].clone();
    failure["code"] = json!(FAILURE_CODE);
    let ordinal = state.next_turn_item_ordinal(thread_id)?;
    let error = json!({
        "id": ids::turn_item_from_provider_item(
            text(&found.provider_thread, "driver"),
            &format!("workspace-preparation-failure:{run_id}"),
        ),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node_id,
        "providerThreadId": found.provider_thread["id"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "failed",
        "title": "Workspace preparation failed",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "error",
        "failure": failure,
    });
    emit.event(env, "turn-item.updated", thread_id, meta.clone(), error);
    emit.event(
        env,
        "run.updated",
        thread_id,
        meta,
        patched(&found.run, ended),
    );
    Ok(())
}

fn retry_run(
    state: &dyn State,
    command: &Value,
    thread: &Value,
    found: Option<Prepared>,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let items = state.rows(thread_id, Table::TurnItems)?;
    let failure = items.iter().find(|item| {
        text(item, "runId") == run_id
            && text(item, "type") == "error"
            && text(item, "status") == "failed"
            && text(&item["failure"], "code") == FAILURE_CODE
    });
    let retryable = found.as_ref().is_some_and(|found| {
        set(&found.run, "workspacePreparation")
            && if text(&found.run, "status") == "interrupted" {
                text(&found.run["workspacePreparation"], "type") == "worktree"
                    && !set(&found.run, "startedAt")
                    && text(&found.item, "status") == "interrupted"
            } else {
                failure.is_some()
            }
    });
    let Some(found) =
        found.filter(|_| retryable && !set(thread, "archivedAt") && !set(thread, "deletedAt"))
    else {
        return Err(rejected(format!(
            "Run {run_id} has no workspace preparation to retry."
        )));
    };
    let runs = state.rows(thread_id, Table::Runs)?;
    if runs
        .iter()
        .any(|run| text(run, "id") != run_id && is_active_run(run))
    {
        return Err(rejected("Another run is active on this thread."));
    }
    let now = env.now_iso();
    let provider = text(&found.run, "providerInstanceId");
    let node_id = text(&found.root_node, "id");
    let meta = Meta::run(run_id, provider).node(node_id);
    let stopped = text(&found.run, "status") == "interrupted";
    // Retry reuses the run, so an earlier Stop must stop applying to it.
    for item in items.iter().filter(|item| text(item, "runId") == run_id) {
        let is_failure = failure.is_some_and(|failure| failure["id"] == item["id"]);
        let is_stop = stopped
            && matches!(
                text(item, "type"),
                "run_interrupt_request" | "run_interrupt_result"
            );
        if is_failure || is_stop {
            emit.event(
                env,
                "turn-item.updated",
                thread_id,
                meta.clone(),
                patched(item, json!({ "status": "cancelled", "updatedAt": now })),
            );
        }
    }
    let mut running = patched(
        &found.item,
        json!({ "status": "running", "title": INPUT, "completedAt": null, "updatedAt": now }),
    );
    if let Some(running) = running.as_object_mut() {
        for key in ["output", "exitCode", "outputIndicatesFailure"] {
            running.remove(key);
        }
    }
    emit.event(env, "turn-item.updated", thread_id, meta.clone(), running);
    emit.event(
        env,
        "run-attempt.updated",
        thread_id,
        meta.clone(),
        patched(
            &found.attempt,
            json!({ "status": "pending", "completedAt": null }),
        ),
    );
    emit.event(
        env,
        "node.updated",
        thread_id,
        meta.clone(),
        patched(
            &found.root_node,
            json!({ "status": "pending", "completedAt": null }),
        ),
    );
    emit.event(
        env,
        "run.updated",
        thread_id,
        meta,
        patched(
            &found.run,
            json!({ "status": "preparing", "completedAt": null }),
        ),
    );
    // Messages held by this preparation follow the run again; a later run's
    // hold stays.
    if latest_executed_run(&runs).is_some_and(|run| text(run, "id") == run_id) {
        for run in &runs {
            if text(run, "status") != "queued" || run["queueHeld"] != json!(true) {
                continue;
            }
            emit.event(
                env,
                "run.updated",
                thread_id,
                Meta::run(text(run, "id"), text(run, "providerInstanceId")),
                patched(run, json!({ "queueHeld": false })),
            );
        }
    }
    Ok(())
}
