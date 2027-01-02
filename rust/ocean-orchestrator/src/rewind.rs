//! `checkpoint.rollback` and what `CheckpointRollbackService` commits once the
//! provider has rewound and, where asked, the server has put the files back.

use serde_json::{Value, json};

use crate::{
    Emitter, Env, Plan, Refusal, State, emit::Meta, messages::provider_display_name, not_supported,
    rejected, rules::*, state::Table, unavailable_agent,
};

const SHARED_WORKSPACE: &str = "File restore requires an isolated worktree. This workspace may contain changes from another thread or a side chat. Rewind the conversation without restoring files instead, or delete side chats you no longer need.";

/// Whether putting files back would touch only this thread's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreIsolation {
    Isolated,
    Shared,
}

/// Files come back unless the command says otherwise.
fn restores_files(command: &Value) -> bool {
    command.get("restoreFiles") != Some(&Value::Bool(false))
}

/// `repositoryRewindCheckpoint` from `packages/contracts/src/orchestrationV2.ts`.
pub fn repository_rewind_checkpoint<'a>(
    checkpoints: &'a [Value],
    scope_id: &str,
    target_ordinal: i64,
) -> Option<&'a Value> {
    let first = checkpoints
        .iter()
        .filter(|checkpoint| {
            text(checkpoint, "scopeId") == scope_id
                && text(checkpoint, "status") == "ready"
                && int(checkpoint, "ordinalWithinScope") >= target_ordinal
        })
        .min_by_key(|checkpoint| int(checkpoint, "ordinalWithinScope"))?;
    // A later run's own checkpoint holds that run's changes, not the state before them.
    if int(first, "ordinalWithinScope") != target_ordinal && set(first, "runId") {
        return None;
    }
    let end = int(first, "ordinalWithinScope");
    let unrecorded = checkpoints.iter().any(|checkpoint| {
        text(checkpoint, "scopeId") == scope_id
            && set(checkpoint, "runId")
            && matches!(text(checkpoint, "status"), "error" | "missing")
            && int(checkpoint, "ordinalWithinScope") > target_ordinal
            && int(checkpoint, "ordinalWithinScope") < end
    });
    (!unrecorded).then_some(first)
}

/// The run ordinal a checkpoint stands after.
fn target_ordinal(checkpoint: &Value) -> i64 {
    checkpoint
        .get("appRunOrdinal")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| int(checkpoint, "ordinalWithinScope"))
}

/// A baseline taken between two runs stands for no run's end.
fn is_intermediate_baseline(checkpoint: &Value) -> bool {
    !set(checkpoint, "appRunOrdinal")
        && !set(checkpoint, "runId")
        && int(checkpoint, "ordinalWithinScope") > 0
}

/// The history the provider that took over after `checkpoint` was told inside
/// its first prompt, where the run before it never got a snapshot. Rewinding
/// there starts that provider's conversation over.
/// `findProviderHandoffAtRewindBoundary`.
pub fn rewind_handoff(
    state: &dyn State,
    thread_id: &str,
    provider_thread: &Value,
    scope: &Value,
    checkpoint: &Value,
) -> Result<Option<Value>, Refusal> {
    if !is_intermediate_baseline(checkpoint)
        || text(checkpoint, "status") == "stale"
        || text(scope, "kind") != "root_run"
    {
        return Ok(None);
    }
    let ordinal = target_ordinal(checkpoint);
    let runs = state.rows(thread_id, Table::Runs)?;
    let source = runs.iter().find(|run| int(run, "ordinal") == ordinal);
    let next = runs.iter().find(|run| int(run, "ordinal") == ordinal + 1);
    let Some(next) = next.filter(|next| next["rootNodeId"] == checkpoint["nodeId"]) else {
        return Ok(None);
    };
    let handoffs = state.rows(thread_id, Table::ContextHandoffs)?;
    let carried = handoffs
        .iter()
        .filter(|handoff| handoff["id"] == next["contextHandoffId"]);
    Ok(handoff_at_boundary(provider_thread, source, carried)
        .filter(|handoff| handoff["delivery"]["status"] == "inline")
        .cloned())
}

/// `findProviderHandoffAtRewindBoundary`: the whole history `provider_thread`
/// was given when it took over after `predecessor`, which failed without a
/// snapshot on another provider thread.
pub(crate) fn handoff_at_boundary<'a>(
    provider_thread: &Value,
    predecessor: Option<&Value>,
    handoffs: impl IntoIterator<Item = &'a Value>,
) -> Option<&'a Value> {
    let predecessor = predecessor?;
    let ordinal = int(predecessor, "ordinal");
    if text(predecessor, "status") != "failed"
        || set(predecessor, "checkpointId")
        || !set(predecessor, "providerThreadId")
        || predecessor["providerThreadId"] == provider_thread["id"]
        || provider_thread["firstRunOrdinal"].as_i64() != Some(ordinal + 1)
    {
        return None;
    }
    handoffs.into_iter().find(|handoff| {
        handoff["toProviderThreadId"] == provider_thread["id"]
            && handoff["fromProviderThreadIds"]
                .as_array()
                .is_some_and(|from| from.contains(&predecessor["providerThreadId"]))
            && handoff["coveredRunOrdinals"]["to"].as_i64() == Some(ordinal)
            && handoff["strategy"] == "full_thread_summary"
            && handoff["status"] == "ready"
    })
}

/// The run's last provider turn on its active attempt.
fn turn_of<'a>(turns: &'a [Value], attempt: Option<&Value>) -> Option<&'a Value> {
    let attempt = attempt?;
    turns
        .iter()
        .filter(|turn| turn["runAttemptId"] == attempt["id"])
        .max_by_key(|turn| int(turn, "ordinal"))
        .or_else(|| {
            turns
                .iter()
                .find(|turn| turn["id"] == attempt["providerTurnId"])
        })
}

pub(crate) fn request(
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
        return Err(rejected(format!("Thread {thread_id} is deleted.")));
    }
    if set(&thread, "archivedAt") {
        return Err(rejected(format!("Thread {thread_id} is archived.")));
    }
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let provider_thread = by_id(&provider_threads, text(&thread, "activeProviderThreadId"))
        .ok_or_else(|| rejected("No active provider thread exists for rollback."))?;
    let provider_thread_id = text(provider_thread, "id");
    if !set(provider_thread, "providerSessionId") {
        return Err(rejected(format!(
            "Provider thread {provider_thread_id} has no provider session."
        )));
    }
    let instance_id = text(&thread["modelSelection"], "instanceId");
    let capabilities = env
        .providers
        .get(instance_id)
        .ok_or_else(unavailable_agent)?
        .capabilities;
    if !flag(&capabilities["threads"], "canRollbackThread")
        || !flag(
            &capabilities["checkpointing"],
            "providerRollbackReturnsSnapshot",
        )
        || (!flag(
            &capabilities["checkpointing"],
            "providerCanRollbackConversation",
        ) && !flag(&capabilities["context"], "canConsumeHandoffSummaries"))
    {
        return Err(not_supported(format!(
            "rewinding a {} conversation",
            provider_display_name(instance_id)
        )));
    }
    let checkpoint_id = text(command, "checkpointId");
    let checkpoints = state.rows(thread_id, Table::Checkpoints)?;
    let checkpoint = by_id(&checkpoints, checkpoint_id)
        .ok_or_else(|| rejected(format!("Checkpoint {checkpoint_id} was not found.")))?;
    let restore = restores_files(command);
    let intermediate = is_intermediate_baseline(checkpoint);
    if intermediate {
        if restore {
            return Err(rejected(
                "The preceding run has no file checkpoint. Rewind the conversation and keep file changes.",
            ));
        }
        let scopes = state.rows(thread_id, Table::CheckpointScopes)?;
        let told = by_id(&scopes, text(checkpoint, "scopeId"))
            .map(|scope| rewind_handoff(state, thread_id, provider_thread, scope, checkpoint))
            .transpose()?
            .flatten();
        if told.is_none() {
            return Err(rejected(
                "The provider conversation cannot be restored to the start of this handoff.",
            ));
        }
    }
    let in_task_folder = opt_text(&thread, "worktreePath")
        .map(|path| state.in_task_folder(path))
        .transpose()?
        .unwrap_or(false);
    let scopes = state.rows(thread_id, Table::CheckpointScopes)?;
    let ordinal = target_ordinal(checkpoint);
    let restores_repositories = restore
        && in_task_folder
        && scopes.iter().any(|scope| {
            set(scope, "repositoryPath")
                && repository_rewind_checkpoint(&checkpoints, text(scope, "id"), ordinal).is_some()
        });
    let status = text(checkpoint, "status");
    if !(status == "ready"
        || (!restore && matches!(status, "error" | "missing"))
        || (restore && status == "missing" && restores_repositories))
    {
        return Err(rejected(format!(
            "Checkpoint {checkpoint_id} is {status} and cannot be restored."
        )));
    }
    let scope = by_id(&scopes, text(checkpoint, "scopeId")).ok_or_else(|| {
        rejected(format!(
            "Checkpoint scope {} was not found.",
            text(checkpoint, "scopeId")
        ))
    })?;
    let scope_id = text(scope, "id");
    if scope_id != text(command, "scopeId") {
        return Err(rejected(format!(
            "Checkpoint {checkpoint_id} belongs to scope {scope_id}, not {}.",
            text(command, "scopeId")
        )));
    }
    if set(scope, "repositoryPath") {
        return Err(rejected(format!(
            "Checkpoint {checkpoint_id} belongs to a tracked repository; roll back to the thread's own checkpoint instead."
        )));
    }
    if restore {
        match state.restore_isolation(thread_id, text(scope, "cwd"))? {
            RestoreIsolation::Isolated => {}
            RestoreIsolation::Shared => return Err(rejected(SHARED_WORKSPACE)),
        }
    }
    if ordinal > 0 && !intermediate {
        let runs = state.rows(thread_id, Table::Runs)?;
        let run = runs.iter().find(|run| int(run, "ordinal") == ordinal);
        let attempts = state.rows(thread_id, Table::Attempts)?;
        let turns = state.rows(thread_id, Table::ProviderTurns)?;
        let turn =
            run.and_then(|run| turn_of(&turns, by_id(&attempts, text(run, "activeAttemptId"))));
        let Some(turn) =
            turn.filter(|_| run.is_some_and(|run| text(run, "status") != "rolled_back"))
        else {
            return Err(rejected(format!(
                "Cannot roll back to checkpoint {checkpoint_id}: its provider turn is unavailable."
            )));
        };
        if text(turn, "providerThreadId") != provider_thread_id {
            return Err(rejected(format!(
                "Cannot roll back provider thread {provider_thread_id} to checkpoint {checkpoint_id}: target provider turn {} belongs to provider thread {}.",
                text(turn, "id"),
                text(turn, "providerThreadId")
            )));
        }
    }
    let now = env.now_iso();
    let mut payload = thread.clone();
    payload["rollbackRequestId"] = command["commandId"].clone();
    payload["rollbackFailure"] = Value::Null;
    payload["rollbackUnrestored"] = Value::Null;
    payload["updatedAt"] = json!(now);
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(text(&thread, "providerInstanceId")),
        payload,
    );
    emit.event(
        env,
        "checkpoint.rollback-requested",
        thread_id,
        Meta::provider(instance_id),
        json!({ "scopeId": scope_id, "checkpointId": checkpoint_id, "requestedAt": now }),
    );
    let mut rollback = json!({
        "type": "provider-thread.rollback",
        "providerThreadId": provider_thread_id,
        "checkpointId": checkpoint_id,
        "scopeId": scope_id,
    });
    if let Some(restore) = command.get("restoreFiles") {
        rollback["restoreFiles"] = restore.clone();
    }
    emit.effect(
        thread_id,
        &format!("{provider_thread_id}:{checkpoint_id}"),
        rollback,
    );
    Ok(())
}

/// `checkpoint.rollback.fail`: records why the rewind did not happen.
pub(crate) fn failed(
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
    let request_id = text(command, "requestId");
    if text(&thread, "rollbackRequestId") != request_id {
        return Err(rejected(format!(
            "Rollback {request_id} is no longer the thread's current rollback."
        )));
    }
    let now = env.now_iso();
    let mut payload = thread.clone();
    payload["rollbackFailure"] = json!({ "requestId": request_id, "message": command["message"] });
    payload["updatedAt"] = json!(now);
    emit.event(
        env,
        "thread.metadata-updated",
        thread_id,
        Meta::provider(text(&thread, "providerInstanceId")),
        payload,
    );
    Ok(())
}

/// What the rollback effect commits. `input` is the effect's request with its
/// thread; `snapshot` is the provider thread the provider answered with, absent
/// when there was nothing for it to rewind.
pub fn rewound(
    state: &dyn State,
    input: &Value,
    snapshot: Option<&Value>,
    env: &mut Env<'_>,
) -> Result<Plan, Refusal> {
    let thread_id = text(input, "threadId");
    let restore = restores_files(input);
    // The host records this as a failed rewind, as Node does.
    let invalid = || rejected("The rewind's target is no longer valid.");
    let thread = state.thread(thread_id)?.ok_or_else(invalid)?;
    let runs = state.rows(thread_id, Table::Runs)?;
    if set(&thread, "deletedAt") {
        return Ok(Plan::default());
    }
    if runs
        .iter()
        .any(|run| matches!(text(run, "status"), "running" | "waiting"))
    {
        return Err(invalid());
    }
    let provider_threads = state.rows(thread_id, Table::ProviderThreads)?;
    let provider_thread =
        by_id(&provider_threads, text(input, "providerThreadId")).ok_or_else(invalid)?;
    let checkpoints = state.rows(thread_id, Table::Checkpoints)?;
    let checkpoint = by_id(&checkpoints, text(input, "checkpointId")).ok_or_else(invalid)?;
    let scope_id = text(input, "scopeId");
    if !set(provider_thread, "providerSessionId")
        || text(checkpoint, "scopeId") != scope_id
        || !(text(checkpoint, "status") == "ready"
            || (!restore && matches!(text(checkpoint, "status"), "error" | "missing")))
        || text(provider_thread, "id") != text(&thread, "activeProviderThreadId")
        || text(provider_thread, "providerInstanceId")
            != text(&thread["modelSelection"], "instanceId")
    {
        return Err(invalid());
    }
    let intermediate = is_intermediate_baseline(checkpoint);
    let scopes = state.rows(thread_id, Table::CheckpointScopes)?;
    let told = by_id(&scopes, scope_id)
        .map(|scope| rewind_handoff(state, thread_id, provider_thread, scope, checkpoint))
        .transpose()?
        .flatten();
    if intermediate && (restore || told.is_none()) {
        return Err(invalid());
    }
    let ordinal = target_ordinal(checkpoint);
    let mut rolled_back: Vec<&Value> = runs
        .iter()
        .filter(|run| {
            int(run, "ordinal") > ordinal
                && matches!(
                    text(run, "status"),
                    "completed" | "interrupted" | "failed" | "cancelled"
                )
        })
        .collect();
    rolled_back.sort_by_key(|run| int(run, "ordinal"));

    let now = env.now_iso();
    let mut emit = Emitter::new("");
    let instance_id = text(provider_thread, "providerInstanceId");
    let mut rewound = snapshot.unwrap_or(provider_thread).clone();
    // A rewind can replace the native session; queued runs still name this row.
    rewound["id"] = provider_thread["id"].clone();
    rewound["createdAt"] = provider_thread["createdAt"].clone();
    // Usage measured before the rewind counts the discarded turns.
    rewound["contextUsage"] = Value::Null;
    rewound["lastRunOrdinal"] = if ordinal == 0 {
        Value::Null
    } else {
        json!(ordinal)
    };
    // The provider's conversation still begins where it took over.
    if intermediate {
        rewound["firstRunOrdinal"] = provider_thread["firstRunOrdinal"].clone();
    }
    rewound["updatedAt"] = json!(now);
    emit.event(
        env,
        "provider-thread.updated",
        thread_id,
        Meta::provider(instance_id).driver(text(provider_thread, "driver")),
        rewound,
    );

    // History sent inside a discarded prompt goes with it, even where the
    // native session kept its id.
    let discarded = |id: &Value| rolled_back.iter().any(|run| run["id"] == *id);
    let carried_away = state
        .rows(thread_id, Table::ContextHandoffs)?
        .into_iter()
        .filter(|handoff| {
            let delivery = &handoff["delivery"];
            let carried = match &delivery["runId"] {
                Value::Null => &handoff["targetRunId"],
                run => run,
            };
            handoff["toProviderThreadId"] == provider_thread["id"]
                && delivery["status"] == "inline"
                && discarded(carried)
                && told.as_ref().is_none_or(|told| told["id"] != handoff["id"])
        });
    for handoff in told.clone().into_iter().chain(carried_away) {
        let mut payload = handoff;
        if let Some(fields) = payload.as_object_mut() {
            fields.remove("delivery");
        }
        payload["updatedAt"] = json!(now);
        emit.event(
            env,
            "context-handoff.updated",
            thread_id,
            Meta::provider(instance_id),
            payload,
        );
    }

    // The thread's checkpoints past the target, then tracked repositories'.
    let manual = |id: &str| by_id(&scopes, id).is_some_and(|scope| text(scope, "kind") == "manual");
    let mut stale: Vec<&Value> = checkpoints
        .iter()
        .filter(|candidate| {
            let own = text(candidate, "scopeId");
            text(candidate, "status") != "stale"
                && ((own == scope_id && target_ordinal(candidate) > ordinal)
                    || (int(candidate, "ordinalWithinScope") > ordinal && manual(own)))
        })
        .collect();
    stale.sort_by_key(|candidate| {
        (
            text(candidate, "scopeId") != scope_id,
            text(candidate, "scopeId").to_string(),
            int(candidate, "ordinalWithinScope"),
        )
    });
    for candidate in stale {
        let mut payload = candidate.clone();
        payload["status"] = json!("stale");
        let meta = Meta {
            run_id: opt_text(candidate, "runId"),
            node_id: opt_text(candidate, "nodeId"),
            provider_instance_id: Some(instance_id),
            driver: None,
        };
        emit.event(env, "checkpoint.captured", thread_id, meta, payload);
    }

    // Readers skip superseded plans, so a discarded turn's plan stops showing.
    let mut plans: Vec<Value> = state
        .rows(thread_id, Table::Plans)?
        .into_iter()
        .filter(|plan| {
            text(plan, "status") != "superseded"
                && rolled_back.iter().any(|run| run["id"] == plan["runId"])
        })
        .collect();
    plans.sort_by(|left, right| text(left, "id").cmp(text(right, "id")));
    for plan in plans {
        let mut payload = plan.clone();
        payload["status"] = json!("superseded");
        let meta = Meta {
            run_id: opt_text(&plan, "runId"),
            node_id: opt_text(&plan, "nodeId"),
            provider_instance_id: Some(instance_id),
            driver: None,
        };
        emit.event(env, "plan.updated", thread_id, meta, payload);
    }

    let nodes = state.rows(thread_id, Table::Nodes)?;
    for run in rolled_back {
        let node = by_id(&nodes, text(run, "rootNodeId"));
        let meta = Meta {
            run_id: opt_text(run, "id"),
            node_id: node.and_then(|node| opt_text(node, "id")),
            provider_instance_id: opt_text(run, "providerInstanceId"),
            driver: None,
        };
        let mut payload = run.clone();
        payload["status"] = json!("rolled_back");
        payload["completedAt"] = json!(now);
        emit.event(env, "run.updated", thread_id, meta.clone(), payload);
        if let Some(node) = node {
            let mut payload = node.clone();
            payload["status"] = json!("rolled_back");
            payload["completedAt"] = json!(now);
            emit.event(env, "node.updated", thread_id, meta, payload);
        }
    }
    Ok(emit.finish())
}
