//! Delegated tasks: the request that starts one in a child thread, and the
//! follow-up task a later message to that child makes, as `Orchestrator.ts`.

use serde_json::{Map, Value, json};

use crate::{
    Env, Refusal, State, emit::Emitter, emit::Meta, ids, messages, rejected,
    restart_note::grapheme_prefix, rules::*, state::Table, thread_calls::latest_unheld_run,
};

/// `subagentThreadTitle`.
fn thread_title(parent_title: &str, title: Option<&str>, prompt: &str, ordinal: usize) -> String {
    let trimmed = |value: &str| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    };
    match title.and_then(trimmed).or_else(|| trimmed(prompt)) {
        None => format!("{parent_title} subagent {ordinal}"),
        Some(detail) if detail.encode_utf16().count() <= 72 => detail,
        Some(detail) => format!("{}...", grapheme_prefix(&detail, 69)),
    }
}

/// `makeSubagentChildThread`: the parent's thread as a child of its task. The
/// child is neither delegated to from elsewhere, moved nor grouped with it.
fn child_thread(parent: &Value, fields: Value) -> Value {
    let mut child = parent.as_object().cloned().unwrap_or_default();
    for field in [
        "delegatedFrom",
        "launchedFrom",
        "handoff",
        "group",
        "historyOrigin",
    ] {
        child.remove(field);
    }
    if let Value::Object(fields) = fields {
        child.extend(fields);
    }
    for field in [
        "titleRegeneration",
        "linkedPullRequest",
        "archivedAt",
        "settledOverride",
        "settledAt",
        "snoozedUntil",
        "snoozedAt",
        "pinnedAt",
        "pinOrderKey",
        "autoSettleDisabledAt",
        "guestShare",
        "lastVisitedAt",
        "deletedAt",
    ] {
        child.insert(field.to_string(), Value::Null);
    }
    child.insert("titleRenamed".to_string(), json!(false));
    child.insert("pullRequests".to_string(), json!([]));
    child.insert("issues".to_string(), json!([]));
    Value::Object(child)
}

/// The latest provider turn of the run's attempt, or the one the attempt names.
fn provider_turn<'a>(turns: &'a [Value], attempts: &[Value], run: &Value) -> Option<&'a Value> {
    let attempt_id = run["activeAttemptId"].as_str()?;
    let latest = turns
        .iter()
        .filter(|turn| text(turn, "runAttemptId") == attempt_id)
        .max_by_key(|turn| int(turn, "ordinal"));
    latest.or_else(|| {
        let named = attempts
            .iter()
            .find(|attempt| text(attempt, "id") == attempt_id)?["providerTurnId"]
            .as_str()?;
        turns.iter().find(|turn| text(turn, "id") == named)
    })
}

/// `contextSourcePointForRun`.
fn source_point(state: &dyn State, thread_id: &str, run: &Value) -> Result<Value, Refusal> {
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let turns = state.rows(thread_id, Table::ProviderTurns)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let mut point = json!({ "threadId": thread_id, "runId": run["id"] });
    if set(run, "checkpointId") {
        point["checkpointId"] = run["checkpointId"].clone();
    }
    if let Some(thread) = by_id(&provider_threads, text(run, "providerThreadId"))
        && set(thread, "nativeThreadRef")
    {
        point["providerThreadRef"] = thread["nativeThreadRef"].clone();
    }
    if let Some(turn) = provider_turn(&turns, &attempts, run)
        && set(turn, "nativeTurnRef")
    {
        point["providerTurnRef"] = turn["nativeTurnRef"].clone();
    }
    Ok(point)
}

/// The node, task and turn item a task is in its parent's records.
struct Task<'a> {
    parent_id: &'a str,
    run_id: &'a str,
    node_id: &'a str,
    driver: &'a str,
    provider_instance_id: &'a str,
}

impl<'a> Task<'a> {
    fn meta(&self) -> Meta<'a> {
        Meta::run(self.run_id, self.provider_instance_id)
            .node(self.node_id)
            .driver(self.driver)
    }
}

/// `delegated_task.request`.
/// A native background subagent keeps working, and delegating, after the
/// latest run settles.
fn outlived_by_subagent(
    state: &dyn State,
    thread: &Value,
    runs: &[Value],
    run: &Value,
) -> Result<bool, Refusal> {
    let settled = matches!(
        text(run, "status"),
        "cancelled" | "completed" | "failed" | "interrupted" | "waiting"
    );
    let busy = runs
        .iter()
        .any(|run| matches!(text(run, "status"), "preparing" | "starting" | "running"));
    if !settled
        || busy
        || set(thread, "archivedAt")
        || latest_unheld_run(runs).is_none_or(|latest| latest["id"] != run["id"])
    {
        return Ok(false);
    }
    let instance = &run["providerInstanceId"];
    let thread_id = text(thread, "id");
    let listed = state
        .rows(thread_id, Table::ProviderThreads)?
        .iter()
        .filter(|provider| {
            !set(thread, "activeProviderThreadId")
                || provider["id"] == thread["activeProviderThreadId"]
        })
        .any(|provider| {
            provider["providerInstanceId"] == *instance
                && provider["pendingBackgroundTasks"]
                    .as_array()
                    .is_some_and(|tasks| tasks.iter().any(|task| text(task, "kind") == "subagent"))
        });
    Ok(listed
        || state.rows(thread_id, Table::TurnItems)?.iter().any(|item| {
            text(item, "type") == "subagent"
                && text(item, "origin") != "app_owned"
                && matches!(text(item, "status"), "pending" | "running" | "waiting")
                && item["owningProviderInstanceId"] == *instance
                && !runs
                    .iter()
                    .any(|run| run["id"] == item["runId"] && text(run, "status") == "rolled_back")
        }))
}

pub(crate) fn request(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let command_id = text(command, "commandId");
    let parent_id = text(command, "parentThreadId");
    let run_id = text(command, "parentRunId");
    let node_id = text(command, "parentNodeId");
    let selection = &command["modelSelection"];
    let instance_id = text(selection, "instanceId");
    let Some(parent) = state.thread(parent_id)? else {
        return Err(rejected(format!(
            "Failed to load orchestration projection for thread {parent_id}."
        )));
    };
    let runs = state.rows(parent_id, Table::Runs)?;
    let mut run = by_id(&runs, run_id);
    if let Some(found) = run
        && !is_active_run(found)
        && !outlived_by_subagent(state, &parent, &runs, found)?
    {
        run = None;
    }
    let Some(run) = run else {
        return Err(rejected(format!("Parent run {run_id} is not active.")));
    };
    if stop_reached_run(state, parent_id, run_id)? {
        return Err(rejected(format!("Parent run {run_id} is stopping.")));
    }
    let nodes = state.rows(parent_id, Table::Nodes)?;
    let node = by_id(&nodes, node_id).filter(|node| node["runId"] == run["id"]);
    if node.is_none() || run["rootNodeId"].is_null() {
        return Err(rejected(format!(
            "Parent node {node_id} is not part of active run {run_id}."
        )));
    }
    let Some(adapter) = env.providers.get(instance_id) else {
        return Err(rejected(format!(
            "No orchestration provider adapter is registered for {instance_id}."
        )));
    };

    let now = match command["createdAt"].as_str() {
        Some(at) => at.to_string(),
        None => env.now_iso(),
    };
    let task_id = ids::join_id("node", &["delegated-task", command_id]);
    let child_id = ids::join_id("thread", &["delegated-task", command_id]);
    let message_id = ids::join_id("message", &["delegated-task", command_id]);
    let item_id = ids::join_id("turn-item", &["delegated-task", command_id]);
    let ordinal = state.rows(parent_id, Table::Subagents)?.len() + 1;
    let prompt = text(command, "task");
    let title = command["title"].as_str();
    let child_title = thread_title(text(&parent, "title"), title, prompt, ordinal);
    let mut child = child_thread(
        &parent,
        json!({
            "createdBy": command["createdBy"],
            "creationSource": command["creationSource"],
            "id": child_id,
            "title": child_title,
            "providerInstanceId": instance_id,
            "modelSelection": selection,
            "activeProviderThreadId": null,
            "lineage": {
                "parentThreadId": parent_id,
                "relationshipToParent": "subagent",
                "rootThreadId": parent["lineage"]["rootThreadId"],
            },
            "forkedFrom": { "type": "node", "nodeId": task_id },
            "createdAt": now,
            "updatedAt": now,
            "runtimeMode": command["runtimeMode"],
            "interactionMode": command["interactionMode"],
        }),
    );

    // A child in a worktree of its own has no folder until it is prepared.
    let strategy = command.get("workspaceStrategy").filter(|s| !s.is_null());
    if strategy.is_some() {
        child["branch"] = Value::Null;
        child["worktreePath"] = Value::Null;
    }

    let mut task = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": run_id,
        "parentNodeId": node_id,
        "origin": "app_owned",
        "createdBy": command["createdBy"],
        "driver": adapter.driver,
        "providerInstanceId": instance_id,
        "providerThreadId": null,
        "childThreadId": child_id,
        "nativeTaskRef": null,
        "prompt": prompt,
        "title": title,
        "model": selection["model"],
        "modelSelection": selection,
        "status": "running",
        "result": null,
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
    });
    if set(command, "completionWake") {
        task["completionWake"] = command["completionWake"].clone();
    }
    let task_node = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": run_id,
        "parentNodeId": node_id,
        "rootNodeId": run["rootNodeId"],
        "kind": "subagent",
        "status": "running",
        "countsForRun": false,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": null,
        "startedAt": now,
        "completedAt": null,
    });
    let turns = state.rows(parent_id, Table::ProviderTurns)?;
    let attempts = state.rows(parent_id, Table::Attempts)?;
    let turn_item = json!({
        "id": item_id,
        "threadId": parent_id,
        "runId": run_id,
        "nodeId": task_id,
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": provider_turn(&turns, &attempts, run).map(|turn| &turn["id"]),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": state.next_turn_item_ordinal(parent_id)?,
        "status": "running",
        "title": title.unwrap_or(&child_title),
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
        "type": "subagent",
        "subagentId": task_id,
        "origin": "app_owned",
        "driver": adapter.driver,
        "providerInstanceId": instance_id,
        "childThreadId": child_id,
        "prompt": prompt,
        "result": null,
    });

    let scope = Task {
        parent_id,
        run_id,
        node_id: &task_id,
        driver: &adapter.driver,
        provider_instance_id: instance_id,
    };
    emit.event_at(
        env,
        &now,
        "thread.created",
        &child_id,
        Meta::provider(instance_id).driver(&adapter.driver),
        child.clone(),
    );
    for (kind, payload) in [
        ("node.updated", task_node),
        ("subagent.updated", task),
        ("turn-item.updated", turn_item),
    ] {
        emit.event_at(env, &now, kind, scope.parent_id, scope.meta(), payload);
    }

    let mut message = json!({
        "type": "message.dispatch",
        "createdBy": command["createdBy"],
        "creationSource": command["creationSource"],
        "commandId": command_id,
        "threadId": child_id,
        "senderThreadId": parent_id,
        "messageId": message_id,
        "text": prompt,
        "attachments": [],
        "modelSelection": selection,
        "dispatchMode": { "type": "start_immediately" },
    });
    if let Some(strategy) = strategy {
        message["dispatchMode"] = json!({ "type": "defer_start", "workspaceStrategy": strategy });
    }
    messages::dispatch_to(state, &message, child, env, emit)?;

    let Some(child_run) = emit
        .events()
        .iter()
        .find(|event| event.event_type == "run.created" && event.thread_id == child_id)
        .map(|event| text(&event.payload, "id").to_string())
    else {
        return Err(rejected(format!(
            "Delegated child thread {child_id} did not create a run."
        )));
    };
    let mut point = source_point(state, parent_id, run)?;
    point["turnItemId"] = json!(item_id);
    let transfer = json!({
        "id": ids::join_id(
            "context-transfer",
            &[
                "type",
                "subagent_spawn",
                "source-thread",
                parent_id,
                "target-thread",
                &child_id,
                &env.ids.uuid_v4(),
            ],
        ),
        "type": "subagent_spawn",
        "sourceThreadId": parent_id,
        "targetThreadId": child_id,
        "sourcePoint": point,
        "basePoint": null,
        "sourceProviderInstanceId": run["providerInstanceId"],
        "targetProviderInstanceId": instance_id,
        "targetRunId": child_run,
        "status": "consumed",
        "resolution": null,
        "createdBy": command["createdBy"],
        "error": null,
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": now,
    });
    emit.event_at(
        env,
        &now,
        "context-transfer.created",
        &child_id,
        Meta::run(&child_run, instance_id),
        transfer,
    );
    Ok(())
}

/// Node writes a follow-up's run update with its run id alone.
fn run_only(run_id: &str) -> Meta<'_> {
    Meta {
        run_id: Some(run_id),
        ..Meta::default()
    }
}

/// `recordSubagentFollowup`: a message that starts a run in a delegated child,
/// after its task has a result, is a new task its parent waits on.
pub(crate) fn record_followup(
    state: &dyn State,
    command: &Value,
    // The run whose question the message answers.
    answered_run: Option<&str>,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    if !messages::may_start_subagent_followup(command) {
        return Ok(());
    }
    let child_id = text(command, "threadId");
    let message_id = text(command, "messageId");
    let pending = emit.events();
    let Some(message) = pending
        .iter()
        .rev()
        .find(|event| {
            event.event_type == "message.updated" && text(&event.payload, "id") == message_id
        })
        .map(|event| event.payload.clone())
    else {
        return Ok(());
    };
    let Some(message_run) = message["runId"].as_str() else {
        return Ok(());
    };
    // Only new attempts can own tasks; a steer joins a running one.
    let starts = pending.iter().any(|event| {
        (event.event_type == "run.created" && text(&event.payload, "id") == message_run)
            || (event.event_type == "run-attempt.created"
                && text(&event.payload, "runId") == message_run)
    });
    if !starts {
        return Ok(());
    }
    let Some(child) = state.thread(child_id)? else {
        return Ok(());
    };
    let parent_id = text(&child["lineage"], "parentThreadId").to_string();
    // Any thread's send is work the parent waits on; a run the child queues for
    // itself continues its current task instead.
    if text(&child["lineage"], "relationshipToParent") != "subagent"
        || parent_id.is_empty()
        || (!set(command, "notification")
            && text(command, "createdBy") != "user"
            && !set(command, "usageLimitContinuationOfRunId")
            && command["senderThreadId"] == child["id"])
    {
        return Ok(());
    }
    let run = pending
        .iter()
        .rev()
        .find(|event| {
            matches!(event.event_type.as_str(), "run.created" | "run.updated")
                && text(&event.payload, "id") == message_run
        })
        .map(|event| event.payload.clone());
    let run = match run {
        Some(run) => run,
        None => match by_id(&state.rows(child_id, Table::Runs)?, message_run) {
            Some(run) => run.clone(),
            None => return Ok(()),
        },
    };
    if set(&run, "delegatedTaskId") {
        return Ok(());
    }
    let subagents = state.rows(&parent_id, Table::Subagents)?;
    let original_id = text(&child["forkedFrom"], "nodeId");
    let Some(original) = subagents.iter().find(|task| {
        text(task, "origin") == "app_owned"
            && task["childThreadId"] == child["id"]
            && text(task, "id") == original_id
    }) else {
        return Ok(());
    };
    if original["result"].is_null() {
        return Ok(());
    }
    // A wake continues the follow-up whose run started the held work, else the
    // latest, while it is open.
    let latest_followup = if let Some(answered) = answered_run {
        let runs = state.rows(child_id, Table::Runs)?;
        by_id(&runs, answered).and_then(|run| run["delegatedTaskId"].as_str().map(str::to_string))
    } else if set(command, "notification") {
        let runs = state.rows(child_id, Table::Runs)?;
        let held: Vec<String> = state
            .rows(child_id, Table::ProviderThreads)?
            .iter()
            .flat_map(|thread| {
                thread["pendingBackgroundTasks"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter(|task| {
                crate::progress::background_work_holds(&json!([task])) && set(task, "runId")
            })
            .map(|task| text(&task, "runId").to_string())
            .collect();
        let mut followups: Vec<&Value> = runs
            .iter()
            .filter(|row| row["id"] != run["id"] && set(row, "delegatedTaskId"))
            .collect();
        followups.sort_by_key(|row| std::cmp::Reverse(int(row, "ordinal")));
        followups
            .iter()
            .find(|row| held.iter().any(|id| id == text(row, "id")))
            .or_else(|| followups.first())
            .map(|row| text(row, "delegatedTaskId").to_string())
    } else {
        None
    };
    let now = text(&message, "createdAt").to_string();
    if let Some(open) = latest_followup.as_deref().and_then(|id| {
        subagents.iter().find(|task| {
            text(task, "id") == id
                && text(task, "origin") == "app_owned"
                && task["childThreadId"] == child["id"]
                && !set(task, "cancelledRunId")
                && task["result"].is_null()
        })
    }) {
        let mut updated = run.clone();
        updated["delegatedTaskId"] = open["id"].clone();
        emit.event_at(
            env,
            &now,
            "run.updated",
            child_id,
            run_only(message_run),
            updated,
        );
        return Ok(());
    }

    let parent_runs = state.rows(&parent_id, Table::Runs)?;
    let owner = parent_runs
        .iter()
        .filter(|run| is_active_run(run))
        .max_by_key(|run| int(run, "ordinal"))
        .or_else(|| latest_executed_run(&parent_runs));
    let Some(owner) = owner.filter(|owner| set(owner, "rootNodeId")) else {
        return Ok(());
    };
    let instance = text(&run, "providerInstanceId").to_string();
    let Some(adapter) = env.providers.get(&instance) else {
        return Err(rejected(format!(
            "No orchestration provider adapter is registered for {instance}."
        )));
    };
    let command_id = text(command, "commandId");
    let task_id = ids::join_id("node", &["delegated-task", command_id]);
    let owner_id = text(owner, "id").to_string();
    let status = match text(&run, "status") {
        "queued" if flag(&run, "queueHeld") => "idle",
        "queued" => "pending",
        _ => "running",
    };
    let mut task = original.clone();
    if let Some(task) = task.as_object_mut() {
        for field in ["progress", "cancelledRunId"] {
            task.remove(field);
        }
        let fields: Map<String, Value> = [
            ("createdBy", command["createdBy"].clone()),
            ("driver", json!(adapter.driver)),
            ("id", json!(task_id)),
            ("runId", json!(owner_id)),
            ("parentNodeId", owner["rootNodeId"].clone()),
            ("providerInstanceId", json!(instance)),
            ("providerThreadId", run["providerThreadId"].clone()),
            ("model", run["modelSelection"]["model"].clone()),
            ("modelSelection", run["modelSelection"].clone()),
            ("prompt", command["text"].clone()),
            ("title", child["title"].clone()),
            ("completionWake", json!("always")),
            (
                "completionDelivery",
                json!({ "state": "pending", "observedByRunId": null }),
            ),
            ("status", json!(status)),
            ("result", Value::Null),
            ("startedAt", json!(now)),
            ("completedAt", Value::Null),
            ("updatedAt", json!(now)),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        task.extend(fields);
    }
    let node = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": owner_id,
        "parentNodeId": owner["rootNodeId"],
        "rootNodeId": owner["rootNodeId"],
        "kind": "subagent",
        "status": status,
        "countsForRun": false,
        "providerThreadId": run["providerThreadId"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": null,
        "startedAt": now,
        "completedAt": null,
    });
    let turns = state.rows(&parent_id, Table::ProviderTurns)?;
    let attempts = state.rows(&parent_id, Table::Attempts)?;
    let turn_item = json!({
        "id": ids::join_id("turn-item", &["delegated-task", command_id]),
        "threadId": parent_id,
        "runId": owner_id,
        "nodeId": task_id,
        "providerThreadId": owner["providerThreadId"],
        "providerTurnId": provider_turn(&turns, &attempts, owner).map(|turn| &turn["id"]),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": state.next_turn_item_ordinal(&parent_id)?,
        "status": status,
        "title": child["title"],
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
        "type": "subagent",
        "subagentId": task_id,
        "origin": "app_owned",
        "driver": adapter.driver,
        "providerInstanceId": instance,
        "childThreadId": child["id"],
        "prompt": command["text"],
        "result": null,
    });
    // Stop disposed the results owed then; a follow-up started after it is owed
    // a wake again.
    if text(&owner["delegatedCompletion"], "disposition") == "stopped" {
        let mut reopened = owner.clone();
        reopened["delegatedCompletion"]["disposition"] = json!("open");
        reopened["delegatedCompletion"]["reopenedAfterStop"] = json!(true);
        let provider = text(owner, "providerInstanceId").to_string();
        let root = text(owner, "rootNodeId").to_string();
        emit.event_at(
            env,
            &now,
            "run.updated",
            &parent_id,
            Meta::run(&owner_id, &provider).node(&root),
            reopened,
        );
    }
    let mut updated = run.clone();
    updated["delegatedTaskId"] = json!(task_id);
    emit.event_at(
        env,
        &now,
        "run.updated",
        child_id,
        run_only(message_run),
        updated,
    );
    let meta = || Meta {
        run_id: Some(&owner_id),
        node_id: Some(&task_id),
        ..Meta::default()
    };
    for (kind, payload) in [
        ("node.updated", node),
        ("subagent.updated", task),
        ("turn-item.updated", turn_item),
    ] {
        emit.event_at(env, &now, kind, &parent_id, meta(), payload);
    }
    Ok(())
}
