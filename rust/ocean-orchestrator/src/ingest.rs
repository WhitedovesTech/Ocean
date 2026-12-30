//! Provider adapter events to domain events
//! (`apps/server/src/orchestration-v2/ProviderEventIngestor.ts`).

use serde_json::{Map, Value, json};

use crate::{
    Env, PendingEvent, Plan, Refusal, State, ids, not_supported, rules::*, state::Table, time,
};

/// The request kinds a native provider can wait on.
const NATIVE_REQUEST_KINDS: &[&str] = &[
    "user_input",
    "command",
    "file-read",
    "file-change",
    "mcp-elicitation",
    "permission",
];

/// What the run that received a provider event knows about it.
struct Input<'a> {
    provider_instance_id: &'a str,
    thread_id: &'a str,
    run_id: Option<&'a str>,
    node_id: Option<&'a str>,
    raw_event_id: Option<&'a str>,
    event: &'a Value,
}

impl<'a> Input<'a> {
    fn new(input: &'a Value) -> Self {
        Self {
            provider_instance_id: text(input, "providerInstanceId"),
            thread_id: text(input, "threadId"),
            run_id: opt_text(input, "runId"),
            node_id: opt_text(input, "nodeId"),
            raw_event_id: opt_text(input, "rawEventId"),
            event: &input["event"],
        }
    }
}

struct Ingest<'a, 'e> {
    input: Input<'a>,
    env: &'a mut Env<'e>,
    events: Vec<PendingEvent>,
}

/// The fields of a domain event beside its type and payload. A missing run or
/// node id falls back to the input's.
#[derive(Default)]
struct Route<'a> {
    thread_id: Option<&'a str>,
    run_id: Option<&'a str>,
    node_id: Option<&'a str>,
}

impl Ingest<'_, '_> {
    fn emit(&mut self, event_type: &str, route: Route<'_>, payload: Value) {
        let owned = |value: Option<&str>| value.map(str::to_string);
        let driver = opt_text(self.input.event, "driver");
        self.events.push(PendingEvent {
            event_id: format!("event:{}", self.env.ids.uuid_v7()),
            thread_id: route.thread_id.unwrap_or(self.input.thread_id).to_string(),
            event_type: event_type.to_string(),
            occurred_at: self.env.now_iso(),
            payload,
            run_id: owned(route.run_id.or(self.input.run_id)),
            node_id: owned(route.node_id.or(self.input.node_id)),
            driver: owned(driver),
            provider_instance_id: Some(self.input.provider_instance_id.to_string()),
            raw_event_id: owned(self.input.raw_event_id),
            cleanup: None,
        });
    }

    fn now(&self) -> String {
        self.env.now_iso()
    }
}

fn is_ended_turn(status: &str) -> bool {
    matches!(status, "completed" | "interrupted" | "failed" | "cancelled")
}

fn with(payload: &Value, changes: Value) -> Value {
    let mut payload = payload.clone();
    if let (Some(object), Value::Object(changes)) = (payload.as_object_mut(), changes) {
        for (key, value) in changes {
            object.insert(key, value);
        }
    }
    payload
}

fn find(
    state: &dyn State,
    thread_id: &str,
    table: Table,
    id: &str,
) -> Result<Option<Value>, Refusal> {
    Ok(state
        .rows(thread_id, table)?
        .into_iter()
        .find(|row| text(row, "id") == id))
}

/// Cancels the requests a provider turn still waits on, with their nodes and items.
fn dismiss_native_requests(
    state: &dyn State,
    ingest: &mut Ingest<'_, '_>,
    provider_turn_id: &str,
    thread_id: &str,
    retained: &[&str],
) -> Result<(), Refusal> {
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let subagents = state.rows(thread_id, Table::Subagents)?;
    let requests: Vec<Value> = state
        .rows(thread_id, Table::RuntimeRequests)?
        .into_iter()
        .filter(|request| {
            text(request, "providerTurnId") == provider_turn_id
                && text(request, "status") == "pending"
                && NATIVE_REQUEST_KINDS.contains(&text(request, "kind"))
                // A nested approval belongs to the subagent, which may still wait.
                && !nodes.iter().any(|node| {
                    text(node, "id") == text(request, "nodeId")
                        && text(node, "kind") == "approval_request"
                        && by_id(&subagents, text(node, "parentNodeId")).is_some()
                })
                && request
                    .get("responseCapability")
                    .is_none_or(|capability| text(capability, "type") != "message")
                && !retained.contains(&text(request, "id"))
        })
        .collect();
    if requests.is_empty() {
        return Ok(());
    }
    let now = ingest.now();
    for request in &requests {
        ingest.emit(
            "runtime-request.updated",
            Route {
                thread_id: Some(thread_id),
                node_id: opt_text(request, "nodeId"),
                ..Route::default()
            },
            with(request, json!({ "status": "cancelled", "resolvedAt": now })),
        );
    }
    for node in &nodes {
        if matches!(
            text(node, "kind"),
            "approval_request" | "user_input_request"
        ) && requests
            .iter()
            .any(|r| text(r, "nodeId") == text(node, "id"))
        {
            ingest.emit(
                "node.updated",
                Route {
                    thread_id: Some(thread_id),
                    node_id: opt_text(node, "id"),
                    run_id: opt_text(node, "runId"),
                },
                with(node, json!({ "status": "cancelled", "completedAt": now })),
            );
        }
    }
    for item in state.rows(thread_id, Table::TurnItems)? {
        if text(&item, "providerTurnId") == provider_turn_id
            && matches!(
                text(&item, "type"),
                "approval_request" | "user_input_request"
            )
            && matches!(text(&item, "status"), "pending" | "running" | "waiting")
            && requests
                .iter()
                .any(|r| text(r, "id") == text(&item, "requestId"))
        {
            ingest.emit(
                "turn-item.updated",
                Route {
                    thread_id: Some(thread_id),
                    node_id: opt_text(&item, "nodeId"),
                    run_id: opt_text(&item, "runId"),
                },
                with(
                    &item,
                    json!({ "status": "cancelled", "completedAt": now, "updatedAt": now }),
                ),
            );
        }
    }
    Ok(())
}

/// The root turn's `turn.terminal` ends its stored provider turn.
fn end_root_provider_turn(state: &dyn State, ingest: &mut Ingest<'_, '_>) -> Result<(), Refusal> {
    let terminal = ingest.input.event;
    let Some(stored) = find(
        state,
        ingest.input.thread_id,
        Table::ProviderTurns,
        text(terminal, "providerTurnId"),
    )?
    else {
        return Ok(());
    };
    let status = text(terminal, "status");
    let dropped = flag(terminal, "promptDropped") || flag(&stored, "promptDropped");
    if text(&stored, "status") == status
        && set(&stored, "completedAt")
        && dropped == flag(&stored, "promptDropped")
    {
        return Ok(());
    }
    let completed_at = stored
        .get("completedAt")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!(ingest.now()));
    let mut payload = with(
        &stored,
        json!({ "status": status, "completedAt": completed_at }),
    );
    if dropped {
        payload["promptDropped"] = json!(true);
    }
    let node_id = text(&stored, "nodeId").to_string();
    ingest.emit(
        "provider-turn.updated",
        Route {
            node_id: (!node_id.is_empty()).then_some(node_id.as_str()),
            ..Route::default()
        },
        payload,
    );
    Ok(())
}

/// A root turn's terminal update that repeats what `turn.terminal` already stored.
fn repeats_ended_root_turn(state: &dyn State, input: &Input<'_>) -> Result<bool, Refusal> {
    let incoming = &input.event["providerTurn"];
    if !set(incoming, "runAttemptId") || !is_ended_turn(text(incoming, "status")) {
        return Ok(false);
    }
    let thread_id = opt_text(input.event, "threadId").unwrap_or(input.thread_id);
    let Some(stored) = find(state, thread_id, Table::ProviderTurns, text(incoming, "id"))? else {
        return Ok(false);
    };
    if text(&stored, "status") != text(incoming, "status") {
        return Ok(false);
    }
    let mut compared = incoming.clone();
    compared["completedAt"] = stored.get("completedAt").cloned().unwrap_or(Value::Null);
    if compared.get("tokenUsage").is_none()
        && let Some(usage) = stored.get("tokenUsage")
    {
        compared["tokenUsage"] = usage.clone();
    }
    Ok(compared == stored)
}

/// Time each todo step took, from when it started or the previous one finished.
fn with_step_durations(plan: &Value, previous: Option<&Value>, now_ms: i64) -> Value {
    let now = time::format_iso_ms(now_ms);
    let steps = plan
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let previous_steps = previous
        .and_then(|p| p.get("steps"))
        .and_then(Value::as_array);
    // Provider step ids may be positional; changed text must not inherit timing.
    let prior = |step: &Value| {
        previous_steps.and_then(|list| {
            list.iter()
                .rfind(|old| text(old, "id") == text(step, "id"))
                .filter(|old| text(old, "text") == text(step, "text"))
        })
    };
    let has_new_completion = steps.iter().any(|step| {
        text(step, "status") == "completed"
            && prior(step).is_none_or(|old| text(old, "status") != "completed")
    });
    let mut fallback_consumed = false;
    let steps: Vec<Value> = steps
        .iter()
        .map(|step| {
            let old = prior(step);
            let mut out = Map::new();
            for key in ["id", "text", "status"] {
                if let Some(value) = step.get(key) {
                    out.insert(key.to_string(), value.clone());
                }
            }
            let old_status = old.map(|o| text(o, "status"));
            let old_anchor = old.and_then(|o| opt_text(o, "durationAnchorAt"));
            match text(step, "status") {
                "completed" if old_status == Some("completed") => {
                    if let Some(duration) = old.and_then(|o| o.get("durationMs")) {
                        out.insert("durationMs".to_string(), duration.clone());
                    }
                }
                "completed" => {
                    let anchor = if old_status == Some("running") || !fallback_consumed {
                        old_anchor
                    } else {
                        Some(now.as_str())
                    };
                    fallback_consumed = true;
                    let anchor_ms = match anchor {
                        Some(anchor) => time::parse_iso_utc_ms(anchor),
                        None => Some(now_ms),
                    };
                    let duration = anchor_ms.map_or(0, |at| (now_ms - at).max(0));
                    if duration > 0 {
                        out.insert("durationMs".to_string(), json!(duration));
                    }
                }
                "running" => {
                    let anchor = match old_status {
                        Some("running") => old_anchor.unwrap_or(&now),
                        _ => &now,
                    };
                    out.insert("durationAnchorAt".to_string(), json!(anchor));
                }
                _ => {
                    let anchor = if has_new_completion || old_status != Some("pending") {
                        now.as_str()
                    } else {
                        old_anchor.unwrap_or(&now)
                    };
                    out.insert("durationAnchorAt".to_string(), json!(anchor));
                }
            }
            Value::Object(out)
        })
        .collect();
    with(plan, json!({ "steps": steps }))
}

/// Storage bounds oversized file change and image output; that is not ported.
fn check_item_storage(item: &Value) -> Result<(), Refusal> {
    match text(item, "type") {
        "file_change"
            if ["diffStr", "oldStr", "newStr"]
                .iter()
                .any(|key| text(item, key).len() > 32_768) =>
        {
            Err(not_supported("an oversized file change"))
        }
        "dynamic_tool" => {
            let output = item.get("output").map(Value::to_string).unwrap_or_default();
            if output.contains("data:image/")
                || (output.contains("image") && output.contains("\"data\":"))
            {
                Err(not_supported("image bytes in tool output"))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn failure_item(ingest: &Ingest<'_, '_>, now: &str) -> Value {
    let input = &ingest.input;
    let event = input.event;
    let failure = event.get("failure").cloned().unwrap_or(Value::Null);
    let id = match opt_text(event, "failureItemId") {
        Some(id) => id.to_string(),
        None => ids::turn_item_from_provider_item(
            text(event, "driver"),
            &format!("terminal-failure:{}", text(event, "providerTurnId")),
        ),
    };
    let title = if text(&failure, "class") == "usage_limit" {
        "Usage limit reached"
    } else {
        "Provider error"
    };
    let mut item = json!({
        "id": id,
        "threadId": input.thread_id,
        "runId": input.run_id,
        "nodeId": input.node_id,
        "providerThreadId": event["providerThreadId"],
        "providerTurnId": event["providerTurnId"],
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": event["failureItemOrdinal"],
        "status": "failed",
        "title": title,
        "startedAt": event.get("retryStartedAt").cloned().unwrap_or_else(|| json!(now)),
        "completedAt": now,
        "updatedAt": now,
        "type": "error",
        "failure": failure,
    });
    if let Some(retry) = event.get("retry") {
        item["retry"] = retry.clone();
    }
    item
}

fn normalize(state: &dyn State, ingest: &mut Ingest<'_, '_>) -> Result<(), Refusal> {
    let event = ingest.input.event;
    match text(event, "type") {
        "app_thread.created" => {
            let offered = &event["appThread"];
            let existing = state.thread(text(offered, "id"))?;
            if let Some(existing) = &existing
                && (flag(event, "createOnly")
                    || (text(existing, "title") == text(offered, "title")
                        && model_selections_equal(
                            &existing["modelSelection"],
                            &offered["modelSelection"],
                        )))
            {
                return Ok(());
            }
            if existing.is_none() && set(offered, "worktreePath") && set(offered, "branch") {
                return Err(not_supported("a native subagent thread in a worktree"));
            }
            let now = ingest.now();
            let thread_id = text(offered, "id").to_string();
            let route = Route {
                thread_id: Some(&thread_id),
                ..Route::default()
            };
            match existing {
                None => ingest.emit("thread.created", route, offered.clone()),
                Some(existing) => ingest.emit(
                    "thread.metadata-updated",
                    route,
                    with(
                        &existing,
                        json!({
                            "title": offered["title"],
                            "modelSelection": offered["modelSelection"],
                            "updatedAt": now,
                        }),
                    ),
                ),
            }
        }
        "thread_model_selection.updated" => {
            let thread_id = text(event, "threadId");
            let Some(thread) = state.thread(thread_id)? else {
                return Ok(());
            };
            let current = thread["modelSelection"].clone();
            if text(&current, "instanceId") != text(event, "instanceId") {
                return Ok(());
            }
            let model = match event.get("modelChange") {
                Some(change) if text(change, "from") == text(&current, "model") => {
                    text(change, "to").to_string()
                }
                _ => text(&current, "model").to_string(),
            };
            let mut changed = model != text(&current, "model");
            let mut selection = current.clone();
            selection["model"] = json!(model);
            if let Some(options) = current.get("options").and_then(Value::as_array) {
                let empty = Vec::new();
                let changes = event
                    .get("changes")
                    .and_then(Value::as_array)
                    .unwrap_or(&empty);
                let options: Vec<Value> = options
                    .iter()
                    .map(|option| {
                        match changes.iter().find(|change| {
                            text(change, "id") == text(option, "id")
                                && change.get("from") == option.get("value")
                        }) {
                            Some(change) => {
                                changed = true;
                                with(option, json!({ "value": change["to"] }))
                            }
                            None => option.clone(),
                        }
                    })
                    .collect();
                selection["options"] = json!(options);
            }
            if !changed {
                return Ok(());
            }
            let now = ingest.now();
            let payload = with(
                &thread,
                json!({ "modelSelection": selection, "updatedAt": now }),
            );
            let id = text(&thread, "id").to_string();
            ingest.emit(
                "thread.model-selection-updated",
                Route {
                    thread_id: Some(&id),
                    ..Route::default()
                },
                payload,
            );
        }
        "provider_session.updated" => ingest.emit(
            "provider-session.updated",
            Route::default(),
            event["providerSession"].clone(),
        ),
        "provider_thread.updated" => {
            if set(event, "retainedNativeTurnIds") {
                return Err(not_supported("a provider rewind of its own turns"));
            }
            // Node builds the event through the schema, which fills defaults.
            let mut provider_thread = event["providerThread"].clone();
            crate::state::decoding_defaults(Some(Table::ProviderThreads), &mut provider_thread);
            let thread_id = opt_text(&provider_thread, "appThreadId")
                .unwrap_or(ingest.input.thread_id)
                .to_string();
            ingest.emit(
                "provider-thread.updated",
                Route {
                    thread_id: Some(&thread_id),
                    ..Route::default()
                },
                provider_thread,
            );
        }
        "provider_turn.updated" => {
            if repeats_ended_root_turn(state, &ingest.input)? {
                return Ok(());
            }
            let turn = event["providerTurn"].clone();
            let thread_id = opt_text(event, "threadId");
            if is_ended_turn(text(&turn, "status")) {
                let retained = string_list(event, "retainedRuntimeRequestIds");
                let turn_thread = thread_id.unwrap_or(ingest.input.thread_id).to_string();
                dismiss_native_requests(state, ingest, text(&turn, "id"), &turn_thread, &retained)?;
            }
            let node_id = text(&turn, "nodeId").to_string();
            ingest.emit(
                "provider-turn.updated",
                Route {
                    thread_id,
                    node_id: (!node_id.is_empty()).then_some(node_id.as_str()),
                    ..Route::default()
                },
                turn,
            );
        }
        "node.updated" => {
            let node = event["node"].clone();
            let thread_id = text(&node, "threadId").to_string();
            // Adapters send an unchanged node again with each text delta.
            if find(state, &thread_id, Table::Nodes, text(&node, "id"))?.as_ref() == Some(&node) {
                return Ok(());
            }
            let (run_id, node_id) = (
                opt_text(&node, "runId").map(str::to_string),
                text(&node, "id").to_string(),
            );
            ingest.emit(
                "node.updated",
                Route {
                    thread_id: Some(&thread_id),
                    run_id: run_id.as_deref(),
                    node_id: Some(&node_id),
                },
                node,
            );
        }
        "subagent.updated" | "message.updated" | "turn_item.updated" => {
            let (key, event_type) = match text(event, "type") {
                "subagent.updated" => ("subagent", "subagent.updated"),
                "message.updated" => ("message", "message.updated"),
                _ => ("turnItem", "turn-item.updated"),
            };
            let record = event[key].clone();
            if key == "turnItem" {
                check_item_storage(&record)?;
            }
            let thread_id = text(&record, "threadId").to_string();
            let run_id = opt_text(&record, "runId").map(str::to_string);
            let node_key = if key == "subagent" { "id" } else { "nodeId" };
            let node_id = opt_text(&record, node_key).map(str::to_string);
            ingest.emit(
                event_type,
                Route {
                    thread_id: Some(&thread_id),
                    run_id: run_id.as_deref(),
                    node_id: node_id.as_deref(),
                },
                record,
            );
        }
        "runtime_request.updated" => {
            let request = event["runtimeRequest"].clone();
            let node_id = opt_text(&request, "nodeId").map(str::to_string);
            ingest.emit(
                "runtime-request.updated",
                Route {
                    thread_id: opt_text(event, "threadId"),
                    node_id: node_id.as_deref(),
                    ..Route::default()
                },
                request,
            );
        }
        "plan.updated" => {
            let plan = event["plan"].clone();
            let thread_id = text(&plan, "threadId").to_string();
            let payload = if text(&plan, "kind") == "todo_list" {
                let previous = find(state, &thread_id, Table::Plans, text(&plan, "id"))?
                    .filter(|p| text(p, "kind") == "todo_list");
                let mut payload = with_step_durations(&plan, previous.as_ref(), ingest.env.now_ms);
                if let Some(run_id) = ingest.input.run_id {
                    payload["reportedByRunId"] = json!(run_id);
                }
                payload
            } else {
                plan.clone()
            };
            ingest.emit(
                "plan.updated",
                Route {
                    thread_id: Some(&thread_id),
                    run_id: opt_text(&plan, "runId"),
                    node_id: opt_text(&plan, "nodeId"),
                },
                payload,
            );
        }
        "steer.updated" => {
            let thread_id = text(event, "threadId");
            let item_id = ids::user_turn_item(text(event, "messageId"));
            let Some(item) = find(state, thread_id, Table::TurnItems, &item_id)? else {
                return Ok(());
            };
            let status = text(event, "status");
            let launch_notice = text(&item, "type") == "notification"
                && item.get("source").is_some_and(|source| {
                    text(source, "kind") == "system" && set(source, "launchedThreadId")
                });
            if !matches!(text(&item, "type"), "user_message" | "notification")
                || text(&item, "runId") != text(event, "runId")
                || text(&item, "status") == status
                || !matches!(text(&item, "status"), "pending" | "completed")
                || (status == "cancelled" && launch_notice)
            {
                return Ok(());
            }
            let now = ingest.now();
            let payload = with(
                &item,
                json!({
                    "status": status,
                    "completedAt": if status == "pending" { Value::Null } else { json!(now) },
                    "updatedAt": now,
                }),
            );
            let thread = text(&item, "threadId").to_string();
            let run_id = opt_text(&item, "runId").map(str::to_string);
            let node_id = opt_text(&item, "nodeId").map(str::to_string);
            ingest.emit(
                "turn-item.updated",
                Route {
                    thread_id: Some(&thread),
                    run_id: run_id.as_deref(),
                    node_id: node_id.as_deref(),
                },
                payload,
            );
        }
        // The session manager handles these before ingestion.
        "background_work.updated"
        | "background_work.lost"
        | "command_output.delta"
        | "prompt_suggestion.updated" => {}
        "turn.terminal" => {
            let retained = string_list(event, "retainedRuntimeRequestIds");
            let thread_id = ingest.input.thread_id.to_string();
            dismiss_native_requests(
                state,
                ingest,
                text(event, "providerTurnId"),
                &thread_id,
                &retained,
            )?;
            end_root_provider_turn(state, ingest)?;
            if text(event, "status") == "failed" {
                // A hub connected to the provider could add the reset time; that is not ported.
                let now = ingest.now();
                let item = failure_item(ingest, &now);
                ingest.emit("turn-item.updated", Route::default(), item);
            }
        }
        other => return Err(not_supported(format!("the {other} provider event"))),
    }
    Ok(())
}

fn string_list<'a>(value: &'a Value, key: &str) -> Vec<&'a str> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Whether the run, or its claim on the provider thread, still holds. A late
/// event of an earlier run is dropped whole.
fn still_applies(state: &dyn State, input: &Value) -> Result<bool, Refusal> {
    let thread_id = text(input, "threadId");
    let run = |id: &str| -> Result<Option<Value>, Refusal> {
        Ok(state
            .rows(thread_id, Table::Runs)?
            .into_iter()
            .find(|run| text(run, "id") == id))
    };
    if let Some(expected) = input.get("writeIfRunCurrent") {
        return Ok(run(text(expected, "runId"))?.is_some_and(|run| {
            run["status"] == expected["expectedStatus"]
                && run["activeAttemptId"] == expected["activeAttemptId"]
        }));
    }
    if let Some(expected) = input.get("writeIfProviderThreadOwner") {
        let owner = state
            .rows(thread_id, Table::ProviderThreads)?
            .into_iter()
            .find(|thread| thread["id"] == expected["providerThreadId"]);
        return Ok(owner
            .is_some_and(|thread| thread["lastRunOrdinal"] == expected["expectedLastRunOrdinal"])
            && run(text(expected, "runId"))?
                .is_some_and(|run| run["activeAttemptId"] == expected["activeAttemptId"]));
    }
    Ok(true)
}

/// The events one provider event produces. `input` is the encoded
/// `ProviderEventIngestInput`.
pub fn ingest(state: &dyn State, input: &Value, env: &mut Env<'_>) -> Result<Plan, Refusal> {
    let mut ingest = Ingest {
        input: Input::new(input),
        env,
        events: Vec::new(),
    };
    normalize(state, &mut ingest)?;
    if !still_applies(state, input)? {
        return Ok(Plan::default());
    }
    let event = ingest.input.event;
    let move_turn_item_to_end = (text(event, "type") == "steer.updated"
        && text(event, "status") == "completed"
        && flag(event, "atPromptStart"))
    .then(|| {
        ingest.events.iter().find(|update| {
            update.event_type == "turn-item.updated"
                && text(&update.payload, "type") == "user_message"
        })
    })
    .flatten()
    .map(|update| text(&update.payload, "id").to_string());
    Ok(Plan {
        events: ingest.events,
        move_turn_item_to_end,
        ..Plan::default()
    })
}

/// What follows once `ingest`'s events are stored, each batch its own write.
pub fn after_ingest(
    state: &dyn State,
    input: &Value,
    env: &mut Env<'_>,
) -> Result<Vec<Plan>, Refusal> {
    let event = &input["event"];
    if text(event, "type") != "subagent.updated" {
        return Ok(Vec::new());
    }
    let subagent = &event["subagent"];
    let child_id = text(subagent, "childThreadId");
    if text(subagent, "origin") != "provider_native" || child_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut plans = Vec::new();
    let mut push = |env: &mut Env<'_>, event_type: &str, payload: Value| {
        let mut ingest = Ingest {
            input: Input::new(input),
            env,
            events: Vec::new(),
        };
        ingest.emit(
            event_type,
            Route {
                thread_id: Some(child_id),
                ..Route::default()
            },
            payload,
        );
        plans.push(Plan {
            events: ingest.events,
            ..Plan::default()
        });
    };

    // The child's thread shows the model its subagent reports.
    let model = opt_text(subagent, "model");
    if (model.is_some() || set(subagent, "modelSelection"))
        && let Some(thread) = state.thread(child_id)?
    {
        let current = thread["modelSelection"].clone();
        let reported = match subagent.get("modelSelection") {
            Some(selection) => selection.clone(),
            None => match model {
                Some(model) if model != text(&current, "model") => {
                    json!({ "instanceId": current["instanceId"], "model": model })
                }
                _ => current.clone(),
            },
        };
        if !model_selections_equal(&current, &reported) {
            let now = env.now_iso();
            push(
                env,
                "thread.model-selection-updated",
                with(
                    &thread,
                    json!({ "modelSelection": reported, "updatedAt": now }),
                ),
            );
        }
    }

    // A resumed subagent's thread is not settled by an earlier settle.
    let active = matches!(text(subagent, "status"), "pending" | "running" | "waiting");
    if set(subagent, "startedAt")
        && active
        && let Some(thread) = state.thread(child_id)?
        && text(&thread, "settledOverride") == "settled"
        && set(&thread, "settledAt")
        && time_ms(&thread, "settledAt") <= time_ms(subagent, "startedAt")
    {
        let now = env.now_iso();
        push(
            env,
            "thread.unsettled",
            with(
                &thread,
                json!({
                    "settledOverride": null,
                    "settledAt": null,
                    "unsettledAt": now,
                    "updatedAt": now,
                }),
            ),
        );
    }
    Ok(plans)
}
