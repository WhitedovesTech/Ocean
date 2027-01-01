//! Starting a queued message on another provider than the one the thread is on:
//! `startNextQueuedRun`'s switch path.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::{
    Delivery, Thread, conversation_provider_thread,
    handoff_run::{
        HandoffItem, delivered, ensure_context_handoff, handoff_item, is_handoff_source, live,
        pending_fork, retired_by_compaction, root_threads, source_point,
    },
    model_switch_since, notification_turn_item, provider_predates_boundary,
    started_by_scheduled_fresh_run, work_started_at,
};
use crate::{
    Emitter, Env, PendingEffect, PendingEvent, Plan, Refusal, State, fork_history,
    handoff::{self, HistoryItem, HistoryMode, ProviderHandoff},
    ids, not_supported,
    rules::*,
    state::Table,
    switch, unavailable_agent,
};

/// What the queue knows about the run it starts.
pub(crate) struct QueuedSwitch<'a> {
    pub thread: &'a Value,
    pub run: &'a Value,
    pub message: &'a Value,
    /// The selection the run starts on.
    pub selection: &'a Value,
    pub ordinal: i64,
    pub delivery: Delivery,
    /// The folder the run works in, and the scope it may keep.
    pub cwd: &'a str,
    pub scope: Option<&'a Value>,
}

struct Events<'a> {
    events: Vec<PendingEvent>,
    thread_id: &'a str,
    run_id: &'a str,
    instance_id: &'a str,
}

impl Events<'_> {
    fn push(
        &mut self,
        env: &mut Env<'_>,
        event_type: &str,
        node_id: Option<&str>,
        of_run: bool,
        payload: Value,
    ) -> &mut PendingEvent {
        let index = self.events.len();
        self.events.push(PendingEvent {
            event_id: format!("event:{}", env.ids.uuid_v7()),
            thread_id: self.thread_id.to_string(),
            event_type: event_type.to_string(),
            occurred_at: env.now_iso(),
            payload,
            run_id: of_run.then(|| self.run_id.to_string()),
            node_id: node_id.map(str::to_string),
            driver: None,
            provider_instance_id: Some(self.instance_id.to_string()),
            raw_event_id: None,
            cleanup: None,
        });
        &mut self.events[index]
    }
}

pub(crate) fn start(
    state: &dyn State,
    env: &mut Env<'_>,
    queued: QueuedSwitch<'_>,
) -> Result<Plan, Refusal> {
    let thread_id = text(queued.thread, "id");
    let records = Thread::load(state, queued.thread.clone(), thread_id)?;
    let run = queued.run;
    let run_id = text(run, "id");
    let instance_id = text(queued.selection, "instanceId").to_string();
    let now = env.now_iso();
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let root_node_id = text(run, "rootNodeId").to_string();
    let (Some(root_node), Some(attempt), Some(stored)) = (
        by_id(&nodes, &root_node_id),
        by_id(&attempts, text(run, "activeAttemptId")),
        by_id(&records.provider_threads, text(run, "providerThreadId")),
    ) else {
        return Err(not_supported("a queued run without its execution records"));
    };

    let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
    let retired: HashSet<String> = retired_by_compaction(&records);
    let notification = set(queued.message, "notification");
    let active = if notification {
        by_id(
            &records.provider_threads,
            records.field("activeProviderThreadId"),
        )
    } else {
        conversation_provider_thread(&records)
    };
    // A queued message that follows the conversation moves with it.
    let follows_current = follows_current_conversation(Some(queued.message));
    let follows_latest = follows_current
        || text(stored, "providerInstanceId") != text(run, "providerInstanceId")
        || provider_predates_boundary(stored, boundary)
        || retired.contains(text(stored, "id"))
        || (!notification
            && active.is_some_and(|active| {
                active["id"] != stored["id"]
                    && started_by_scheduled_fresh_run(&records, stored)
                    && !started_by_scheduled_fresh_run(&records, active)
            }));
    let target = if follows_latest {
        match active {
            Some(active)
                if text(active, "providerInstanceId") == instance_id
                    && !provider_predates_boundary(active, boundary) =>
            {
                Some(active)
            }
            _ => root_threads(&records, &instance_id, &retired)
                .first()
                .copied(),
        }
    } else {
        Some(stored)
    };
    let info = env
        .providers
        .get(&instance_id)
        .ok_or_else(unavailable_agent)?;
    let queued_thread = match target {
        Some(target) => target.clone(),
        None => {
            let pending = if text(stored, "providerInstanceId") == instance_id {
                format!("pending:{run_id}")
            } else {
                format!("pending:{run_id}:{instance_id}")
            };
            json!({
                "id": ids::provider_thread(&info.driver, &pending),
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
            })
        }
    };
    let queued_thread_id = text(&queued_thread, "id").to_string();

    let selection_changed =
        !model_selections_equal(&records.thread["modelSelection"], queued.selection);
    let differs = active.is_some_and(|active| text(active, "providerInstanceId") != instance_id);
    let from_active = follows_current && differs;
    let plan = if selection_changed || from_active {
        let mut owned = records.thread.clone();
        if let Some(active) = active.filter(|_| from_active) {
            owned["modelSelection"]["instanceId"] = active["providerInstanceId"].clone();
        }
        Some(switch::plan(state, env, &owned, queued.selection)?)
    } else {
        None
    };
    let resumes = plan.as_ref().is_some_and(|plan| plan.restarts_and_resumes);
    let mut detached: Vec<&Value> = Vec::new();
    let mut busy = false;
    for session in &records.provider_sessions {
        let Some(plan) = plan.as_ref() else { break };
        if !live(session) || !plan.release.iter().any(|id| id == text(session, "id")) {
            continue;
        }
        let shared = flag(
            &session["capabilities"]["sessions"],
            "supportsMultipleProviderThreadsPerSession",
        );
        let working = env
            .live_sessions
            .iter()
            .find(|open| open.id == text(session, "id"))
            .is_some_and(|open| {
                if shared {
                    open.busy_threads.iter().any(|id| id == thread_id)
                } else {
                    open.busy
                }
            });
        if working {
            busy = true;
        } else {
            detached.push(session);
        }
    }
    let mut events = Events {
        events: Vec::new(),
        thread_id,
        run_id,
        instance_id: &instance_id,
    };
    // Nobody waits on a queued start to refuse it, and a restart would resume
    // the busy session's own conversation, so the queue waits.
    if busy && resumes {
        for queued in records
            .runs
            .iter()
            .filter(|run| text(run, "status") == "queued")
        {
            let mut held = queued.clone();
            held["queueHeld"] = json!(true);
            let event = events.push(env, "run.updated", None, false, held);
            event.run_id = Some(text(queued, "id").to_string());
            event.provider_instance_id = Some(text(queued, "providerInstanceId").to_string());
        }
        return Ok(Plan {
            events: events.events,
            ..Plan::default()
        });
    }
    let resumes_across = plan.as_ref().is_some_and(|plan| plan.instance_changed)
        && resumes
        && active.is_some_and(|active| set(active, "nativeThreadRef"));
    let mut deliver_to = queued_thread.clone();
    if let Some(active) = active.filter(|_| resumes_across) {
        for key in [
            "status",
            "nativeThreadRef",
            "nativeConversationHeadRef",
            "nativeMetadata",
        ] {
            deliver_to[key] = active[key].clone();
        }
    }

    let latest_completed = records
        .runs
        .iter()
        .rfind(|run| text(run, "status") == "completed");
    let latest_source = records.runs.iter().rfind(|run| is_handoff_source(run));
    let last_delivered = records.runs.iter().rfind(|source| {
        is_handoff_source(source)
            && text(source, "providerThreadId") == queued_thread_id
            && (text(source, "status") == "completed"
                || records.provider_turns.iter().any(|turn| {
                    turn["runAttemptId"] == source["activeAttemptId"] && delivered(turn)
                }))
    });
    let after = last_delivered.map_or(0, |run| int(run, "ordinal"));
    let covered: Vec<&Value> = match latest_source {
        Some(latest)
            if !resumes_across
                && (differs || text(latest, "providerInstanceId") != instance_id) =>
        {
            records
                .runs
                .iter()
                .filter(|source| {
                    is_handoff_source(source)
                        && int(source, "ordinal") >= boundary
                        && int(source, "ordinal") > after
                        && int(source, "ordinal") <= int(latest, "ordinal")
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let full = !set(&deliver_to, "nativeThreadRef");
    // A fork's context that is still pending arrives by its own transfer.
    let adds_history =
        !covered.is_empty() || (differs && pending_fork(state, thread_id)?.is_none());
    let inherited = if !resumes_across && full && boundary == 0 && adds_history {
        fork_history::inherited(state, &records.thread, HistoryMode::Bounded)?
    } else {
        Vec::new()
    };
    let from_instance = covered.first().and(latest_source).map_or_else(
        || {
            active
                .map_or("", |active| text(active, "providerInstanceId"))
                .to_string()
        },
        |run| text(run, "providerInstanceId").to_string(),
    );
    let history = (!covered.is_empty() || !inherited.is_empty()) && !from_instance.is_empty();
    let mut handoff = None;
    let mut transfer = None;
    if history {
        let transfer_id = ids::join_id(
            "context-transfer",
            &[
                "type",
                "provider_handoff",
                "source-thread",
                thread_id,
                "target-thread",
                thread_id,
                &env.ids.uuid_v4(),
            ],
        );
        ensure_context_handoff(
            &Emitter::new(&format!("command:system:start-queued:{run_id}")),
            &info.capabilities,
            &instance_id,
            !full,
        )?;
        let run_ids: Vec<Option<&str>> = covered.iter().map(|run| Some(text(run, "id"))).collect();
        let mut items: Vec<HistoryItem> = inherited;
        items.extend(state.handoff_items(thread_id, Some(&run_ids), HistoryMode::Switch)?);
        let mut from_threads: Vec<Value> = Vec::new();
        for source in &covered {
            if set(source, "providerThreadId")
                && !from_threads.contains(&source["providerThreadId"])
            {
                from_threads.push(source["providerThreadId"].clone());
            }
        }
        if covered.is_empty() {
            from_threads.extend(active.map(|active| active["id"].clone()));
        }
        let prepared = handoff::provider_handoff(ProviderHandoff {
            id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, &from_instance, &instance_id),
            thread_id,
            source_thread_id: None,
            target_run_id: run_id,
            transfer_id: json!(transfer_id),
            from_provider_thread_ids: from_threads,
            to_provider_thread_id: &queued_thread_id,
            covered: match (covered.first(), covered.last()) {
                (Some(first), Some(last)) => (int(first, "ordinal"), int(last, "ordinal")),
                _ => (1, 1),
            },
            runs: &records.runs,
            strategy: if full {
                "full_thread_summary"
            } else {
                "delta_since_target_last_seen"
            },
            items: &items,
            created_at: &now,
            token_cap: env
                .settings
                .handoff_token_cap
                .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
        });
        let base = match last_delivered.filter(|_| !full) {
            Some(run) => source_point(&records, state, run)?,
            None => Value::Null,
        };
        let source = match latest_source.filter(|_| !covered.is_empty()) {
            Some(latest) => source_point(&records, state, latest)?,
            None => json!({ "threadId": thread_id }),
        };
        transfer = Some(json!({
            "id": transfer_id,
            "type": "provider_handoff",
            "sourceThreadId": thread_id,
            "targetThreadId": thread_id,
            "sourcePoint": source,
            "basePoint": base,
            "sourceProviderInstanceId": from_instance,
            "targetProviderInstanceId": instance_id,
            "targetRunId": run_id,
            "status": "consumed",
            "resolution": {
                "strategy": if full { "portable_context" } else { "delta_context" },
                "contextHandoffId": prepared["id"],
            },
            "createdBy": queued.message["createdBy"],
            "error": null,
            "createdAt": now,
            "updatedAt": now,
            "consumedAt": now,
        }));
        handoff = Some(prepared);
    } else if latest_completed.is_none() && records.field("historyOrigin") == "v1_import" {
        return Err(not_supported("changing the provider of an imported thread"));
    }

    let scope = match queued.scope {
        Some(scope) => scope.clone(),
        None => json!({
            "id": ids::checkpoint_scope(thread_id, "root"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": root_node_id,
            "parentScopeId": null,
            "providerThreadId": queued_thread_id,
            "kind": "root_run",
            "ordinalWithinParent": 0,
            "advancesAppRunCount": true,
            "cwd": queued.cwd,
            "createdAt": now,
        }),
    };
    let kept_session = opt_text(&queued_thread, "providerSessionId").filter(|id| {
        !resumes_across
            && !plan
                .as_ref()
                .is_some_and(|plan| plan.release.iter().any(|release| release == id))
    });
    let session_id = match kept_session {
        Some(id) => id.to_string(),
        None if flag(
            &info.capabilities["sessions"],
            "supportsMultipleProviderThreadsPerSession",
        ) =>
        {
            ids::shared_provider_session(&instance_id)
        }
        None => ids::thread_provider_session(&instance_id, thread_id, &env.ids.uuid_v4()),
    };
    let ordinal = queued.ordinal;
    let mut provider_thread = deliver_to;
    provider_thread["providerSessionId"] = json!(session_id);
    if provider_thread["status"] != "error" {
        provider_thread["status"] = json!("not_loaded");
    }
    if queued_thread["firstRunOrdinal"].is_null() {
        provider_thread["firstRunOrdinal"] = json!(ordinal);
    } else {
        provider_thread["firstRunOrdinal"] = queued_thread["firstRunOrdinal"].clone();
    }
    provider_thread["lastRunOrdinal"] = json!(ordinal);
    provider_thread["updatedAt"] = json!(now);
    if let (Some(handoff), Some(held)) = (&handoff, provider_thread["handoffIds"].as_array_mut()) {
        held.push(handoff["id"].clone());
    }

    let mut starting = run.clone();
    starting["modelSelection"] = queued.selection.clone();
    starting["providerInstanceId"] = json!(instance_id);
    starting["providerThreadId"] = json!(queued_thread_id);
    starting["ordinal"] = json!(ordinal);
    starting["status"] = json!("starting");
    starting["queuePosition"] = Value::Null;
    starting["startedAt"] = Value::Null;
    starting["contextHandoffId"] = handoff
        .as_ref()
        .map_or(Value::Null, |handoff| handoff["id"].clone());
    if let Some(started) = work_started_at(
        &records.runs,
        &records.subagents,
        queued.message,
        queued.delivery,
    ) {
        starting["workStartedAt"] = started;
    }

    let message = queued.message;
    let message_id = text(message, "id");
    let existing = records.turn_items.iter().find(|item| {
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
                "providerThreadId": queued_thread_id,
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
    item["providerThreadId"] = json!(queued_thread_id);
    item["inputIntent"] = json!("queued_turn");
    item["status"] = json!("completed");
    item["startedAt"] = json!(now);
    item["completedAt"] = json!(now);
    item["updatedAt"] = json!(now);
    if handoff.is_none()
        && let Some(switch) =
            model_switch_since(&records.runs, &records.turn_items, queued.selection, None)
    {
        item["modelSwitch"] = switch;
    }
    let shown = handoff.as_ref().map(|handoff| {
        handoff_item(HandoffItem {
            thread_id,
            run_id,
            root_node_id: &root_node_id,
            ordinal,
            provider_thread_id: &queued_thread_id,
            shown: handoff,
            title: "Provider handoff",
            covered: &covered,
            from_instance: Some(from_instance.as_str()).filter(|from| !from.is_empty()),
            instance_id: &instance_id,
            to_model: &queued.selection["model"],
            now: &now,
        })
    });

    // Node allocates the effect's unique part before the events' ids.
    let effect_nonce = env.ids.uuid_v7();
    let node = Some(root_node_id.as_str());
    if selection_changed {
        let mut payload = records.thread.clone();
        payload["providerInstanceId"] = json!(instance_id);
        payload["modelSelection"] = queued.selection.clone();
        payload["updatedAt"] = json!(now);
        let kind = if instance_id == records.field("providerInstanceId") {
            "thread.model-selection-updated"
        } else {
            "thread.provider-switched"
        };
        events.push(env, kind, None, false, payload);
    }
    if let (Some(transfer), Some(handoff)) = (transfer, handoff) {
        events.push(env, "context-transfer.created", None, true, transfer);
        events.push(env, "context-handoff.updated", None, true, handoff);
    }
    if let Some(shown) = shown {
        events.push(env, "turn-item.updated", node, true, shown);
    }
    let detail = "Provider or model selection changed.";
    for session in &detached {
        let detached_id = text(session, "id");
        let event = events.push(
            env,
            "provider-session.detached",
            None,
            false,
            json!({ "providerSessionId": detached_id, "detachedAt": now, "reason": detail }),
        );
        event.driver = Some(text(session, "driver").to_string());
        event.provider_instance_id = Some(text(session, "providerInstanceId").to_string());
    }
    if queued.scope.is_none()
        || text(stored, "id") != queued_thread_id
        || text(attempt, "providerInstanceId") != instance_id
    {
        let mut scope_payload = scope.clone();
        scope_payload["providerThreadId"] = json!(queued_thread_id);
        events.push(env, "checkpoint-scope.created", node, true, scope_payload);
        let mut updated = root_node.clone();
        updated["providerThreadId"] = json!(queued_thread_id);
        updated["checkpointScopeId"] = scope["id"].clone();
        events.push(env, "node.updated", node, true, updated);
        let mut new_attempt = attempt.clone();
        new_attempt["providerInstanceId"] = json!(instance_id);
        new_attempt["providerThreadId"] = json!(queued_thread_id);
        events.push(env, "run-attempt.updated", node, true, new_attempt);
    }
    events.push(env, "provider-thread.updated", None, false, provider_thread);
    events.push(
        env,
        "turn-item.updated",
        node,
        true,
        notification_turn_item(item, message),
    );
    events.push(env, "run.updated", node, true, starting);

    let command_id = format!("command:system:start-queued:{run_id}");
    let mut effects: Vec<PendingEffect> = detached
        .iter()
        .map(|session| {
            let detached_id = text(session, "id");
            let mut request = json!({
                "type": "provider-session.detach",
                "providerSessionId": detached_id,
                "detail": detail,
            });
            if let Some(active) = active.filter(|_| resumes_across)
                && opt_text(active, "providerSessionId") == Some(detached_id)
            {
                request["handoffProviderThread"] = active.clone();
                request["handoffRunId"] = json!(run_id);
            }
            PendingEffect {
                effect_id: format!("effect:{command_id}:provider-session.detach:{detached_id}"),
                command_id: command_id.clone(),
                thread_id: thread_id.to_string(),
                effect_type: "provider-session.detach".to_string(),
                payload: request,
                available_at: None,
            }
        })
        .collect();
    effects.push(PendingEffect {
        effect_id: format!("effect:{command_id}:provider-turn.start:{run_id}:event:{effect_nonce}"),
        command_id,
        thread_id: thread_id.to_string(),
        effect_type: "provider-turn.start".to_string(),
        payload: json!({ "type": "provider-turn.start", "runId": run_id }),
        available_at: None,
    });
    Ok(Plan {
        events: events.events,
        effects,
        ..Plan::default()
    })
}
