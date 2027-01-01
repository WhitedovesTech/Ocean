//! Reordering, cancelling and editing queued messages.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Refusal, State, delegated_stop, emit::Meta, limits, not_supported, rejected,
    rules::*, state::Table,
};

/// The run's routing fields; a queued run always has a root node.
fn run_meta<'a>(run: &'a Value, provider_instance_id: &'a str) -> Meta<'a> {
    let meta = Meta::run(text(run, "id"), provider_instance_id);
    match opt_text(run, "rootNodeId") {
        Some(node_id) => meta.node(node_id),
        None => meta,
    }
}

fn queued_run<'a>(runs: &'a [Value], run_id: &str) -> Result<&'a Value, Refusal> {
    by_id(runs, run_id)
        .filter(|run| text(run, "status") == "queued")
        .ok_or_else(|| rejected(format!("Run {run_id} is not queued.")))
}

/// Delegated results and wake notices are delivered in request order.
fn is_automatic(messages: &[Value], run: &Value) -> bool {
    by_id(messages, text(run, "userMessageId"))
        .is_some_and(|m| set(m, "delegatedCompletion") || set(m, "notification"))
}

fn thread(state: &dyn State, thread_id: &str) -> Result<Value, Refusal> {
    state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })
}

fn runs(state: &dyn State, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    Ok(hold_run_awaiting_capture(
        state,
        state.rows(thread_id, Table::Runs)?,
    )?)
}

pub(crate) fn reorder(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    thread(state, thread_id)?;
    let runs = runs(state, thread_id)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let queued = queued_runs_in_delivery_order(&runs, &messages);
    let moving = queued
        .iter()
        .find(|run| text(run, "id") == run_id)
        .copied()
        .ok_or_else(|| rejected(format!("Run {run_id} is not queued.")))?;
    if is_automatic(&messages, moving) {
        return Err(rejected(
            "Automatic completion deliveries cannot be reordered.",
        ));
    }
    let (automatic, reorderable): (Vec<&Value>, Vec<&Value>) = queued
        .into_iter()
        .partition(|run| is_automatic(&messages, run));
    let before = opt_text(command, "beforeRunId");
    if before.is_some_and(|id| automatic.iter().any(|run| text(run, "id") == id)) {
        return Err(rejected(
            "Queued messages cannot be reordered ahead of automatic completion delivery.",
        ));
    }
    let others: Vec<&Value> = reorderable
        .into_iter()
        .filter(|run| text(run, "id") != run_id)
        .collect();
    let index = match before {
        None => others.len(),
        Some(id) => others
            .iter()
            .position(|run| text(run, "id") == id)
            .ok_or_else(|| rejected(format!("Queue target {id} is not queued.")))?,
    };
    let mut ordered = automatic;
    ordered.extend_from_slice(&others[..index]);
    ordered.push(moving);
    ordered.extend_from_slice(&others[index..]);
    for (position, run) in ordered.into_iter().enumerate() {
        let position = position as i64 + 1;
        if run.get("queuePosition").and_then(Value::as_i64) == Some(position) {
            continue;
        }
        let mut payload = run.clone();
        payload["queuePosition"] = json!(position);
        emit.event(
            env,
            "run.updated",
            thread_id,
            run_meta(run, text(run, "providerInstanceId")),
            payload,
        );
    }
    Ok(())
}

pub(crate) fn cancel(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    thread(state, thread_id)?;
    let runs = runs(state, thread_id)?;
    let run = queued_run(&runs, text(command, "runId"))?;
    let messages = state.rows(thread_id, Table::Messages)?;
    if let Some(message) = by_id(&messages, text(run, "userMessageId")) {
        // Nobody is woken for the results a cancelled wake carried.
        if set(message, "delegatedCompletion") {
            let completion = &message["delegatedCompletion"];
            let how = delegated_stop::Disposal {
                disposition: "disposed",
                cancel_queued: false,
                interrupted_wake: completion.get("taskIds"),
            };
            let parent = text(completion, "parentRunId");
            delegated_stop::dispose_cohort(state, thread_id, parent, &how, env, emit)?;
        }
        if message
            .get("context")
            .is_some_and(|context| set(context, "guest"))
        {
            return Err(not_supported("cancelling a guest's message"));
        }
    }
    cancel_run(state, thread_id, run, env, emit)
}

/// Ends a run that never started, with its attempt and root node.
pub(crate) fn cancel_run(
    state: &dyn State,
    thread_id: &str,
    run: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let now = env.now_iso();
    let instance_id = text(run, "providerInstanceId");
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let root_node = by_id(&nodes, text(run, "rootNodeId"));
    let attempt = by_id(&attempts, text(run, "activeAttemptId"));

    let mut payload = run.clone();
    payload["status"] = json!("cancelled");
    payload["queuePosition"] = Value::Null;
    payload["completedAt"] = json!(now);
    emit.event(
        env,
        "run.updated",
        thread_id,
        run_meta(run, instance_id),
        payload,
    );
    let Some(root_node) = root_node else {
        return Ok(());
    };
    let meta = Meta::run(text(run, "id"), instance_id).node(text(root_node, "id"));
    let cancelled = |record: &Value| {
        let mut record = record.clone();
        record["status"] = json!("cancelled");
        record["completedAt"] = json!(now);
        record
    };
    if let Some(attempt) = attempt {
        emit.event(
            env,
            "run-attempt.updated",
            thread_id,
            meta.clone(),
            cancelled(attempt),
        );
    }
    emit.event(env, "node.updated", thread_id, meta, cancelled(root_node));
    Ok(())
}

pub(crate) fn edit(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let command = &*crate::messages::without_guest(command);
    let thread_id = text(command, "threadId");
    let run_id = text(command, "runId");
    let body = text(command, "text");
    if body.trim().is_empty() {
        return Err(rejected(format!(
            "Queued run {run_id} cannot be edited to an empty message."
        )));
    }
    let thread = thread(state, thread_id)?;
    let runs = runs(state, thread_id)?;
    let run = queued_run(&runs, run_id)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let message = by_id(&messages, text(run, "userMessageId"))
        .ok_or_else(|| rejected(format!("Queued run {run_id} has no user message.")))?;
    if set(message, "delegatedCompletion") || set(message, "notification") {
        return Err(rejected(
            "Automatic completion deliveries cannot be edited.",
        ));
    }
    if message
        .get("context")
        .is_some_and(|context| set(context, "guest"))
    {
        return Err(rejected(
            "A guest's message cannot be edited. Cancel it instead.",
        ));
    }
    if set(run, "outputSchema") {
        return Err(not_supported(
            "editing a run that asks for structured output",
        ));
    }
    let explicit = command.get("modelSelection").filter(|v| !v.is_null());
    let selection = explicit.cloned().unwrap_or_else(|| {
        if follows_current_conversation(Some(message)) {
            thread["modelSelection"].clone()
        } else {
            run["modelSelection"].clone()
        }
    });
    let attachments = command.get("attachments").filter(|v| !v.is_null());
    let prompt = json!({
        "text": body,
        "attachments": attachments.unwrap_or(&message["attachments"]),
    });

    let now = env.now_iso();
    let mut updated = run.clone();
    if explicit.is_some() {
        updated["modelSelection"] = selection.clone();
        updated["providerInstanceId"] = selection["instanceId"].clone();
    }
    if set(&updated, "steerWhenReadyRunId")
        && (is_slash_command(&prompt) || limits::forbids_parked_steer(env))
        && let Some(object) = updated.as_object_mut()
    {
        object.remove("steerWhenReadyRunId");
    }
    let instance_id = text(run, "providerInstanceId");
    if &updated != run {
        let updated_instance = text(&updated, "providerInstanceId").to_string();
        emit.event(
            env,
            "run.updated",
            thread_id,
            run_meta(run, &updated_instance),
            updated.clone(),
        );
    }
    let context = command.get("context").filter(|v| !v.is_null());
    let edited = |record: &Value| {
        let mut record = record.clone();
        record["text"] = json!(body);
        if let Some(attachments) = attachments {
            record["attachments"] = attachments.clone();
        }
        if let Some(context) = context {
            record["context"] = context.clone();
        }
        record["updatedAt"] = json!(now);
        record
    };
    let mut new_message = edited(message);
    // A picked model pins the message to it.
    if explicit.is_some()
        && let Some(object) = new_message.as_object_mut()
    {
        object.remove("followsThreadSelection");
    }
    emit.event(
        env,
        "message.updated",
        thread_id,
        run_meta(run, instance_id),
        new_message,
    );
    let turn_items = state.rows(thread_id, Table::TurnItems)?;
    if let Some(item) = turn_items.iter().find(|item| {
        text(item, "type") == "user_message" && text(item, "messageId") == text(message, "id")
    }) {
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            run_meta(run, instance_id),
            edited(item),
        );
    }
    // Deleting the thread only cleans files it still references.
    let ids = |list: Option<&Value>| -> Vec<String> {
        list.and_then(Value::as_array)
            .map(|list| list.iter().map(|a| text(a, "id").to_string()).collect())
            .unwrap_or_default()
    };
    let kept = ids(attachments.or(message.get("attachments")));
    let dropped: Vec<String> = ids(message.get("attachments"))
        .into_iter()
        .filter(|id| !kept.contains(id))
        .collect();
    if !dropped.is_empty() {
        emit.effect(
            thread_id,
            "",
            json!({
                "type": "attachment.cleanup",
                "attachmentIds": dropped,
                "skipReferenced": true,
            }),
        );
    }
    Ok(())
}

/// `queue.resume` and `queued-run.start` release held messages; the start
/// itself follows the commit.
pub(crate) fn resume(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let thread = thread(state, thread_id)?;
    if set(&thread, "archivedAt") || set(&thread, "deletedAt") {
        return Err(rejected(format!("Thread {thread_id} is not active.")));
    }
    let runs = runs(state, thread_id)?;
    let messages = state.rows(thread_id, Table::Messages)?;
    let queued: Vec<&Value> = runs
        .iter()
        .filter(|run| text(run, "status") == "queued")
        .collect();
    let selected_id = (text(command, "type") == "queued-run.start").then(|| text(command, "runId"));
    let selected =
        selected_id.and_then(|id| queued.iter().copied().find(|run| text(run, "id") == id));
    if selected_id.is_some() {
        let message = selected.and_then(|run| by_id(&messages, text(run, "userMessageId")));
        if message.is_none_or(|m| set(m, "delegatedCompletion") || set(m, "notification"))
            || runs.iter().any(is_active_run)
        {
            return Err(rejected(
                "A queued user message can only be sent now while the thread is stopped.",
            ));
        }
    }
    let next = selected.or_else(|| {
        queued_runs_in_delivery_order(&runs, &messages)
            .first()
            .copied()
    });
    let next_instance = match next {
        None => text(&thread, "providerInstanceId").to_string(),
        Some(run) if follows_current_conversation(by_id(&messages, text(run, "userMessageId"))) => {
            text(&thread["modelSelection"], "instanceId").to_string()
        }
        Some(run) => text(&run["modelSelection"], "instanceId").to_string(),
    };
    // A manual start honors a usage limit of the latest run.
    if let Some(latest) = latest_executed_run(&runs)
        && text(latest, "status") == "failed"
        && text(latest, "providerInstanceId") == next_instance
        && usage_limit_holds_queue(
            &runs,
            &state.rows(thread_id, Table::TurnItems)?,
            &state.rows(thread_id, Table::ProviderSessions)?,
            &next_instance,
            None,
        )
    {
        return Err(rejected(
            "Continue the limited thread before resuming its queue.",
        ));
    }
    if selected.is_some()
        && limits::provider_disabled(env, text(&thread, "projectId"), &next_instance)
    {
        return Err(rejected(format!(
            "Provider instance {next_instance} is disabled for this project. Choose another provider or enable it before sending this message."
        )));
    }
    if !set(&thread, "worktreePath")
        && runs.iter().any(|run| {
            matches!(text(run, "status"), "failed" | "interrupted")
                && !set(run, "startedAt")
                && run
                    .get("workspacePreparation")
                    .is_some_and(|p| text(p, "type") == "worktree")
        })
    {
        return Err(rejected(
            "Retry worktree setup or choose a workspace before resuming the queue.",
        ));
    }
    // The picked message goes first, so a deferred start keeps it next in line.
    let order: Vec<&str> = match selected {
        None => Vec::new(),
        Some(selected) => std::iter::once(selected)
            .chain(
                queued_runs_in_delivery_order(&runs, &messages)
                    .into_iter()
                    .filter(|run| {
                        text(run, "id") != text(selected, "id") && !is_automatic(&messages, run)
                    }),
            )
            .map(|run| text(run, "id"))
            .collect(),
    };
    for run in &queued {
        let mut payload = (*run).clone();
        payload["queueHeld"] = json!(false);
        if let Some(position) = order.iter().position(|id| *id == text(run, "id")) {
            payload["queuePosition"] = json!(position + 1);
        }
        emit.event(
            env,
            "run.updated",
            thread_id,
            Meta::run(text(run, "id"), text(run, "providerInstanceId")),
            payload,
        );
    }
    if queued.is_empty() {
        emit.event(
            env,
            "thread.metadata-updated",
            thread_id,
            Meta::default(),
            thread.clone(),
        );
    }
    Ok(())
}
