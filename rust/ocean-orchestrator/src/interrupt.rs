//! `run.interrupt` and the settle that follows a provider's Stop.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State,
    delegated_results::awaits_recovered_question,
    delegated_stop::{self, Disposal},
    emit::Meta,
    ids, not_supported,
    open_work::OpenWork,
    rejected,
    rules::*,
    run_execution::interrupt_result_item,
    state::Table,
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
    // Stopping a wake's run stops the turn that delegated, too.
    let messages = state.rows(thread_id, Table::Messages)?;
    let wake = by_id(&messages, text(run, "userMessageId"))
        .map(|message| &message["delegatedCompletion"])
        .filter(|completion| completion.is_object());
    let cohort_run = wake.map_or_else(
        || text(run, "id"),
        |completion| text(completion, "parentRunId"),
    );
    if flag(command, "holdQueue") {
        hold_stopped_thread(state, env, emit, thread, runs, Some(cohort_run))?;
    } else {
        let mut cohorts = vec![cohort_run];
        if cohort_run != text(run, "id") {
            cohorts.push(text(run, "id"));
        }
        for parent_run_id in cohorts {
            let how = Disposal {
                disposition: "stopped",
                cancel_queued: true,
                interrupted_wake: wake
                    .filter(|_| parent_run_id != text(run, "id"))
                    .map(|completion| &completion["taskIds"]),
            };
            dispose_stopped(state, env, emit, thread_id, parent_run_id, &how)?;
        }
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
    cohort_run: Option<&str>,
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
        // Node cancels a buffered provider wake; a wake of ours is disposed
        // with its cohort and every other notice waits with the queue.
        if by_id(&messages, text(run, "userMessageId"))
            .is_some_and(is_buffered_provider_notification)
        {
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
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let mut cohorts: Vec<String> = cohort_run.into_iter().map(String::from).collect();
    for run_id in delegated_stop::cohort_runs(runs, &subagents, |cohort| set(cohort, "delivery")) {
        if !cohorts.contains(&run_id) {
            cohorts.push(run_id);
        }
    }
    for parent_run_id in cohorts {
        let how = Disposal {
            disposition: "stopped",
            cancel_queued: true,
            interrupted_wake: None,
        };
        dispose_stopped(state, env, emit, thread_id, &parent_run_id, &how)?;
    }
    Ok(())
}

/// `disposeStoppedCompletionCohort`: only a run that delegated has a cohort.
fn dispose_stopped(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    parent_run_id: &str,
    how: &Disposal<'_>,
) -> Result<(), Refusal> {
    let delegated = state
        .rows(thread_id, Table::Runs)?
        .iter()
        .any(|run| run["id"] == parent_run_id && set(run, "delegatedCompletion"))
        || state
            .rows(thread_id, Table::Subagents)?
            .iter()
            .any(|task| text(task, "origin") == "app_owned" && task["runId"] == parent_run_id);
    if delegated {
        delegated_stop::dispose_cohort(state, thread_id, parent_run_id, how, env, emit)?;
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
            if awaits_recovered_question(state, run)? {
                let request =
                    request_item(state, command, &now, run, root_node, provider_thread, None)?;
                emit.event(
                    env,
                    "turn-item.updated",
                    thread_id,
                    run_meta(run, &node_id),
                    request,
                );
                return hold_stopped_thread(state, env, emit, &thread, &runs, None);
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
    // Queued after the interrupt, since a thread's effects run in order.
    let delegated = command["stopDelegatedTasks"] != false
        && state.rows(thread_id, Table::Subagents)?.iter().any(|task| {
            text(task, "origin") == "app_owned"
                && (set(task, "childThreadId") || set(task, "remoteChild"))
        });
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
                if delegated {
                    emit.stop_delegated_tasks(command);
                }
                return Ok(());
            }
            Err(Refusal::Rejected(_)) => {}
            Err(other) => return Err(other),
        }
    }
    let now = env.now_iso();
    let executed = latest_executed_run(&runs)
        .filter(|run| !matches!(text(run, "status"), "preparing" | "starting" | "running"));
    // A run a restart cut while it asked a question waits for the answer until
    // Stop reaches it.
    let mut asking = Vec::new();
    for run in &runs {
        if awaits_recovered_question(state, run)? {
            asking.push(run);
        }
    }
    let reached = target.into_iter().chain(executed.filter(|run| {
        target.is_none_or(|target| text(target, "id") != text(run, "id"))
            && !asking.iter().any(|asked| asked["id"] == run["id"])
    }));
    let reached = reached.chain(asking.iter().copied());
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
        // Stop ends no work of a run that only waits for an answer.
        let ended = target.is_none_or(|target| text(target, "id") != text(run, "id"))
            && !asking.iter().any(|asked| asked["id"] == run["id"]);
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
    hold_stopped_thread(state, env, emit, &thread, &runs, None)?;
    if delegated {
        emit.stop_delegated_tasks(command);
    }
    Ok(())
}

/// Ends a run its provider never reported the end of, as `settleInterruptedRun`:
/// its turn, attempt, open output and questions are interrupted, and its
/// checkpoint is captured.
fn settle_interrupted_run(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    run: &Value,
    attempt: &Value,
    turn: &Value,
) -> Result<(), Refusal> {
    let thread_id = text(run, "threadId");
    let run_id = text(run, "id");
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let Some(root) = by_id(&nodes, text(run, "rootNodeId")) else {
        return Ok(());
    };
    let node_id = text(root, "id").to_string();
    let now = env.now_iso();
    let ended = |row: &Value| {
        let mut row = row.clone();
        row["status"] = json!("interrupted");
        row["completedAt"] = json!(now);
        row
    };
    let providers = state.rows(thread_id, Table::ProviderThreads)?;
    let provider_thread = by_id(&providers, text(turn, "providerThreadId"));
    if text(turn, "status") == "running" {
        let meta = run_meta(run, &node_id);
        emit.event(env, "provider-turn.updated", thread_id, meta, ended(turn));
    }
    // An attempt that already ended keeps its status.
    if text(attempt, "status") == "running" {
        let meta = run_meta(run, &node_id);
        emit.event(env, "run-attempt.updated", thread_id, meta, ended(attempt));
    }
    if let Some(thread) = provider_thread
        && text(thread, "status") == "active"
        && thread["lastRunOrdinal"] == run["ordinal"]
    {
        let mut idle = thread.clone();
        idle["status"] = json!("idle");
        idle["updatedAt"] = json!(now);
        let meta = run_meta(run, &node_id);
        emit.event(env, "provider-thread.updated", thread_id, meta, idle);
    }
    for message in state.rows(thread_id, Table::Messages)? {
        if message["runId"] == run["id"]
            && text(&message, "role") == "assistant"
            && flag(&message, "streaming")
        {
            let mut done = message.clone();
            done["streaming"] = json!(false);
            done["updatedAt"] = json!(now);
            let meta = run_meta(run, opt_text(&message, "nodeId").unwrap_or(&node_id));
            emit.event(env, "message.updated", thread_id, meta, done);
        }
    }
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let delegated: Vec<&str> = subagents
        .iter()
        .filter(|task| text(task, "origin") == "app_owned")
        .map(|task| text(task, "id"))
        .collect();
    let mut open = OpenWork::default();
    for task in subagents
        .iter()
        .filter(|task| task["runId"] == run["id"] && text(task, "origin") != "app_owned")
    {
        open.subagents.set(text(task, "id"), task.clone());
    }
    for node in nodes
        .iter()
        .filter(|node| node["runId"] == run["id"] && !delegated.contains(&text(node, "id")))
    {
        open.nodes.set(text(node, "id"), node.clone());
    }
    for item in state.rows(thread_id, Table::TurnItems)? {
        let kind = text(&item, "type");
        let held = matches!(kind, "assistant_message" | "reasoning")
            || (matches!(kind, "approval_request" | "user_input_request")
                && text(&item, "status") == "waiting");
        if item["runId"] == run["id"] && held {
            open.child_turn_items
                .set(&text(&item, "id").to_string(), item.clone());
        }
    }
    open.link(Some(thread_id));
    for event in open.end(run, "interrupted", env) {
        emit.push(event);
    }
    for request in state.rows(thread_id, Table::RuntimeRequests)? {
        if text(&request, "status") != "pending"
            || !nodes
                .iter()
                .any(|node| node["id"] == request["nodeId"] && node["runId"] == run["id"])
        {
            continue;
        }
        let mut cancelled = request.clone();
        cancelled["status"] = json!("cancelled");
        cancelled["resolvedAt"] = json!(now);
        cancelled["responseCapability"] =
            json!({ "type": "not_resumable", "reason": "The run was interrupted." });
        let meta = run_meta(run, text(&request, "nodeId"));
        emit.event(env, "runtime-request.updated", thread_id, meta, cancelled);
    }
    if let Some(thread) = provider_thread {
        let reason = opt_text(command, "reason").unwrap_or(STOPPED_BY_USER);
        let item = interrupt_result_item(run, root, thread, reason, &now);
        let meta = run_meta(run, &node_id);
        emit.event(env, "turn-item.updated", thread_id, meta, item);
    }
    let mut interrupted = ended(run);
    if let Some(fields) = interrupted.as_object_mut() {
        fields.remove("delegatedCompletion");
    }
    let meta = run_meta(run, &node_id);
    emit.event(env, "run.updated", thread_id, meta, interrupted);
    if let Some(scope) = root["checkpointScopeId"].as_str() {
        emit.capture_effect(thread_id, run_id, scope);
    }
    // A provider that never ended the turn may never answer its steers either.
    emit.cancel_effects(
        vec![thread_id.to_string()],
        &["provider-turn.steer"],
        format!("Run {run_id} was interrupted during steer delivery."),
    );
    Ok(())
}

/// After a provider confirmed a Stop: the background work the stopped turn and
/// those before it left open ends with it.
pub(crate) fn settle_background_work(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    if set(command, "subagent") {
        return Err(not_supported("ending a stopped subagent"));
    }
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some((attempt, stopped)) = by_id(&turns, text(command, "providerTurnId"))
        .and_then(|turn| by_id(&attempts, text(turn, "runAttemptId")))
        .and_then(|attempt| Some((attempt, by_id(&runs, text(attempt, "runId"))?)))
    else {
        return Ok(());
    };
    let live = |run: &Value| matches!(text(run, "status"), "preparing" | "starting" | "running");
    if live(stopped) && stopped["activeAttemptId"] != attempt["id"] {
        return Ok(());
    }
    if text(stopped, "status") == "running"
        && stopped["activeAttemptId"] == attempt["id"]
        && text(attempt, "status") != "pending"
        && let Some(turn) = by_id(&turns, text(command, "providerTurnId"))
    {
        settle_interrupted_run(state, command, env, emit, stopped, attempt, turn)?;
    }
    // A new turn may have started since Stop; its work is not this Stop's.
    if runs
        .iter()
        .any(|run| run["id"] != stopped["id"] && live(run))
    {
        return Ok(());
    }
    let through = int(stopped, "ordinal");
    let stopped_thread = text(command, "providerThreadId");
    let providers = state.rows(thread_id, Table::ProviderThreads)?;
    let has_session = |provider_thread: &str| {
        by_id(&providers, provider_thread)
            .and_then(|thread| opt_text(thread, "providerSessionId"))
            .is_some_and(|id| env.live_sessions.iter().any(|session| session.id == id))
    };
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let open: Vec<Value> = state
        .rows(thread_id, Table::TurnItems)?
        .into_iter()
        .filter(|item| {
            let run = by_id(&runs, text(item, "runId"));
            matches!(
                text(item, "type"),
                "command_execution" | "dynamic_tool" | "subagent"
            ) && matches!(text(item, "status"), "pending" | "running" | "waiting")
                && !(text(item, "type") == "dynamic_tool" && item["input"]["persistent"] == true)
                && run.is_none_or(|run| {
                    text(run, "status") != "rolled_back" && int(run, "ordinal") <= through
                })
                && opt_text(item, "providerThreadId")
                    .is_none_or(|thread| thread == stopped_thread || !has_session(thread))
        })
        .collect();
    let native = |item: &Value| {
        text(item, "type") == "subagent"
            && by_id(&subagents, text(item, "subagentId"))
                .is_some_and(|task| text(task, "origin") == "provider_native")
    };
    if open.iter().any(native) {
        return Err(not_supported("ending a native subagent"));
    }
    let cleared: Vec<&Value> = providers
        .iter()
        .filter(|thread| {
            thread["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
                && (text(thread, "id") == stopped_thread || !has_session(text(thread, "id")))
        })
        .collect();
    let now = env.now_iso();
    for item in &open {
        let run = by_id(&runs, text(item, "runId"));
        let meta = Meta {
            run_id: opt_text(item, "runId"),
            node_id: opt_text(item, "nodeId"),
            provider_instance_id: run.and_then(|run| opt_text(run, "providerInstanceId")),
            driver: None,
        };
        let mut ended = item.clone();
        ended["status"] = json!("interrupted");
        ended["completedAt"] = json!(now);
        ended["updatedAt"] = json!(now);
        emit.event(env, "turn-item.updated", thread_id, meta, ended);
    }
    for thread in cleared {
        let mut ended = thread.clone();
        if text(thread, "status") == "active"
            && thread["lastRunOrdinal"]
                .as_i64()
                .is_some_and(|ordinal| ordinal <= through)
        {
            ended["status"] = json!("idle");
        }
        ended["pendingBackgroundTasks"] = json!([]);
        ended["updatedAt"] = json!(now);
        let meta = Meta {
            driver: opt_text(thread, "driver"),
            provider_instance_id: opt_text(thread, "providerInstanceId"),
            ..Meta::default()
        };
        emit.event(env, "provider-thread.updated", thread_id, meta, ended);
    }
    Ok(())
}
