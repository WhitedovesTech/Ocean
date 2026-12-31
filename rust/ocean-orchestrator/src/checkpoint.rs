//! The commit of a finished turn-end checkpoint capture
//! (`CheckpointCaptureService.ts`). Git's results are inputs.

use serde_json::{Value, json};

use crate::{
    Env, Plan, Refusal, State, ids, not_supported, rules::*, run_execution::interrupt_result_item,
    state::Table,
};

/// What Git produced for one run.
pub struct Captured<'a> {
    pub thread_id: &'a str,
    pub run_id: &'a str,
    /// The thread-start and baseline checkpoints Git rebuilt, in that order.
    pub materialized: &'a [Value],
    pub checkpoint: &'a Value,
    /// When Git began. Node stamps all the capture writes with it, so a slow
    /// capture does not lengthen the turn.
    pub captured_at: &'a str,
}

/// The command id under which a run's capture commits.
pub fn capture_command_id(run_id: &str) -> String {
    format!("command:effect:checkpoint.capture:{run_id}")
}

/// Records the captured checkpoints on a settled run.
pub fn capture(
    state: &dyn State,
    captured: &Captured<'_>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let thread_id = captured.thread_id;
    let runs = state.rows(thread_id, Table::Runs)?;
    let Some(run) = by_id(&runs, captured.run_id) else {
        return Ok(Plan::default());
    };
    let status = text(run, "status");
    // A run retired since the capture began keeps nothing. `waiting` is what
    // an older server left.
    let legacy = status == "waiting";
    if !legacy && !matches!(status, "completed" | "interrupted" | "cancelled" | "failed") {
        return Ok(Plan::default());
    }
    // A Stop accepted after the turn ended stored only its request; it still
    // wins here.
    let turn_items = if legacy || status == "completed" {
        state.rows(thread_id, Table::TurnItems)?
    } else {
        Vec::new()
    };
    let signal = |kind: &str| {
        turn_items.iter().find(|item| {
            text(item, "type") == kind
                && text(item, "runId") == captured.run_id
                && matches!(text(item, "status"), "completed" | "interrupted")
        })
    };
    let stopped =
        signal("run_interrupt_request").filter(|_| signal("run_interrupt_result").is_none());
    let settled_status = if stopped.is_some() {
        "interrupted"
    } else {
        "completed"
    };
    let settles = legacy || stopped.is_some();
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let (Some(root_node), Some(provider_thread)) = (
        by_id(&nodes, text(run, "rootNodeId")),
        by_id(&provider_threads, text(run, "providerThreadId")),
    ) else {
        return Err(not_supported("a capture without its execution records"));
    };
    let instance_id = text(run, "providerInstanceId").to_string();
    let driver = text(provider_thread, "driver").to_string();
    let node_id = text(root_node, "id").to_string();
    let now = captured.captured_at;
    let checkpoint = captured.checkpoint;

    let mut events = Vec::new();
    for payload in captured
        .materialized
        .iter()
        .chain(std::iter::once(checkpoint))
    {
        let mut event = env.event("checkpoint.captured", thread_id, payload.clone());
        event.run_id = opt_text(payload, "runId").map(str::to_string);
        event.node_id = opt_text(payload, "nodeId").map(str::to_string);
        event.driver = Some(driver.clone());
        event.provider_instance_id = Some(instance_id.clone());
        // The run's own checkpoint is routed to the run and its root node.
        if std::ptr::eq(payload, checkpoint) {
            event.run_id = Some(captured.run_id.to_string());
            event.node_id = Some(node_id.clone());
        } else {
            event.run_id = None;
        }
        events.push(event);
    }
    let checkpoint_id = text(checkpoint, "id");
    let item = json!({
        "id": ids::turn_item_from_provider_item(&driver, &format!("checkpoint:{checkpoint_id}")),
        "threadId": thread_id,
        "runId": captured.run_id,
        "nodeId": node_id,
        "providerThreadId": provider_thread["id"],
        "providerTurnId": root_node["providerTurnId"],
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": int(run, "ordinal") * 100 + 99,
        "status": "completed",
        "title": null,
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "checkpoint",
        "checkpointId": checkpoint_id,
        "scopeId": checkpoint["scopeId"],
        "files": checkpoint["files"],
    });
    let mut settled = run.clone();
    // Cohort writes made after the capture loaded the run are kept.
    if let Some(settled) = settled.as_object_mut() {
        settled.remove("delegatedCompletion");
        settled.insert("checkpointId".to_string(), json!(checkpoint_id));
    }
    let routed = |env: &mut Env<'_>, event_type: &str, payload: Value, driven: bool| {
        let mut event = env.event(event_type, thread_id, payload);
        event.run_id = Some(captured.run_id.to_string());
        event.node_id = Some(node_id.clone());
        event.driver = driven.then(|| driver.clone());
        event.provider_instance_id = Some(instance_id.clone());
        event
    };
    events.push(routed(env, "turn-item.updated", item, true));
    if let Some(request) = stopped {
        let result = interrupt_result_item(
            run,
            root_node,
            provider_thread,
            text(request, "message"),
            now,
        );
        events.push(routed(env, "turn-item.updated", result, false));
    }
    if settles {
        settled["status"] = json!(settled_status);
        settled["completedAt"] = json!(now);
    }
    events.push(routed(env, "run.updated", settled, false));
    if settles {
        let mut node = root_node.clone();
        node["status"] = json!(settled_status);
        node["completedAt"] = json!(now);
        node["checkpointScopeId"] = checkpoint["scopeId"].clone();
        events.push(routed(env, "node.updated", node, false));
    }
    for event in &mut events {
        event.occurred_at = now.to_string();
    }
    Ok(Plan {
        events,
        ..Plan::default()
    })
}
