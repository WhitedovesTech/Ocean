//! `run.interrupt` and the settle that follows a provider's Stop.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State,
    delegated_results::awaits_recovered_question,
    delegated_stop::{self, Disposal},
    emit::Meta,
    ids,
    open_work::OpenWork,
    progress, pulls, queue, rejected,
    rules::*,
    run_execution::interrupt_result_item,
    state::Table,
    time,
};

pub(crate) const STOPPED_BY_USER: &str = "Stopped by user";

fn not_interruptible(run_id: &str) -> Refusal {
    rejected(format!("Run {run_id} is not interruptible."))
}

fn run_meta<'a>(run: &'a Value, node_id: &'a str) -> Meta<'a> {
    Meta::run(text(run, "id"), text(run, "providerInstanceId")).node(node_id)
}

/// Whether the latest run left work behind that a Stop has to end.
fn has_background_work(
    state: &dyn State,
    thread: &Value,
    runs: &[Value],
    run: &Value,
) -> Result<bool, Refusal> {
    let latest = runs.iter().rfind(|run| text(run, "status") != "queued");
    if latest.is_none_or(|latest| latest["id"] != run["id"]) {
        return Ok(false);
    }
    let thread_id = text(thread, "id");
    Ok(progress::has_pending_background(
        run,
        thread["activeProviderThreadId"].as_str(),
        runs,
        &state.rows(thread_id, Table::ProviderThreads)?,
        &state.rows(thread_id, Table::TurnItems)?,
    ))
}

/// The provider turns of other provider threads that background work runs in:
/// a Stop interrupts each thread at its latest such turn.
fn background_interrupts(
    state: &dyn State,
    env: &Env<'_>,
    thread_id: &str,
    runs: &[Value],
    stopped_provider_thread: &str,
) -> Result<Vec<(String, Value)>, Refusal> {
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let items = state.rows(thread_id, Table::TurnItems)?;
    let ordinal =
        |item: &Value| by_id(runs, text(item, "runId")).map_or(-1, |run| int(run, "ordinal"));
    let mut latest: Vec<(&str, &Value, i64)> = Vec::new();
    for item in progress::background_items(runs, &items) {
        let Some(turn) = by_id(&turns, text(item, "providerTurnId")) else {
            continue;
        };
        let owner = text(turn, "providerThreadId");
        if owner == stopped_provider_thread {
            continue;
        }
        match latest.iter_mut().find(|(thread, ..)| *thread == owner) {
            Some(found) if ordinal(item) > found.2 => *found = (owner, turn, ordinal(item)),
            Some(_) => {}
            None => latest.push((owner, turn, ordinal(item))),
        }
    }
    let providers = state.rows(thread_id, Table::ProviderThreads)?;
    Ok(latest
        .into_iter()
        .filter_map(|(owner, turn, _)| interrupt_of(env, &providers, owner, turn))
        .collect())
}

/// The effect that interrupts `turn`, while its provider session is live.
fn interrupt_of(
    env: &Env<'_>,
    providers: &[Value],
    provider_thread: &str,
    turn: &Value,
) -> Option<(String, Value)> {
    let session = opt_text(by_id(providers, provider_thread)?, "providerSessionId")?;
    env.live_sessions
        .iter()
        .any(|live| live.id == session)
        .then(|| {
            (
                text(turn, "id").to_string(),
                json!({
                    "type": "provider-turn.interrupt",
                    "providerSessionId": session,
                    "providerThreadId": provider_thread,
                    "providerTurnId": turn["id"],
                }),
            )
        })
}

/// The ordinal after the thread's items and those this command already wrote.
fn next_ordinal(state: &dyn State, emit: &Emitter, thread_id: &str) -> Result<i64, Refusal> {
    let written = emit
        .events()
        .iter()
        .filter(|event| event.thread_id == thread_id && event.event_type == "turn-item.updated")
        .map(|event| int(&event.payload, "ordinal") + 1)
        .max()
        .unwrap_or(0);
    Ok(state.next_turn_item_ordinal(thread_id)?.max(written))
}

/// Records that Stop reached `run`, once: `markStoppedRun`. True when it wrote.
fn mark_stopped_run(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    run: &Value,
) -> Result<bool, Refusal> {
    let thread_id = text(run, "threadId");
    let (Some(node_id), Some(provider_thread_id)) = (
        opt_text(run, "rootNodeId"),
        opt_text(run, "providerThreadId"),
    ) else {
        return Ok(false);
    };
    let written = emit.events().iter().any(|event| {
        event.event_type == "turn-item.updated"
            && text(&event.payload, "runId") == text(run, "id")
            && text(&event.payload, "type") == "run_interrupt_request"
    });
    if written || stop_reached_run(state, thread_id, text(run, "id"))? {
        return Ok(false);
    }
    let now = env.now_iso();
    let mut item = request_item(
        state,
        command,
        &now,
        run,
        &json!({ "id": node_id }),
        &json!({ "id": provider_thread_id }),
        None,
    )?;
    item["ordinal"] = json!(next_ordinal(state, emit, thread_id)?);
    emit.event(
        env,
        "turn-item.updated",
        thread_id,
        run_meta(run, node_id),
        item,
    );
    Ok(true)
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
        hold_stopped_thread(state, command, env, emit, thread, runs, Some(cohort_run))?;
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

/// Stop holds the queue, so nothing starts behind the user's back, and ends
/// what would wake the thread on its own: `holdStoppedThread`.
fn hold_stopped_thread(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread: &Value,
    runs: &[Value],
    cohort_run: Option<&str>,
) -> Result<(), Refusal> {
    let thread_id = text(thread, "id");
    let now = env.now_iso();
    let mut thread = thread.clone();
    let held = thread["limitRecovery"].clone();
    let mut recovery = held.clone();
    let failed = latest_executed_run(runs).filter(|run| text(run, "status") == "failed");
    if let Some(latest) = failed {
        let items = state.rows(thread_id, Table::TurnItems)?;
        let reset = usage_limit_reset_at(latest, runs, &items).or_else(|| {
            latest_root_failure(latest, &items)
                .filter(|failure| text(failure, "class") == "usage_limit")
                .and_then(|failure| opt_text(failure, "resetAt"))
                .map(String::from)
        });
        if let Some(reset) = reset.filter(|at| time::parse_iso_utc_ms(at).is_some())
            && (recovery["runId"] != latest["id"] || recovery["resetAt"] != reset.as_str())
        {
            recovery = json!({
                "runId": latest["id"],
                "resetAt": reset,
                "autoResume": false,
                "snooze": false,
            });
        }
    }
    if recovery.is_object() && (recovery != held || flag(&recovery, "autoResume")) {
        recovery["autoResume"] = json!(false);
        recovery["requestId"] = json!(emit.command_id());
        thread["limitRecovery"] = recovery;
        thread["updatedAt"] = json!(now);
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            thread.clone(),
        );
    }
    let messages = state.rows(thread_id, Table::Messages)?;
    for run in runs {
        // A continuation a restart owes, or a question it cut, is Stop's too.
        let status = text(run, "status");
        let cut = (status == "cancelled"
            || (status == "failed" && set(run, "restartContinuationOfRunId")))
            && state.effect_unsettled(&restart_continuation(run))?;
        if cut || awaits_recovered_question(state, run)? {
            mark_stopped_run(state, command, env, emit, run)?;
        }
        if status != "queued" {
            continue;
        }
        if by_id(&messages, text(run, "userMessageId"))
            .is_some_and(is_buffered_provider_notification)
        {
            queue::cancel_run(state, thread_id, run, env, emit)?;
            continue;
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
    let links = thread["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if links.iter().any(|link| set(link, "watch")) {
        let links: Vec<Value> = links
            .iter()
            .map(|link| {
                if !set(link, "watch") {
                    return link.clone();
                }
                let mut stopped = link.clone();
                stopped["watch"]["stoppedAt"] = json!(now);
                pulls::with_watch(&stopped, None)
            })
            .collect();
        let instance = thread["providerInstanceId"].clone();
        thread["pullRequests"] = Value::Array(links);
        emit.event(
            env,
            "thread.pull-request-synced",
            thread_id,
            Meta {
                provider_instance_id: instance.as_str(),
                ..Meta::default()
            },
            thread.clone(),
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
    close_link_requests(state, env, emit, thread_id, &now)
}

/// The outbox effect that resumes a turn a restart cut.
fn restart_continuation(run: &Value) -> String {
    format!("effect:restart-continuation:{}", text(run, "id"))
}

/// A link a stopped agent asked for is no longer wanted.
fn close_link_requests(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    now: &str,
) -> Result<(), Refusal> {
    for item in state.rows(thread_id, Table::TurnItems)? {
        if text(&item, "type") != "link_request"
            || text(&item, "status") != "waiting"
            || text(&item, "linkStatus") != "pending"
        {
            continue;
        }
        let mut payload = item.clone();
        payload["status"] = json!("cancelled");
        payload["linkStatus"] = json!("cancelled");
        payload["completedAt"] = json!(now);
        payload["updatedAt"] = json!(now);
        let meta = Meta {
            run_id: opt_text(&item, "runId"),
            node_id: opt_text(&item, "nodeId"),
            ..Meta::default()
        };
        emit.event(env, "turn-item.updated", thread_id, meta, payload);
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
    let background = has_background_work(state, &thread, &runs, run)?;
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    // A failed start has no turn; background work is still the provider thread's.
    let provider_turn = turns
        .iter()
        .rfind(|turn| {
            text(turn, "runAttemptId") == text(run, "activeAttemptId")
                && (status == "running" || text(turn, "status") == "running" || background)
        })
        .or_else(|| {
            turns
                .iter()
                .rfind(|turn| background && turn["providerThreadId"] == provider_thread["id"])
        });
    let mut others = if background || flag(command, "holdQueue") {
        background_interrupts(state, env, thread_id, &runs, text(provider_thread, "id"))?
    } else {
        Vec::new()
    };
    let node_id = text(root_node, "id").to_string();
    let now = env.now_iso();
    let Some(provider_turn) = provider_turn else {
        if !matches!(status, "preparing" | "starting" | "running") {
            // Force stop picked this run before it settled.
            if flag(command, "allowAlreadySettled")
                && !background
                && !is_active_run(run)
                && status != "queued"
            {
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
                return hold_stopped_thread(state, command, env, emit, &thread, &runs, None);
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
        // A Stop cancels a pending restart, so it ends the turn that restart could not.
        let attempts = state.rows(thread_id, Table::Attempts)?;
        let superseded = turns.iter().rfind(|turn| {
            text(turn, "status") == "running"
                && by_id(&attempts, text(turn, "runAttemptId"))
                    .is_some_and(|attempt| attempt["runId"] == run["id"])
        });
        if let Some(turn) = superseded {
            let providers = state.rows(thread_id, Table::ProviderThreads)?;
            if let Some(effect) =
                interrupt_of(env, &providers, text(turn, "providerThreadId"), turn)
                && !others.iter().any(|(id, _)| *id == effect.0)
            {
                others.push(effect);
            }
        }
        stop_remaining_work(state, command, env, emit, &thread, &runs, run)?;
        for (turn_id, payload) in others {
            emit.effect(thread_id, &turn_id, payload);
        }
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
        // The provider process is gone: the turn and its work end here.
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
        let attempts = state.rows(thread_id, Table::Attempts)?;
        if let Some(attempt) = by_id(&attempts, text(provider_turn, "runAttemptId"))
            && let Some(settled) = by_id(&runs, text(attempt, "runId"))
        {
            settle_interrupted_run(state, command, env, emit, settled, attempt, provider_turn)?;
        }
        end_background_work(
            state,
            env,
            emit,
            thread_id,
            text(provider_thread, "id"),
            int(run, "ordinal"),
        )?;
        for (turn_id, payload) in others {
            emit.effect(thread_id, &turn_id, payload);
        }
        return Ok(());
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
    for (turn_id, payload) in others {
        emit.effect(thread_id, &turn_id, payload);
    }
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
    let latest = runs.iter().rfind(|run| text(run, "status") != "queued");
    let mut target = runs
        .iter()
        .rfind(|run| matches!(text(run, "status"), "preparing" | "starting" | "running"));
    if target.is_none()
        && let Some(latest) = latest
        && has_background_work(state, &thread, &runs, latest)?
    {
        target = Some(latest);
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
    for run in reached.chain(asking.iter().copied()) {
        // Stop ends no work of a run with nothing left to continue.
        let ended = target.is_none_or(|target| text(target, "id") != text(run, "id"))
            && !asking.iter().any(|asked| asked["id"] == run["id"])
            && !state.effect_unsettled(&restart_continuation(run))?;
        if mark_stopped_run(state, command, env, emit, run)? && ended {
            emit.mark_cleanup();
        }
    }
    // A native subagent whose record stayed active after its item ended.
    if target.is_none() {
        let items = state.rows(thread_id, Table::TurnItems)?;
        let stale = state
            .rows(thread_id, Table::Subagents)?
            .iter()
            .filter(|task| {
                set(task, "runId")
                    && work_active(text(task, "status"))
                    && !items.iter().any(|item| {
                        text(item, "type") == "subagent" && item["subagentId"] == task["id"]
                    })
            })
            .filter_map(|task| Dying::new(thread_id, task, "id"))
            .collect();
        end_native_subagent_trees(state, env, emit, stale, &mut HashSet::new())?;
    }
    hold_stopped_thread(state, command, env, emit, &thread, &runs, None)?;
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
    // A run that has ended, or moved to another attempt, is not this Stop's to end.
    if text(run, "status") != "running"
        || run["activeAttemptId"] != attempt["id"]
        || text(attempt, "status") == "pending"
    {
        return Ok(());
    }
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
            open.child_turn_items.set(text(&item, "id"), item.clone());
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
        return end_stopped_subagent(state, env, emit, thread_id, &command["subagent"]);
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
    if let Some(turn) = by_id(&turns, text(command, "providerTurnId")) {
        settle_interrupted_run(state, command, env, emit, stopped, attempt, turn)?;
    }
    // A new turn may have started since Stop; its work is not this Stop's.
    if runs
        .iter()
        .any(|run| run["id"] != stopped["id"] && live(run))
    {
        return Ok(());
    }
    end_background_work(
        state,
        env,
        emit,
        thread_id,
        text(command, "providerThreadId"),
        int(stopped, "ordinal"),
    )
}

/// The provider confirmed how a stopped native subagent ended.
fn end_stopped_subagent(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    stopped: &Value,
) -> Result<(), Refusal> {
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let Some(task) = by_id(&subagents, text(stopped, "id")).filter(|task| {
        text(task, "origin") == "provider_native"
            && work_active(text(task, "status"))
            && opt_text(task, "startedAt")
                .is_none_or(|started| started <= text(stopped, "stoppedAt"))
    }) else {
        return Ok(());
    };
    let outcome = &stopped["outcome"];
    let ending = Ending {
        status: text(outcome, "status"),
        completed_at: outcome["completedAt"].clone(),
        result: outcome.get("result"),
    };
    end_native_subagent(state, env, emit, thread_id, text(task, "id"), &ending)?;
    let child = text(task, "childThreadId");
    if child.is_empty() || state.thread(child)?.is_none() {
        return Ok(());
    }
    let instance = opt_text(task, "providerInstanceId");
    end_runless_turns(state, env, emit, child, instance, &ending)
}

fn work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

/// How a native subagent's records end.
struct Ending<'a> {
    status: &'a str,
    completed_at: Value,
    result: Option<&'a Value>,
}

impl Ending<'_> {
    fn of(&self, record: &Value, status: &str) -> Value {
        let mut ended = record.clone();
        ended["status"] = json!(status);
        ended["completedAt"] = self.completed_at.clone();
        ended
    }
}

/// Whether this command already stored a record itself.
fn written(emit: &Emitter, event_type: &str, id: &str) -> bool {
    emit.events()
        .iter()
        .any(|event| event.event_type == event_type && text(&event.payload, "id") == id)
}

/// Ends one native subagent's record, node and row: `endOrphanedNativeSubagent`.
fn end_native_subagent(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    id: &str,
    ending: &Ending<'_>,
) -> Result<(), Refusal> {
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let Some(task) = by_id(&subagents, id).filter(|task| text(task, "origin") == "provider_native")
    else {
        return Ok(());
    };
    let now = env.now_iso();
    let meta = |driver| Meta {
        run_id: opt_text(task, "runId"),
        node_id: Some(id),
        provider_instance_id: opt_text(task, "providerInstanceId"),
        driver,
    };
    // An idle worker is already settled; only its live session could say it waits.
    if task["parked"] == true && text(task, "status") == "idle" {
        if !written(emit, "subagent.updated", id) {
            let mut payload = task.clone();
            if let Some(object) = payload.as_object_mut() {
                object.remove("parked");
            }
            payload["updatedAt"] = json!(now);
            let meta = meta(opt_text(task, "driver"));
            emit.event(env, "subagent.updated", thread_id, meta, payload);
        }
        return Ok(());
    }
    let report = |mut ended: Value| {
        ended["updatedAt"] = json!(now);
        if let Some(result) = ending.result {
            ended["result"] = result.clone();
        }
        ended
    };
    if work_active(text(task, "status")) && !written(emit, "subagent.updated", id) {
        let payload = report(ending.of(task, ending.status));
        let meta = meta(opt_text(task, "driver"));
        emit.event(env, "subagent.updated", thread_id, meta, payload);
    }
    let nodes = state.rows(thread_id, Table::Nodes)?;
    if let Some(node) = by_id(&nodes, id).filter(|node| work_active(text(node, "status")))
        && !written(emit, "node.updated", id)
    {
        let payload = ending.of(node, ending.status);
        emit.event(env, "node.updated", thread_id, meta(None), payload);
    }
    let items = state.rows(thread_id, Table::TurnItems)?;
    if let Some(item) = items
        .iter()
        .find(|item| text(item, "type") == "subagent" && text(item, "subagentId") == id)
        .filter(|item| work_active(text(item, "status")))
        && !written(emit, "turn-item.updated", text(item, "id"))
    {
        let payload = report(ending.of(item, ending.status));
        emit.event(env, "turn-item.updated", thread_id, meta(None), payload);
    }
    Ok(())
}

/// A native subagent's thread has no run to settle its root turns: `endRunlessRootTurns`.
fn end_runless_turns(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    child: &str,
    instance: Option<&str>,
    ending: &Ending<'_>,
) -> Result<(), Refusal> {
    let items = state.rows(child, Table::TurnItems)?;
    let turns = state.rows(child, Table::ProviderTurns)?;
    let now = env.now_iso();
    for node in state.rows(child, Table::Nodes)?.iter().filter(|node| {
        text(node, "kind") == "root_turn"
            && !set(node, "runId")
            && work_active(text(node, "status"))
    }) {
        let node_id = text(node, "id");
        let meta = || Meta {
            node_id: Some(node_id),
            provider_instance_id: instance,
            ..Meta::default()
        };
        if !written(emit, "node.updated", node_id) {
            let payload = ending.of(node, ending.status);
            emit.event(env, "node.updated", child, meta(), payload);
        }
        for item in items.iter().filter(|item| {
            text(item, "nodeId") == node_id
                && !set(item, "runId")
                && work_active(text(item, "status"))
        }) {
            if written(emit, "turn-item.updated", text(item, "id")) {
                continue;
            }
            let kind = text(item, "type");
            // A tool call still open did not finish its work.
            let status = match ending.status {
                "completed" if matches!(kind, "command_execution" | "dynamic_tool") => "failed",
                status => status,
            };
            let mut payload = ending.of(item, status);
            payload["updatedAt"] = json!(now);
            if matches!(kind, "reasoning" | "assistant_message") {
                payload["streaming"] = json!(false);
            }
            emit.event(env, "turn-item.updated", child, meta(), payload);
        }
        for turn in turns.iter().filter(|turn| {
            text(turn, "nodeId") == node_id
                && !set(turn, "runAttemptId")
                && work_active(text(turn, "status"))
        }) {
            if !written(emit, "provider-turn.updated", text(turn, "id")) {
                let payload = ending.of(turn, ending.status);
                emit.event(env, "provider-turn.updated", child, meta(), payload);
            }
        }
    }
    Ok(())
}

/// A native subagent that ends with the work it belonged to.
struct Dying {
    /// The thread that holds its records.
    thread_id: String,
    id: String,
    child: String,
    instance: Option<String>,
}

impl Dying {
    /// From the subagent's record, or from its row in the timeline.
    fn new(thread_id: &str, record: &Value, id_field: &str) -> Option<Self> {
        (text(record, "origin") == "provider_native").then(|| Self {
            thread_id: thread_id.to_string(),
            id: text(record, id_field).to_string(),
            child: text(record, "childThreadId").to_string(),
            instance: opt_text(record, "providerInstanceId").map(str::to_string),
        })
    }
}

/// Interrupts each native subagent, its own thread's root turns, and the subagents
/// it started there: `endNativeSubagentTrees`.
fn end_native_subagent_trees(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    mut dying: Vec<Dying>,
    children: &mut HashSet<String>,
) -> Result<(), Refusal> {
    let ending = Ending {
        status: "interrupted",
        completed_at: json!(env.now_iso()),
        result: None,
    };
    let mut at = 0;
    while at < dying.len() {
        let Dying {
            thread_id,
            id,
            child,
            instance,
        } = &dying[at];
        at += 1;
        end_native_subagent(state, env, emit, thread_id, id, &ending)?;
        if child.is_empty() || !children.insert(child.clone()) || state.thread(child)?.is_none() {
            continue;
        }
        let child = child.clone();
        end_runless_turns(state, env, emit, &child, instance.as_deref(), &ending)?;
        let rows = state.rows(&child, Table::TurnItems)?;
        dying.extend(
            rows.iter()
                .filter(|item| {
                    text(item, "type") == "subagent"
                        && !set(item, "runId")
                        && work_active(text(item, "status"))
                })
                .filter_map(|item| Dying::new(&child, item, "subagentId")),
        );
        let records = state.rows(&child, Table::Subagents)?;
        dying.extend(
            records
                .iter()
                .filter(|record| !set(record, "runId"))
                .filter_map(|record| Dying::new(&child, record, "id")),
        );
    }
    Ok(())
}

/// Ends the tool items and background tasks that `stopped_thread` and provider
/// threads without a session still run, through this run: `settleBackgroundWork`.
fn end_background_work(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    stopped_thread: &str,
    through: i64,
) -> Result<(), Refusal> {
    let runs = state.rows(thread_id, Table::Runs)?;
    let providers = state.rows(thread_id, Table::ProviderThreads)?;
    let has_session = |provider_thread: &str| {
        by_id(&providers, provider_thread)
            .and_then(|thread| opt_text(thread, "providerSessionId"))
            .is_some_and(|id| env.live_sessions.iter().any(|session| session.id == id))
    };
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
    let mut children = HashSet::new();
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
        // A native subagent died with the process too.
        if text(item, "type") == "subagent"
            && let Some(dying) = Dying::new(thread_id, item, "subagentId")
        {
            end_native_subagent_trees(state, env, emit, vec![dying], &mut children)?;
        }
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
