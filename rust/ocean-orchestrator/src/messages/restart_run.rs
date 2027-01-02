//! A steer that gives up the running turn and runs the same run again, on
//! another provider or account when the message picked one.

use serde_json::{Value, json};

use super::{
    Thread, checkpoint_cwd,
    handoff_run::{
        HandoffItem, ensure_context_handoff, handoff_item, retired_by_compaction, root_threads,
        source_point,
    },
};
use crate::{
    Emitter, Env, Refusal, State,
    delegated_delivery::accept_wake,
    emit::Meta,
    handoff::{self, HistoryMode, ProviderHandoff},
    ids, not_supported,
    rules::*,
    state::Table,
    switch, unavailable_agent,
};

/// The run that is restarted and the turn it gives up.
pub(crate) struct Restart<'a> {
    pub thread: &'a Value,
    pub target: &'a Value,
    pub provider_thread: &'a Value,
    pub selection: &'a Value,
    pub message_id: &'a str,
    pub created_by: &'a Value,
}

/// The new attempt, for the steering message and the effect.
pub(crate) struct Restarted {
    pub root_node_id: String,
    pub provider_thread_id: Value,
    pub handed_off: bool,
    /// What becomes of the session the turn ran in.
    pub transition: Option<Value>,
}

/// What `dispatchSteerIntoRun` stores before the steering message of a restart.
pub(crate) fn restart_run(
    state: &dyn State,
    env: &mut Env<'_>,
    emit: &mut Emitter,
    restart: &Restart<'_>,
    ordinal: i64,
) -> Result<Restarted, Refusal> {
    let thread_id = text(restart.thread, "id");
    let records = Thread::load(state, restart.thread.clone(), thread_id)?;
    let target = restart.target;
    let run_id = text(target, "id");
    let instance_id = text(restart.selection, "instanceId");
    let old_instance = text(target, "providerInstanceId");
    let instance_changed = old_instance != instance_id;
    let now = env.now_iso();
    let attempts = state.rows(thread_id, Table::Attempts)?;
    let nodes = state.rows(thread_id, Table::Nodes)?;
    let old_node_id = text(target, "rootNodeId");
    let attempt_ordinal = attempts
        .iter()
        .filter(|attempt| text(attempt, "runId") == run_id)
        .map(|attempt| int(attempt, "attemptOrdinal"))
        .max()
        .unwrap_or(0)
        .max(0)
        + 1;
    let attempt_id = ids::run_attempt(run_id, attempt_ordinal);
    let root_node_id = ids::root_node_attempt(run_id, attempt_ordinal);

    // Another account of the same provider resumes the native thread.
    let resumes_across = instance_changed && set(restart.provider_thread, "nativeThreadRef") && {
        let mut running = restart.thread.clone();
        running["modelSelection"] = target["modelSelection"].clone();
        switch::plan(state, env, &running, restart.selection)?.restarts_and_resumes
    };
    let mut provider_thread = restart.provider_thread.clone();
    let mut transition = None;
    let mut handed_off = None;
    if instance_changed && !resumes_across {
        let info = env
            .providers
            .get(instance_id)
            .ok_or_else(unavailable_agent)?;
        ensure_context_handoff(emit, &info.capabilities, instance_id, false)?;
        let retired = retired_by_compaction(&records);
        let existing = root_threads(&records, instance_id, &retired)
            .into_iter()
            .find(|candidate| candidate["id"] != restart.provider_thread["id"]);
        let session_id = match existing.and_then(|thread| opt_text(thread, "providerSessionId")) {
            Some(id) => id.to_string(),
            None if flag(
                &info.capabilities["sessions"],
                "supportsMultipleProviderThreadsPerSession",
            ) =>
            {
                ids::shared_provider_session(instance_id)
            }
            None => ids::thread_provider_session(instance_id, thread_id, &env.ids.uuid_v4()),
        };
        provider_thread = match existing {
            Some(existing) => {
                let mut thread = existing.clone();
                thread["providerSessionId"] = json!(session_id);
                thread["lastRunOrdinal"] = target["ordinal"].clone();
                thread["updatedAt"] = json!(now);
                thread
            }
            None => json!({
                "id": ids::pending_provider_thread(&info.driver, &attempt_id),
                "driver": info.driver,
                "providerInstanceId": instance_id,
                "providerSessionId": session_id,
                "appThreadId": thread_id,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": "not_loaded",
                "firstRunOrdinal": target["ordinal"],
                "lastRunOrdinal": target["ordinal"],
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": now,
                "updatedAt": now,
            }),
        };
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
        let boundary = context_boundary_ordinal(&records.runs, &records.turn_items);
        let run_ids: Vec<Option<&str>> = records
            .runs
            .iter()
            .filter(|run| int(run, "ordinal") >= boundary)
            .map(|run| Some(text(run, "id")))
            .collect();
        let items = state.handoff_items(
            thread_id,
            (boundary != 0).then_some(run_ids.as_slice()),
            HistoryMode::Bounded,
        )?;
        let handoff = handoff::provider_handoff(ProviderHandoff {
            id: handoff::handoff_id(&env.ids.uuid_v4(), thread_id, old_instance, instance_id),
            thread_id,
            source_thread_id: None,
            target_run_id: run_id,
            transfer_id: json!(transfer_id),
            from_provider_thread_ids: vec![restart.provider_thread["id"].clone()],
            to_provider_thread_id: text(&provider_thread, "id"),
            covered: (boundary.max(1), int(target, "ordinal")),
            runs: &records.runs,
            strategy: "full_thread_summary",
            items: &items,
            created_at: &now,
            token_cap: env
                .settings
                .handoff_token_cap
                .unwrap_or(handoff::DEFAULT_TOKEN_CAP),
        });
        let mut handoff_ids = provider_thread["handoffIds"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !handoff_ids.contains(&handoff["id"]) {
            handoff_ids.push(handoff["id"].clone());
        }
        provider_thread["handoffIds"] = Value::Array(handoff_ids);
        let transfer = json!({
            "id": transfer_id,
            "type": "provider_handoff",
            "sourceThreadId": thread_id,
            "targetThreadId": thread_id,
            "sourcePoint": source_point(&records, state, target)?,
            "basePoint": null,
            "sourceProviderInstanceId": old_instance,
            "targetProviderInstanceId": instance_id,
            "targetRunId": run_id,
            "status": "consumed",
            "resolution": { "strategy": "portable_context", "contextHandoffId": handoff["id"] },
            "createdBy": restart.created_by,
            "error": null,
            "createdAt": now,
            "updatedAt": now,
            "consumedAt": now,
        });
        transition = Some(json!({ "type": "detach" }));
        handed_off = Some((handoff, transfer));
    } else if resumes_across {
        let session_id = ids::thread_provider_session(instance_id, thread_id, &env.ids.uuid_v4());
        provider_thread["providerInstanceId"] = json!(instance_id);
        provider_thread["providerSessionId"] = json!(session_id);
        provider_thread["status"] = json!("not_loaded");
        provider_thread["updatedAt"] = json!(now);
        transition = Some(json!({
            "type": "replace",
            "replacementProviderSessionId": session_id,
        }));
    }

    let session_cwd = records
        .provider_sessions
        .iter()
        .find(|session| session["id"] == restart.provider_thread["providerSessionId"])
        .and_then(|session| opt_text(session, "cwd"));
    let cwd = checkpoint_cwd(state, env, restart.thread)?
        .or_else(|| opt_text(restart.thread, "worktreePath").map(str::to_string))
        .or_else(|| session_cwd.map(str::to_string))
        .ok_or_else(|| not_supported("a thread whose workspace folder is unknown"))?;
    let scope = json!({
        "id": ids::checkpoint_scope(thread_id, "root"),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": root_node_id,
        "parentScopeId": null,
        "providerThreadId": provider_thread["id"],
        "kind": "root_run",
        "ordinalWithinParent": 0,
        "advancesAppRunCount": true,
        "cwd": cwd,
        "createdAt": now,
    });

    let old = Meta::run(run_id, old_instance).node(old_node_id);
    if let Some(attempt) = attempts
        .iter()
        .find(|attempt| attempt["id"] == target["activeAttemptId"])
    {
        let mut attempt = attempt.clone();
        attempt["status"] = json!("superseded");
        attempt["completedAt"] = json!(now);
        emit.event(env, "run-attempt.updated", thread_id, old.clone(), attempt);
    }
    if let Some(node) = nodes.iter().find(|node| text(node, "id") == old_node_id) {
        let mut node = node.clone();
        node["status"] = json!("interrupted");
        node["completedAt"] = json!(now);
        emit.event(env, "node.updated", thread_id, old, node);
    }
    if !model_selections_equal(&target["modelSelection"], restart.selection) {
        let mut thread = restart.thread.clone();
        thread["providerInstanceId"] = json!(instance_id);
        thread["modelSelection"] = restart.selection.clone();
        thread["updatedAt"] = json!(now);
        emit.event(
            env,
            if instance_changed {
                "thread.provider-switched"
            } else {
                "thread.model-selection-updated"
            },
            thread_id,
            Meta::provider(instance_id),
            thread,
        );
    }
    if instance_changed {
        let meta = Meta {
            driver: opt_text(&provider_thread, "driver"),
            ..Meta::provider(instance_id)
        };
        emit.event(
            env,
            "provider-thread.updated",
            thread_id,
            meta,
            provider_thread.clone(),
        );
    }
    let on_run = Meta::run(run_id, instance_id);
    if let Some((handoff, transfer)) = &handed_off {
        let meta = on_run.clone();
        emit.event(
            env,
            "context-handoff.updated",
            thread_id,
            meta,
            handoff.clone(),
        );
        let meta = on_run.clone();
        emit.event(
            env,
            "context-transfer.created",
            thread_id,
            meta,
            transfer.clone(),
        );
    }
    let mut run = target.clone();
    run["providerInstanceId"] = json!(instance_id);
    run["modelSelection"] = restart.selection.clone();
    run["providerThreadId"] = provider_thread["id"].clone();
    run["rootNodeId"] = json!(root_node_id);
    run["activeAttemptId"] = json!(attempt_id);
    run["userMessageId"] = json!(restart.message_id);
    run["status"] = json!("starting");
    if let Some((handoff, _)) = &handed_off {
        run["contextHandoffId"] = handoff["id"].clone();
    }
    let attempt = json!({
        "id": attempt_id,
        "runId": run_id,
        "attemptOrdinal": attempt_ordinal,
        "rootNodeId": root_node_id,
        "providerInstanceId": instance_id,
        "providerThreadId": provider_thread["id"],
        "providerTurnId": null,
        "reason": "steering_restart",
        "status": "pending",
        "startedAt": null,
        "completedAt": null,
    });
    let node = json!({
        "id": root_node_id,
        "threadId": thread_id,
        "runId": run_id,
        "parentNodeId": null,
        "rootNodeId": root_node_id,
        "kind": "root_turn",
        "status": "pending",
        "countsForRun": true,
        "providerThreadId": provider_thread["id"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": scope["id"],
        "startedAt": null,
        "completedAt": null,
    });
    let meta = on_run.clone().node(&root_node_id);
    emit.event(env, "run.updated", thread_id, meta.clone(), run);
    emit.event(env, "run-attempt.created", thread_id, meta.clone(), attempt);
    emit.event(env, "node.updated", thread_id, meta.clone(), node);
    emit.event(
        env,
        "checkpoint-scope.created",
        thread_id,
        meta.clone(),
        scope,
    );
    // The new message replaces the run's input, so a wake it was running could
    // not be settled at its end. Its turn ran, so the wake arrived.
    accept_wake(
        state,
        thread_id,
        restart.thread,
        text(target, "userMessageId"),
        env,
        emit,
    )?;
    if let Some((handoff, _)) = &handed_off {
        let range = &handoff["coveredRunOrdinals"];
        let covered: Vec<&Value> = records
            .runs
            .iter()
            .filter(|run| {
                int(run, "ordinal") >= int(range, "from") && int(run, "ordinal") <= int(range, "to")
            })
            .collect();
        let mut item = handoff_item(HandoffItem {
            thread_id,
            run_id,
            root_node_id: &root_node_id,
            ordinal: 0,
            provider_thread_id: text(&provider_thread, "id"),
            shown: handoff,
            title: "Provider handoff",
            covered: &covered,
            from_instance: None,
            instance_id,
            to_model: &restart.selection["model"],
            now: &now,
        });
        item["ordinal"] = json!(ordinal);
        emit.event(env, "turn-item.updated", thread_id, meta, item);
    }
    Ok(Restarted {
        root_node_id,
        provider_thread_id: provider_thread["id"].clone(),
        handed_off: handed_off.is_some(),
        transition,
    })
}
