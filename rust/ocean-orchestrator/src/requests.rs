//! `runtime-request.respond`: answering an approval or a question of a running
//! turn.

use serde_json::{Map, Value, json};

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, ids, limits, not_supported, rejected, rules::*,
    state::Table,
};

/// A question answer a person can read: a non-blank string, or a list of them.
fn readable(answer: &Value) -> bool {
    let text = |value: &Value| {
        value
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.trim() == s)
    };
    text(answer)
        || answer
            .as_array()
            .is_some_and(|list| !list.is_empty() && list.iter().all(text))
}

fn reply_text(question: &Value, answer: &Value) -> String {
    let label = |entry: &str| {
        question
            .get("options")
            .and_then(Value::as_array)
            .and_then(|options| {
                options
                    .iter()
                    .find(|option| opt_text(option, "value") == Some(entry))
            })
            .map_or_else(
                || entry.to_string(),
                |option| text(option, "label").to_string(),
            )
    };
    match answer {
        Value::String(entry) => label(entry),
        Value::Array(entries) => entries
            .iter()
            .filter_map(Value::as_str)
            .map(label)
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
    .trim()
    .to_string()
}

/// `{ answers: [...] }` answers become the list itself.
fn decoded_answers(answers: &Value) -> Result<Value, Refusal> {
    let answers = answers
        .as_object()
        .ok_or_else(|| not_supported("answers that are not a record"))?;
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|list| list.iter().all(Value::is_string))
    };
    let mut decoded = Map::new();
    for (question, answer) in answers {
        let answer = match answer {
            Value::String(_) => answer.clone(),
            answer if strings(answer) => answer.clone(),
            Value::Object(object) if object.get("answers").is_some_and(strings) => {
                object["answers"].clone()
            }
            _ => return Err(not_supported("an answer of an unexpected shape")),
        };
        decoded.insert(question.clone(), answer);
    }
    Ok(Value::Object(decoded))
}

pub(crate) fn respond(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let thread_id = text(command, "threadId");
    let request_id = text(command, "requestId");
    // Answering may follow up a subagent, which reads the thread first.
    let Some(thread) = state.thread(thread_id)? else {
        return Err(Refusal::Unrecorded(format!(
            "Failed to load orchestration projection for thread {thread_id}."
        )));
    };
    let requests = state.rows(thread_id, Table::RuntimeRequests)?;
    let request = by_id(&requests, request_id)
        .ok_or_else(|| rejected(format!("Runtime request {request_id} was not found.")))?;
    if text(request, "status") != "pending" {
        return Err(rejected(format!(
            "Runtime request {request_id} is {}.",
            text(request, "status")
        )));
    }
    let capability = request
        .get("responseCapability")
        .cloned()
        .unwrap_or(Value::Null);
    match text(&capability, "type") {
        "live" => {}
        "not_resumable" => return Err(rejected(text(&capability, "reason"))),
        _ => return Err(not_supported("answering a question asked by message")),
    }
    let kind = text(request, "kind");
    let decision = opt_text(command, "decision");
    let feedback = opt_text(command, "feedback");
    if let Some(feedback) = feedback
        && (!flag(&capability, "supportsFeedback")
            || kind == "user_input"
            || decision != Some("decline")
            || feedback.trim().is_empty())
    {
        return Err(rejected(
            "Feedback requires a live approval that supports it and a decline decision.",
        ));
    }
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let node = by_id(&nodes, text(request, "nodeId"));
    if env.caller_limit.is_some() {
        // The answer goes into the turn that asked, which keeps its own modes.
        let runs = state.rows(thread_id, Table::Runs)?;
        let attempt = node
            .and_then(|node| by_id(&runs, text(node, "runId")))
            .map(|run| text(run, "activeAttemptId").to_string());
        let attempts = state.rows(thread_id, Table::Attempts)?;
        let modes =
            attempt.and_then(|id| by_id(&attempts, &id).and_then(|a| a.get("startedModes")));
        limits::refuse_above_caller_limit(
            env,
            thread_id,
            modes.map_or("full-access", |m| text(m, "runtimeMode")),
            modes.map_or("default", |m| text(m, "interactionMode")),
        )?;
    }
    let provider_session_id = text(&capability, "providerSessionId");
    let sessions = state.rows(thread_id, Table::ProviderSessions)?;
    let session = by_id(&sessions, provider_session_id).ok_or_else(|| {
        rejected(format!(
            "Provider session {provider_session_id} was not found."
        ))
    })?;
    let mut answers = command.get("answers").filter(|v| !v.is_null()).cloned();
    if kind == "user_input"
        && let Some(given) = &answers
    {
        answers = Some(decoded_answers(given)?);
    }

    let turn_items = state.rows(thread_id, Table::TurnItems)?;
    let item = turn_items.iter().find(|item| {
        text(item, "nodeId") == text(request, "nodeId")
            && matches!(
                text(item, "type"),
                "approval_request" | "user_input_request"
            )
            && text(item, "requestId") == request_id
    });
    if decision == Some("acceptAlways")
        && item.is_some_and(|item| {
            item.get("options")
                .and_then(Value::as_array)
                .is_some_and(|options| {
                    options.iter().any(|option| {
                        text(option, "decision") == "acceptAlways"
                            && text(option, "scope") == "project"
                    })
                })
        })
        // Node's `CanRememberProjectApproval`: saving it changes settings. The
        // server stamps this for a session that may; nothing else sets it.
        && command["canRememberProjectApproval"] != true
    {
        return Err(rejected(
            "Changing project tool approvals requires permission to change settings.".to_string(),
        ));
    }
    let question_item = item.filter(|item| text(item, "type") == "user_input_request");
    let questions: &[Value] = question_item
        .and_then(|item| item.get("questions"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    // Adapters forward answer keys verbatim, so a key naming no question is lost.
    if question_item.is_some()
        && let Some(Value::Object(given)) = &answers
        && let Some(unknown) = given
            .keys()
            .find(|key| !questions.iter().any(|q| text(q, "id") == key.as_str()))
    {
        return Err(rejected(format!(
            "No question has the id \"{unknown}\". Key each answer by a question id."
        )));
    }
    let cancelled = matches!(decision, Some("decline" | "cancel"));
    let node_status = if cancelled { "cancelled" } else { "completed" };
    let mut replies = Vec::new();
    if !cancelled {
        for question in questions {
            if let Some(answer) = answers
                .as_ref()
                .and_then(|a| a.get(text(question, "id")))
                .filter(|a| readable(a))
            {
                replies.push(format!(
                    "{}\n{}",
                    text(question, "question"),
                    reply_text(question, answer)
                ));
            }
        }
    }

    let now = env.now_iso();
    let mut resolved = request.clone();
    resolved["status"] = json!("resolved");
    resolved["resolvedAt"] = json!(now);
    if let Some(decision) = decision {
        resolved["decision"] = json!(decision);
    }
    if let Some(feedback) = feedback {
        resolved["feedback"] = json!(feedback);
    }
    if let Some(answers) = &answers {
        resolved["answers"] = answers.clone();
    }
    let run_id = node.and_then(|node| opt_text(node, "runId"));
    let node_id = text(request, "nodeId");
    let meta = |node_id| Meta {
        run_id,
        node_id: Some(node_id),
        provider_instance_id: opt_text(session, "providerInstanceId"),
        driver: opt_text(session, "driver"),
    };

    // A reply the timeline shows: written feedback, or a stamped answerer's answers.
    let reply = match (feedback, command.get("createdBy")) {
        (Some(feedback), _) => Some((
            format!("approval-feedback:{request_id}"),
            feedback.to_string(),
            json!("user"),
            json!("server"),
        )),
        (None, Some(created_by)) if !replies.is_empty() => Some((
            format!("async-answer:{request_id}"),
            replies.join("\n\n"),
            created_by.clone(),
            command
                .get("creationSource")
                .cloned()
                .unwrap_or_else(|| json!("server")),
        )),
        _ => None,
    };
    if let Some((message_id, body, created_by, creation_source)) = reply {
        let run = run_id.map_or(Value::Null, |id| json!(id));
        let reply_meta = Meta {
            run_id,
            node_id: Some(node_id),
            ..Meta::default()
        };
        emit.event(
            env,
            "message.updated",
            thread_id,
            reply_meta.clone(),
            json!({
                "id": message_id,
                "threadId": thread_id,
                "runId": run,
                "nodeId": node_id,
                "role": "user",
                "text": body,
                "attachments": [],
                "streaming": false,
                "createdBy": created_by,
                "creationSource": creation_source,
                "createdAt": now,
                "updatedAt": now,
            }),
        );
        let provider_thread = item
            .and_then(|i| i.get("providerThreadId"))
            .filter(|v| !v.is_null())
            .or_else(|| node.and_then(|n| n.get("providerThreadId")))
            .cloned()
            .unwrap_or(Value::Null);
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            reply_meta,
            json!({
                "id": ids::user_turn_item(&message_id),
                "threadId": thread_id,
                "runId": run,
                "nodeId": node_id,
                "providerThreadId": provider_thread,
                "providerTurnId": request["providerTurnId"],
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": state.next_turn_item_ordinal(thread_id)?,
                "status": "completed",
                "title": null,
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "user_message",
                "messageId": message_id,
                "inputIntent": "steer",
                "text": body,
                "attachments": [],
                "createdBy": created_by,
                "creationSource": creation_source,
            }),
        );
    }
    emit.event(
        env,
        "runtime-request.updated",
        thread_id,
        meta(node_id),
        resolved,
    );
    if let Some(node) = node {
        let mut payload = node.clone();
        payload["status"] = json!(node_status);
        payload["completedAt"] = json!(now);
        emit.event(
            env,
            "node.updated",
            thread_id,
            meta(text(node, "id")),
            payload,
        );
    }
    if let Some(item) = item {
        let mut payload = item.clone();
        if let (Some(answers), Some(_)) = (&answers, question_item) {
            let texts: Map<String, Value> = questions
                .iter()
                .map(|q| (text(q, "id").to_string(), q["question"].clone()))
                .collect();
            payload["questionAnswer"] = json!({
                "requestId": request_id,
                "answers": answers,
                "attachmentsByQuestionId": command
                    .get("attachmentsByQuestionId")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                "questionTextById": texts,
            });
            if let Some(answered_by) = command.get("answeredBy") {
                payload["answeredBy"] = answered_by.clone();
            }
        }
        payload["status"] = json!(node_status);
        payload["completedAt"] = json!(now);
        payload["updatedAt"] = json!(now);
        emit.event(
            env,
            "turn-item.updated",
            thread_id,
            Meta {
                run_id: opt_text(item, "runId"),
                node_id: opt_text(item, "nodeId"),
                provider_instance_id: opt_text(session, "providerInstanceId"),
                driver: opt_text(session, "driver"),
            },
            payload,
        );
    }
    // Answering wakes a snoozed thread.
    if kind == "user_input" && !cancelled && set(&thread, "snoozedUntil") {
        let mut payload = thread.clone();
        payload["snoozedUntil"] = Value::Null;
        payload["snoozedAt"] = Value::Null;
        payload["updatedAt"] = json!(now);
        emit.event(
            env,
            "thread.unsnoozed",
            thread_id,
            Meta::provider(text(&thread, "providerInstanceId")),
            payload,
        );
    }
    let mut request_effect = json!({
        "type": "runtime-request.respond",
        "providerSessionId": provider_session_id,
        "requestId": request_id,
    });
    if let Some(decision) = decision {
        request_effect["decision"] = json!(decision);
    }
    if let Some(feedback) = feedback {
        request_effect["feedback"] = json!(feedback);
    }
    if let Some(answers) = answers {
        request_effect["answers"] = answers;
    }
    emit.effect(thread_id, request_id, request_effect);
    Ok(())
}
