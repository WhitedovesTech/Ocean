//! Starting the next queued message (`startNextQueuedRun`). It is not a command:
//! it writes after `queue.resume` or `queued-run.start` commits.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, PendingEffect, PendingEvent, Plan, Refusal, State, ids, limits, messages,
    messages::{
        Delivery, checkpoint_cwd, model_switch_since,
        queue_switch::{self, QueuedSwitch},
        work_started_at,
    },
    not_supported, pull_wake,
    rules::*,
    state::Table,
    switch, unavailable_agent,
};

/// Why the queue is being started.
#[derive(Debug, Default, Clone)]
pub struct QueueStart<'a> {
    /// The run a user asked to start now.
    pub queued_run_id: Option<&'a str>,
    /// A person asked for the queue to run.
    pub user_started: bool,
    /// The run whose end starts the queue.
    pub ended_run_id: Option<&'a str>,
    /// The run whose failure starts the queue.
    pub failed_run_id: Option<&'a str>,
    /// The latest executed run is the one that just ended.
    pub latest_run_ended: bool,
}

/// Holds the queued messages until the user resumes. A provider's failure,
/// named by the run that `failed`, leaves two kinds to start: news the provider
/// already buffered, and the next fresh run of a scheduled task that failed,
/// since holding it would block every later tick.
fn hold_queue(
    runs: &[Value],
    messages: &[Value],
    turn_items: &[Value],
    failed: Option<&Value>,
    thread_id: &str,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let failed_task = failed
        .filter(|run| {
            latest_root_failure(run, turn_items).is_some_and(|failure| {
                matches!(text(failure, "class"), "provider_error" | "transport_error")
            })
        })
        .and_then(|run| scheduled_run_task_id(run, turn_items));
    let starts = |run: &Value| {
        failed.is_some()
            && !flag(run, "queueHeld")
            && by_id(messages, text(run, "userMessageId")).is_some_and(|message| {
                is_buffered_provider_notification(message)
                    || (flag(run, "freshContext")
                        && failed_task.is_some()
                        && opt_text(message, "scheduledTaskId") == failed_task)
            })
    };
    let now = env.now_iso();
    let events = runs
        .iter()
        .filter(|run| text(run, "status") == "queued" && !starts(run))
        .map(|run| {
            let mut payload = run.clone();
            payload["queueHeld"] = json!(true);
            PendingEvent {
                event_id: format!("event:{}", env.ids.uuid_v7()),
                thread_id: thread_id.to_string(),
                event_type: "run.updated".to_string(),
                occurred_at: now.clone(),
                payload,
                run_id: Some(text(run, "id").to_string()),
                node_id: None,
                driver: None,
                provider_instance_id: Some(text(run, "providerInstanceId").to_string()),
                raw_event_id: None,
                cleanup: None,
            }
        })
        .collect();
    Ok(Plan {
        events,
        ..Plan::default()
    })
}

/// What the start writes, or nothing when the queue cannot start yet.
pub fn start_next_queued_run(
    state: &dyn State,
    thread_id: &str,
    options: &QueueStart<'_>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let mut plan = queued_start(state, thread_id, options, env)?;
    crate::delegated_delivery::as_notices(state, &mut plan)?;
    Ok(plan)
}

fn queued_start(
    state: &dyn State,
    thread_id: &str,
    options: &QueueStart<'_>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let nothing = Ok(Plan::default());
    let Some(thread) = state.thread(thread_id)? else {
        return nothing;
    };
    let stored_runs = state.rows(thread_id, Table::Runs)?;
    let waiting = stored_runs
        .iter()
        .any(|run| text(run, "status") == "queued" && !flag(run, "queueHeld"));
    if set(&thread, "archivedAt")
        || set(&thread, "deletedAt")
        || !waiting
        || stored_runs.iter().any(is_active_run)
    {
        return nothing;
    }
    let runs = hold_run_awaiting_capture(state, stored_runs)?;
    if runs.iter().any(is_active_run)
        || thread
            .get("handoff")
            .is_some_and(|h| !h.is_null() && text(h, "state") != "failed")
    {
        return nothing;
    }
    let messages = state.rows(thread_id, Table::Messages)?;
    let run = match options.queued_run_id {
        Some(id) => by_id(&runs, id).filter(|run| text(run, "status") == "queued"),
        None => queued_runs_in_delivery_order(&runs, &messages)
            .into_iter()
            .find(|run| {
                !flag(run, "queueHeld") && !pull_wake::awaits_read(&thread, &messages, run)
            }),
    };
    let Some(run) = run else {
        return nothing;
    };
    let message = by_id(&messages, text(run, "userMessageId"))
        .ok_or_else(|| not_supported("a queued run without its message"))?;
    if has_unported_notification(message) {
        return Err(not_supported(
            "starting a queued task result or launch notice",
        ));
    }
    let follows_current = follows_current_conversation(Some(message));
    let selection = if follows_current {
        thread["modelSelection"].clone()
    } else {
        run["modelSelection"].clone()
    };
    // A scheduled delivery starts on the current pick, so /goal must suit it.
    ensure_goal_supported(env, message, text(&selection, "instanceId"))?;
    let instance_id = text(&selection, "instanceId").to_string();
    let turn_items = state.rows(thread_id, Table::TurnItems)?;
    // A limited provider would fail and consume every waiting message.
    if usage_limit_holds_queue(
        &runs,
        &turn_items,
        &state.rows(thread_id, Table::ProviderSessions)?,
        &instance_id,
        (!options.user_started).then_some(env.now_ms),
    ) {
        return nothing;
    }
    // Waits without a hold: lowering the thread's mode starts the queue again.
    if env.settings.ceiling.as_ref().is_some_and(|ceiling| {
        limits::above(text(&thread, "runtimeMode"), &ceiling.max_runtime_mode)
    }) {
        return nothing;
    }
    let latest = latest_executed_run(&runs);
    let latest_id = latest.map(|run| text(run, "id"));
    let ended_run_id = if options.latest_run_ended {
        latest_id
    } else {
        options.ended_run_id
    };
    let failed_run_id = match latest {
        Some(run) if options.latest_run_ended && text(run, "status") == "failed" => latest_id,
        _ => options.failed_run_id,
    };
    let worktree_missing = ended_run_id.is_some()
        && latest_id == ended_run_id
        && latest.is_some_and(|run| {
            !set(run, "startedAt")
                && run
                    .get("workspacePreparation")
                    .is_some_and(|p| text(p, "type") == "worktree")
        })
        && !set(&thread, "worktreePath");
    let provider_failed = latest.is_some_and(|run| {
        Some(text(run, "id")) == failed_run_id
            && text(run, "providerInstanceId") == instance_id
            && latest_root_failure(run, &turn_items)
                .is_some_and(|failure| text(failure, "class") != "validation_error")
    });
    if worktree_missing
        || provider_failed
        || limits::provider_disabled(env, text(&thread, "projectId"), &instance_id)
    {
        let failed = latest.filter(|_| {
            !worktree_missing
                && !limits::provider_disabled(env, text(&thread, "projectId"), &instance_id)
        });
        return hold_queue(&runs, &messages, &turn_items, failed, thread_id, env);
    }
    if text(&thread, "historyOrigin") == "v1_import"
        && !runs.iter().any(|run| text(run, "status") == "completed")
    {
        return Err(not_supported(
            "starting an imported thread's queued message",
        ));
    }
    let mut run_now = run.clone();
    run_now["modelSelection"] = selection.clone();
    run_now["providerInstanceId"] = json!(instance_id);

    // A run that started while this one waited takes the earlier place.
    let ordinal_of_run = int(run, "ordinal");
    let started_ahead = runs.iter().any(|other| {
        text(other, "status") != "queued"
            && int(other, "ordinal") > ordinal_of_run
            && turn_items.iter().any(|item| {
                matches!(text(item, "type"), "user_message" | "notification")
                    && text(item, "runId") == text(other, "id")
            })
    });
    let ordinal = if started_ahead {
        next_run_ordinal(&runs)
    } else {
        ordinal_of_run
    };
    let run_id = text(run, "id");
    let root_node_id = opt_text(run, "rootNodeId");
    let attempt_id = opt_text(run, "activeAttemptId");
    let provider_thread_id = opt_text(run, "providerThreadId");
    let (Some(root_node_id), Some(attempt_id), Some(provider_thread_id)) =
        (root_node_id, attempt_id, provider_thread_id)
    else {
        return Err(not_supported("a queued run without its execution records"));
    };
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let scopes = state.rows(thread_id, Table::CheckpointScopes)?;
    let root_node = by_id(&nodes, root_node_id);
    let attempt = by_id(&attempts, attempt_id);
    let stored_thread = by_id(&provider_threads, provider_thread_id);
    let (Some(root_node), Some(attempt), Some(stored_thread)) = (root_node, attempt, stored_thread)
    else {
        return Err(not_supported("a queued run without its execution records"));
    };
    let stored_scope = by_id(&scopes, text(root_node, "checkpointScopeId"));
    // Node holds back a start while the thread's rewind is still running.
    if let Some(rewind) = opt_text(&thread, "rollbackRequestId")
        && state.command_has_unsettled_effect(rewind)?
    {
        return Err(not_supported("starting the queue around a rewind"));
    }

    // A queued message that follows the conversation moves to its active session.
    let active_thread = by_id(&provider_threads, text(&thread, "activeProviderThreadId"));
    // A fresh session resumes and hands over nothing. A run queued before one
    // started belongs to the conversation that run left behind.
    let fresh = flag(run, "freshContext");
    let boundary = context_boundary_ordinal(&runs, &turn_items);
    let switches = !fresh
        && (active_thread.is_some_and(|p| text(p, "providerInstanceId") != instance_id)
            || text(stored_thread, "providerInstanceId") != instance_id
            || runs.iter().any(|other| {
                text(other, "status") != "queued"
                    && text(other, "providerInstanceId") != instance_id
            }));
    let follows_latest = !fresh
        && (follows_current || messages::provider_predates_boundary(stored_thread, boundary));
    let target = match active_thread {
        Some(active)
            if follows_latest && !messages::provider_predates_boundary(active, boundary) =>
        {
            active
        }
        _ => stored_thread,
    };
    // The row reserved for this run may have been taken by another since.
    let taken = fresh
        && (text(target, "providerInstanceId") != instance_id
            || set(target, "firstRunOrdinal")
            || set(target, "nativeThreadRef"));

    let info = env
        .providers
        .get(&instance_id)
        .ok_or_else(unavailable_agent)?;
    let now = env.now_iso();
    let cwd = match stored_scope {
        Some(scope) if opt_text(scope, "cwd") == opt_text(&thread, "worktreePath") => {
            text(scope, "cwd").to_string()
        }
        _ => checkpoint_cwd(state, env, &thread)?
            .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?,
    };
    // The thread may have moved between worktree and checkout while this waited.
    let reusable_scope = stored_scope.filter(|scope| text(scope, "cwd") == cwd);
    let mut target = target.clone();
    if taken {
        target = json!({
            "id": ids::provider_thread(&info.driver, &format!("pending:{run_id}:fresh")),
            "driver": info.driver,
            "providerInstanceId": instance_id,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": null,
            "nativeConversationHeadRef": null,
            "status": "not_loaded",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        });
    }
    let target = &target;
    let released = if fresh {
        messages::released_by_fresh_start(
            state,
            env,
            thread_id,
            active_thread,
            set(message, "scheduledTaskId"),
        )?
    } else {
        Vec::new()
    };
    let target_id = text(target, "id").to_string();
    let scope = match reusable_scope {
        Some(scope) => scope.clone(),
        None => json!({
            "id": ids::checkpoint_scope(thread_id, "root"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": root_node_id,
            "parentScopeId": null,
            "providerThreadId": target_id,
            "kind": "root_run",
            "ordinalWithinParent": 0,
            "advancesAppRunCount": true,
            "cwd": cwd,
            "createdAt": now,
        }),
    };
    // A queued send after an interrupted turn, or one released from a hold, was
    // asked for by name.
    let delivery = match ended_run_id {
        Some(ended)
            if !flag(run, "queueHeld")
                && !turn_items.iter().any(|item| {
                    text(item, "type") == "run_interrupt_request"
                        && text(item, "status") == "completed"
                        && text(item, "runId") == ended
                }) =>
        {
            Delivery::AutomaticQueue
        }
        _ => Delivery::ExplicitQueue,
    };
    if switches {
        return queue_switch::start(
            state,
            env,
            QueuedSwitch {
                thread: &thread,
                run,
                message,
                selection: &selection,
                ordinal,
                delivery,
                cwd: &cwd,
                scope: reusable_scope,
            },
        );
    }
    let session_id = match opt_text(target, "providerSessionId") {
        Some(id) => id.to_string(),
        None if info
            .capabilities
            .get("sessions")
            .is_some_and(|s| flag(s, "supportsMultipleProviderThreadsPerSession")) =>
        {
            ids::shared_provider_session(&instance_id)
        }
        None => ids::thread_provider_session(&instance_id, thread_id, &env.ids.uuid_v4()),
    };
    let mut provider_thread = target.clone();
    provider_thread["providerSessionId"] = json!(session_id);
    if text(target, "status") != "error" {
        provider_thread["status"] = json!("not_loaded");
    }
    if !set(target, "firstRunOrdinal") {
        provider_thread["firstRunOrdinal"] = json!(ordinal);
    }
    provider_thread["lastRunOrdinal"] = json!(ordinal);
    provider_thread["updatedAt"] = json!(now);

    let subagents = state.rows(thread_id, Table::Subagents)?;
    let mut starting = run_now.clone();
    starting["providerThreadId"] = json!(target_id);
    starting["ordinal"] = json!(ordinal);
    starting["status"] = json!("starting");
    starting["queuePosition"] = Value::Null;
    starting["startedAt"] = Value::Null;
    starting["contextHandoffId"] = Value::Null;
    if let Some(started) = work_started_at(&runs, &subagents, message, delivery) {
        starting["workStartedAt"] = started;
    }

    let message_id = text(message, "id");
    let existing = turn_items.iter().find(|item| {
        text(item, "type") == "user_message"
            && text(item, "runId") == run_id
            && text(item, "messageId") == message_id
    });
    let mut item = match existing {
        Some(item) => item.clone(),
        None => {
            let mut item = json!({
                "id": ids::user_turn_item(message_id),
                "threadId": thread_id,
                "runId": run_id,
                "nodeId": root_node_id,
                "providerThreadId": target_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal * 100,
                "status": "completed",
                "title": null,
                "type": "user_message",
                "messageId": message_id,
                "text": message["text"],
                "attachments": message["attachments"],
                "createdBy": message["createdBy"],
                "creationSource": message["creationSource"],
            });
            let extra: Map<String, Value> = [
                "context",
                "scheduledTaskId",
                "senderThreadId",
                "linkedSender",
                "idleCompaction",
                "freshContext",
            ]
            .iter()
            .filter_map(|key| {
                message
                    .get(*key)
                    .map(|value| ((*key).to_string(), value.clone()))
            })
            .collect();
            if let Some(object) = item.as_object_mut() {
                object.extend(extra);
            }
            item
        }
    };
    if fresh {
        item["freshContext"] = json!(true);
    }
    item["providerThreadId"] = json!(target_id);
    item["inputIntent"] = json!("queued_turn");
    item["status"] = json!("completed");
    item["startedAt"] = json!(now);
    item["completedAt"] = json!(now);
    item["updatedAt"] = json!(now);
    if !fresh && let Some(switch) = model_switch_since(&runs, &turn_items, &selection, None) {
        item["modelSwitch"] = switch;
    }

    // Node allocates the effect's unique part before the events' ids.
    let effect_nonce = env.ids.uuid_v7();
    let mut plan = Plan::default();
    let mut event = |env: &mut Env<'_>,
                     event_type: &str,
                     run_id: Option<&str>,
                     node_id: Option<&str>,
                     payload: Value| {
        plan.events.push(PendingEvent {
            event_id: format!("event:{}", env.ids.uuid_v7()),
            thread_id: thread_id.to_string(),
            event_type: event_type.to_string(),
            occurred_at: env.now_iso(),
            payload,
            run_id: run_id.map(str::to_string),
            node_id: node_id.map(str::to_string),
            driver: None,
            provider_instance_id: Some(instance_id.clone()),
            raw_event_id: None,
            cleanup: None,
        });
    };
    if !model_selections_equal(&thread["modelSelection"], &selection) {
        let mut payload = thread.clone();
        payload["providerInstanceId"] = json!(instance_id);
        payload["modelSelection"] = selection.clone();
        payload["updatedAt"] = json!(now);
        let kind = if instance_id == text(&thread, "providerInstanceId") {
            "thread.model-selection-updated"
        } else {
            "thread.provider-switched"
        };
        event(env, kind, None, None, payload);
    }
    if reusable_scope.is_none()
        || text(stored_thread, "id") != target_id
        || text(attempt, "providerInstanceId") != instance_id
    {
        let mut scope_payload = scope.clone();
        scope_payload["providerThreadId"] = json!(target_id);
        event(
            env,
            "checkpoint-scope.created",
            Some(run_id),
            Some(root_node_id),
            scope_payload,
        );
        let mut node = root_node.clone();
        node["providerThreadId"] = json!(target_id);
        node["checkpointScopeId"] = scope["id"].clone();
        event(env, "node.updated", Some(run_id), Some(root_node_id), node);
        let mut new_attempt = attempt.clone();
        new_attempt["providerInstanceId"] = json!(instance_id);
        new_attempt["providerThreadId"] = json!(target_id);
        event(
            env,
            "run-attempt.updated",
            Some(run_id),
            Some(root_node_id),
            new_attempt,
        );
    }
    // A restart can return this run to the queue after its earlier start was
    // cancelled, so the effect id is unique.
    let command_id = format!("command:system:start-queued:{run_id}");
    let mut detaching = Emitter::new(&command_id);
    for session in &released {
        switch::detach(
            env,
            &mut detaching,
            thread_id,
            session,
            "Started a fresh session.",
            &now,
        );
    }
    let detaching = detaching.finish();
    event(env, "provider-thread.updated", None, None, provider_thread);
    event(
        env,
        "turn-item.updated",
        Some(run_id),
        Some(root_node_id),
        notification_turn_item(item, message),
    );
    event(
        env,
        "run.updated",
        Some(run_id),
        Some(root_node_id),
        starting,
    );

    plan.events.extend(detaching.events);
    plan.effects.extend(detaching.effects);
    plan.effects.push(PendingEffect {
        effect_id: format!("effect:{command_id}:provider-turn.start:{run_id}:event:{effect_nonce}"),
        command_id,
        thread_id: thread_id.to_string(),
        effect_type: "provider-turn.start".to_string(),
        payload: json!({ "type": "provider-turn.start", "runId": run_id }),
        available_at: None,
    });
    Ok(plan)
}
