//! `thread.handoff.update` and `thread.link-origin.adopt`: where a thread is
//! in a move to a linked environment.

use serde_json::{Value, json};

use crate::{Emitter, Env, Refusal, State, emit::Meta, rejected, rules::*, state::Table};

fn live_thread(state: &dyn State, thread_id: &str) -> Result<Value, Refusal> {
    let thread = state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })?;
    if set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    Ok(thread)
}

fn updated(thread: &Value, now: &str) -> Value {
    let mut thread = thread.clone();
    thread["updatedAt"] = json!(now);
    thread
}

/// A thread a link brought in becomes this machine's own.
pub(crate) fn adopt(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = live_thread(state, thread_id)?;
    if !set(&thread, "linkOrigin") || thread["linkOrigin"]["adopted"] == json!(true) {
        return Ok(());
    }
    let mut adopted = updated(&thread, &env.now_iso());
    adopted["linkOrigin"]["adopted"] = json!(true);
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(text(&thread, "providerInstanceId")),
        adopted,
    );
    Ok(())
}

/// A change to the card that asked for the move.
fn card(
    env: &mut Env<'_>,
    emit: &mut Emitter,
    thread_id: &str,
    runs: &[Value],
    request: &Value,
    fields: Value,
) -> bool {
    let Some(run) = runs.iter().find(|run| run["id"] == request["runId"]) else {
        return false;
    };
    let mut payload = request.clone();
    if let (Some(target), Value::Object(fields)) = (payload.as_object_mut(), fields) {
        target.extend(fields);
    }
    let mut meta = Meta::run(text(run, "id"), text(run, "providerInstanceId"));
    meta.node_id = opt_text(request, "nodeId");
    emit.event(env, "turn-item.updated", thread_id, meta, payload);
    true
}

pub(crate) fn update(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = live_thread(state, thread_id)?;
    let runs = state.rows(thread_id, Table::Runs)?;
    let current = opt_text(&thread["handoff"], "state");
    let expected = opt_text(command, "expected");
    if current != expected {
        return Err(rejected(current.map_or_else(
            || "This thread is not being moved.".to_string(),
            |current| {
                format!(
                    "This thread's move is {current}, not {}.",
                    expected.unwrap_or("absent")
                )
            },
        )));
    }
    let handoff = &command["handoff"];
    let next = opt_text(handoff, "state");
    if next == Some("departing")
        && runs
            .iter()
            .any(|run| is_active_run(run) || text(run, "status") == "queued")
    {
        return Err(rejected(
            "A thread moves only while no turn runs or waits on it.",
        ));
    }
    let now = env.now_iso();
    if let Some(request_id) = opt_text(command, "acceptRequestId") {
        if !matches!(next, Some("pending" | "departing")) {
            return Err(rejected(
                "A move request can only be accepted when starting a move.",
            ));
        }
        let request = state
            .rows(thread_id, Table::TurnItems)?
            .into_iter()
            .find(|item| text(item, "id") == request_id);
        let Some(request) = request.filter(|item| {
            text(item, "type") == "handoff_request" && text(item, "handoffStatus") == "pending"
        }) else {
            return Err(rejected(
                "This request to move the thread was already answered.",
            ));
        };
        let accepted = json!({
            "handoffStatus": "accepted",
            "status": "completed",
            "completedAt": now,
            "updatedAt": now,
            "acceptedEnvironmentId": handoff["environmentId"],
            "acceptedLabel": handoff["label"],
            "acceptedHandoffId": handoff["handoffId"],
        });
        if !card(env, emit, thread_id, &runs, &request, accepted) {
            return Err(rejected("The move request's run no longer exists."));
        }
    }
    // The agent that asked reads its card, not the thread's move.
    if next == Some("failed") {
        for request in state.rows(thread_id, Table::TurnItems)? {
            if text(&request, "type") != "handoff_request"
                || text(&request, "handoffStatus") != "accepted"
                || request.get("acceptedHandoffId") != handoff.get("handoffId")
                || request.get("failure").is_some()
            {
                continue;
            }
            let mut failure = json!({ "updatedAt": now });
            if let Some(error) = handoff.get("lastError") {
                failure["failure"] = error.clone();
            }
            card(env, emit, thread_id, &runs, &request, failure);
        }
    }
    let mut moved = updated(&thread, &now);
    if let Some(fields) = moved.as_object_mut() {
        if handoff.is_null() {
            fields.remove("handoff");
        } else {
            fields.insert("handoff".to_string(), handoff.clone());
        }
    }
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(text(&thread, "providerInstanceId")),
        moved,
    );
    Ok(())
}
