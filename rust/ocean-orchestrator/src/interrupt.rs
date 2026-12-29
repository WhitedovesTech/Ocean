//! `run.interrupt` and the settle that follows a provider's Stop.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, ids, not_supported, rejected, rules::*, state::Table,
};

pub(crate) const STOPPED_BY_USER: &str = "Stopped by user";

fn not_interruptible(run_id: &str) -> Refusal {
    rejected(format!("Run {run_id} is not interruptible."))
}

fn run_meta<'a>(run: &'a Value, node_id: &'a str) -> Meta<'a> {
    Meta::run(text(run, "id"), text(run, "providerInstanceId")).node(node_id)
}

/// Background work a Stop would also have to end.
fn has_background_work(
    state: &dyn State,
    thread: &Value,
    runs: &[Value],
    run_id: &str,
) -> Result<bool, Refusal> {
    let thread_id = text(thread, "id");
    let pending_tasks = state
        .rows(thread_id, Table::ProviderThreads)?
        .iter()
        .any(|provider| {
            provider
                .get("pendingBackgroundTasks")
                .and_then(Value::as_array)
                .is_some_and(|tasks| !tasks.is_empty())
        });
    let open_items = state.rows(thread_id, Table::TurnItems)?.iter().any(|item| {
        matches!(
            text(item, "type"),
            "command_execution" | "dynamic_tool" | "subagent"
        ) && matches!(text(item, "status"), "pending" | "running" | "waiting")
            && (text(item, "runId") != run_id
                || !runs
                    .iter()
                    .any(|run| text(run, "id") == run_id && text(run, "status") == "running"))
    });
    Ok(pending_tasks || open_items)
}

/// Delegated tasks and their wakes have their own stop rules, not ported.
fn refuse_delegated_cohort(
    state: &dyn State,
    thread_id: &str,
    runs: &[Value],
) -> Result<(), Refusal> {
    let delegated = state
        .rows(thread_id, Table::Subagents)?
        .iter()
        .any(|task| text(task, "origin") == "app_owned")
        || runs.iter().any(|run| set(run, "delegatedCompletion"));
    if delegated {
        return Err(not_supported("stopping a run with delegated tasks"));
    }
    Ok(())
}

/// What Stop does beside the run itself.
fn stop_remaining_work(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread: &Value,
    runs: &[Value],
    run: &Value,
) -> Result<(), Refusal> {
    let thread_id = text(thread, "id");
    refuse_delegated_cohort(state, thread_id, runs)?;
    if flag(command, "holdQueue") {
        hold_stopped_thread(state, env, emit, thread, runs)?;
    }
    // A secret asked by the stopped run is no longer wanted.
    let now = env.now_iso();
    for item in state.rows(thread_id, Table::TurnItems)? {
        if text(&item, "type") == "secret_request"
            && text(&item, "runId") == text(run, "id")
            && text(&item, "status") == "waiting"
            && text(&item, "secretStatus") == "pending"
        {
            let mut payload = item.clone();
            payload["status"] = json!("cancelled");
            payload["secretStatus"] = json!("cancelled");
            payload["completedAt"] = json!(now);
            payload["updatedAt"] = json!(now);
            let meta = Meta {
                run_id: opt_text(run, "id"),
                node_id: opt_text(&item, "nodeId"),
                provider_instance_id: opt_text(run, "providerInstanceId"),
                driver: None,
            };
            emit.event(env, "turn-item.updated", thread_id, meta, payload);
        }
    }
    Ok(())
}

/// Stop holds the queue, so nothing starts behind the user's back.
fn hold_stopped_thread(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread: &Value,
    runs: &[Value],
) -> Result<(), Refusal> {
    let thread_id = text(thread, "id");
    if set(thread, "limitRecovery")
        || latest_executed_run(runs).is_some_and(|run| text(run, "status") == "failed")
    {
        return Err(not_supported(
            "stopping a thread with a usage limit to recover",
        ));
    }
    if thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .is_some_and(|links| links.iter().any(|link| set(link, "watch")))
    {
        return Err(not_supported(
            "stopping a thread that watches a pull request",
        ));
    }
    if runs
        .iter()
        .any(|run| text(run, "status") == "cancelled" && set(run, "restartContinuationOfRunId"))
    {
        return Err(not_supported(
            "stopping a thread with a restart continuation",
        ));
    }
    let messages = state.rows(thread_id, Table::Messages)?;
    for run in runs.iter().filter(|run| text(run, "status") == "queued") {
        if by_id(&messages, text(run, "userMessageId")).is_some_and(|m| set(m, "notification")) {
            return Err(not_supported("stopping a thread with queued notifications"));
        }
        if flag(run, "queueHeld") {
            continue;
        }
        let mut payload = run.clone();
        payload["queueHeld"] = json!(true);
        emit.event(
            env,
            "run.updated",
            thread_id,
            Meta::run(text(run, "id"), text(run, "providerInstanceId")),
            payload,
        );
    }
    Ok(())
}

fn request_item(
    state: &dyn State,
    command: &Value,
    now: &str,
    run: &Value,
    node: &Value,
    provider_thread: &Value,
    provider_turn: Option<&Value>,
) -> Result<Value, Refusal> {
    let thread_id = text(run, "threadId");
    let mut item = json!({
        "id": ids::run_signal_turn_item(text(run, "id"), "interrupt-request"),
        "threadId": thread_id,
        "runId": run["id"],
        "nodeId": node["id"],
        "providerThreadId": provider_thread["id"],
        "providerTurnId": provider_turn.map_or(Value::Null, |turn| turn["id"].clone()),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": state.next_turn_item_ordinal(thread_id)?,
        "status": "completed",
        "title": "Interrupt requested",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "run_interrupt_request",
        "message": opt_text(command, "reason").unwrap_or(STOPPED_BY_USER),
    });
    if let Some(stopped_by) = command.get("stoppedBy") {
        item["stoppedBy"] = stopped_by.clone();
    }
    Ok(item)
}

/// Stops an active run: at once when its provider turn has not begun,
/// otherwise by asking the provider.
pub(crate) fn interrupt(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let thread = state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    let runs = hold_run_awaiting_capture(state, state.rows(thread_id, Table::Runs)?)?;
    let run = by_id(&runs, run_id).ok_or_else(|| not_interruptible(run_id))?;
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let (Some(root_node), Some(provider_thread)) = (
        by_id(&nodes, text(run, "rootNodeId")),
        by_id(&provider_threads, text(run, "providerThreadId")),
    ) else {
        return Err(not_interruptible(run_id));
    };
    let status = text(run, "status");
    if !is_active_run(run) && has_background_work(state, &thread, &runs, run_id)? {
        return Err(not_supported("stopping background work"));
    }
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let provider_turn = turns.iter().rfind(|turn| {
        text(turn, "runAttemptId") == text(run, "activeAttemptId")
            && (status == "running" || text(turn, "status") == "running")
    });
    let node_id = text(root_node, "id").to_string();
    let now = env.now_iso();
    let Some(provider_turn) = provider_turn else {
        if !matches!(status, "preparing" | "starting" | "running") {
            // Force stop picked this run before it settled.
            if flag(command, "allowAlreadySettled") && !is_active_run(run) && status != "queued" {
                return Ok(());
            }
            return Err(not_interruptible(run_id));
        }
        let attempts = state.rows(thread_id, Table::Attempts)?;
        let attempt = by_id(&attempts, text(run, "activeAttemptId"))
            .ok_or_else(|| rejected(format!("Run {run_id} has no active attempt to interrupt.")))?;
        let request = request_item(state, command, &now, run, root_node, provider_thread, None)?;
        let ordinal = int(&request, "ordinal");
        let result = json!({
            "id": ids::run_signal_turn_item(run_id, "interrupt-result"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": provider_thread["id"],
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": request["id"],
            "ordinal": ordinal + 1,
            "status": "interrupted",
            "title": "Interrupted",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "run_interrupt_result",
            "message": "Run interrupted before provider start",
        });
        for item in [request, result] {
            emit.event(
                env,
                "turn-item.updated",
                thread_id,
                run_meta(run, &node_id),
                item,
            );
        }
        for item in state.rows(thread_id, Table::TurnItems)? {
            if text(&item, "runId") == run_id
                && text(&item, "type") == "command_execution"
                && text(&item, "input") == "Preparing workspace"
                && text(&item, "status") == "running"
            {
                let mut payload = item.clone();
                payload["status"] = json!("interrupted");
                payload["title"] = json!("Workspace preparation interrupted");
                payload["output"] = json!(
                    opt_text(command, "reason").unwrap_or("Interrupted before provider start")
                );
                payload["completedAt"] = json!(now);
                payload["updatedAt"] = json!(now);
                emit.event(
                    env,
                    "turn-item.updated",
                    thread_id,
                    run_meta(run, &node_id),
                    payload,
                );
                break;
            }
        }
        for (event_type, record) in [
            ("run-attempt.updated", attempt),
            ("node.updated", root_node),
            ("run.updated", run),
        ] {
            let mut payload = record.clone();
            payload["status"] = json!("interrupted");
            payload["completedAt"] = json!(now);
            emit.event(env, event_type, thread_id, run_meta(run, &node_id), payload);
        }
        stop_remaining_work(state, command, env, emit, &thread, &runs, run)?;
        if let Some(scope_id) = opt_text(root_node, "checkpointScopeId") {
            emit.capture_effect(thread_id, run_id, scope_id);
        }
        emit.cancel_effects(
            vec![thread_id.to_string()],
            &["provider-turn.start", "provider-turn.restart"],
            format!("Run {run_id} was interrupted before its provider turn started."),
        );
        return Ok(());
    };
    let Some(session_id) = opt_text(provider_thread, "providerSessionId")
        .filter(|id| env.live_sessions.iter().any(|live| live.id == *id))
    else {
        // The turn is settled here when its provider process is gone.
        return Err(not_supported(
            "stopping a run whose provider session is gone",
        ));
    };
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let interrupts = by_id(&sessions, session_id)
        .and_then(|session| session.get("capabilities"))
        .and_then(|capabilities| capabilities.get("turns"))
        .is_some_and(|turns| flag(turns, "supportsInterrupt"));
    if !interrupts {
        return Err(rejected(format!(
            "{} cannot stop a run once it has started.",
            crate::messages::provider_display_name(text(run, "providerInstanceId"))
        )));
    }
    let request = request_item(
        state,
        command,
        &now,
        run,
        root_node,
        provider_thread,
        Some(provider_turn),
    )?;
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        run_meta(run, &node_id),
        request,
    );
    stop_remaining_work(state, command, env, emit, &thread, &runs, run)?;
    emit.effect(
        thread_id,
        text(provider_turn, "id"),
        json!({
            "type": "provider-turn.interrupt",
            "providerSessionId": session_id,
            "providerThreadId": provider_thread["id"],
            "providerTurnId": provider_turn["id"],
        }),
    );
    Ok(())
}

/// `thread.stop`: stops the running turn, or records the Stop where no turn
/// can be interrupted and holds the queue.
pub(crate) fn stop_thread(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    if set(&thread, "deletedAt") {
        return Ok(());
    }
    let runs = hold_run_awaiting_capture(state, state.rows(thread_id, Table::Runs)?)?;
    refuse_delegated_cohort(state, thread_id, &runs)?;
    let target = runs
        .iter()
        .rfind(|run| matches!(text(run, "status"), "preparing" | "starting" | "running"));
    if target.is_none() && has_background_work(state, &thread, &runs, "")? {
        return Err(not_supported("stopping background work"));
    }
    if let Some(target) = target {
        let mut request = json!({
            "type": "run.interrupt",
            "commandId": command["commandId"],
            "threadId": thread_id,
            "runId": target["id"],
            "holdQueue": true,
        });
        for key in ["reason", "stoppedBy"] {
            if let Some(value) = command.get(key) {
                request[key] = value.clone();
            }
        }
        let mut stopping = Emitter::new(emit.command_id());
        match interrupt(state, &request, env, &mut stopping) {
            Ok(()) => {
                emit.append(stopping);
                return Ok(());
            }
            Err(Refusal::Rejected(_)) => {}
            Err(other) => return Err(other),
        }
    }
    let now = env.now_iso();
    let executed = latest_executed_run(&runs)
        .filter(|run| !matches!(text(run, "status"), "preparing" | "starting" | "running"));
    let reached = target.into_iter().chain(
        executed.filter(|run| target.is_none_or(|target| text(target, "id") != text(run, "id"))),
    );
    let mut ordinal = state.next_turn_item_ordinal(thread_id)?;
    for run in reached {
        let (Some(node_id), Some(provider_thread_id)) = (
            opt_text(run, "rootNodeId"),
            opt_text(run, "providerThreadId"),
        ) else {
            continue;
        };
        if stop_reached_run(state, thread_id, text(run, "id"))? {
            continue;
        }
        let ended = target.is_none_or(|target| text(target, "id") != text(run, "id"));
        if ended && set(run, "restartCancelledBackgroundWork") {
            return Err(not_supported("stopping a run a restart may continue"));
        }
        let mut item = request_item(
            state,
            command,
            &now,
            run,
            &json!({ "id": node_id }),
            &json!({ "id": provider_thread_id }),
            None,
        )?;
        item["ordinal"] = json!(ordinal);
        ordinal += 1;
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            run_meta(run, node_id),
            item,
        );
        if ended {
            emit.mark_cleanup();
        }
    }
    // A native subagent whose record stayed active after its item ended.
    if target.is_none() {
        let items = state.rows(thread_id, Table::TurnItems)?;
        let stale = state.rows(thread_id, Table::Subagents)?.iter().any(|task| {
            text(task, "origin") == "provider_native"
                && set(task, "runId")
                && matches!(text(task, "status"), "pending" | "running" | "waiting")
                && !items.iter().any(|item| {
                    text(item, "type") == "subagent" && item["subagentId"] == task["id"]
                })
        });
        if stale {
            return Err(not_supported("ending a native subagent"));
        }
    }
    hold_stopped_thread(state, env, emit, &thread, &runs)
}

/// After a provider confirmed a Stop: nothing is left to settle once the run
/// ended and no other work is open.
pub(crate) fn settle_background_work(state: &dyn State, command: &Value) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    if set(command, "subagent") {
        return Err(not_supported("ending a stopped subagent"));
    }
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&turns, text(command, "providerTurnId"))
        .and_then(|turn| by_id(&attempts, text(turn, "runAttemptId")))
        .and_then(|attempt| by_id(&runs, text(attempt, "runId")))
    else {
        return Ok(());
    };
    if text(run, "status") == "running" {
        return Err(not_supported("settling a run its provider never ended"));
    }
    if runs.iter().any(is_active_run) {
        return Ok(());
    }
    let open = state.rows(thread_id, Table::TurnItems)?.iter().any(|item| {
        matches!(
            text(item, "type"),
            "command_execution" | "dynamic_tool" | "subagent" | "assistant_message" | "reasoning"
        ) && matches!(text(item, "status"), "pending" | "running" | "waiting")
    });
    if open {
        return Err(not_supported("ending background work"));
    }
    Ok(())
}
