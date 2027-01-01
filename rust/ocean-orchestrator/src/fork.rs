//! `thread.fork` and `thread.merge_back` (`ThreadForkService.ts`): a new thread
//! that starts from a run of another, and its way back.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::{
    Emitter, Env, Refusal, State, emit::Meta, ids, limits::refuse_above_caller_limit, rejected,
    rules::*, state::Table,
};

const NAME_MAX_GRAPHEMES: usize = 80;

fn thread_of(state: &dyn State, thread_id: &str) -> Result<Value, Refusal> {
    state.thread(thread_id)?.ok_or_else(|| {
        rejected(format!(
            "No orchestration projection exists for thread {thread_id}."
        ))
    })
}

/// The agent sending a fork may not copy modes above its own.
fn refuse_source_modes(env: &Env<'_>, thread: &Value) -> Result<(), Refusal> {
    refuse_above_caller_limit(
        env,
        text(thread, "id"),
        text(thread, "runtimeMode"),
        text(thread, "interactionMode"),
    )
}

fn forkable(run: &Value) -> Result<(), Refusal> {
    let status = text(run, "status");
    if matches!(
        status,
        "completed" | "waiting" | "failed" | "interrupted" | "cancelled"
    ) {
        return Ok(());
    }
    Err(rejected(format!(
        "Fork source run {} is {status}; in-progress and rolled-back runs cannot be forked.",
        text(run, "id")
    )))
}

fn run_for_source_point(
    state: &dyn State,
    thread_id: &str,
    runs: &[Value],
    point: &Value,
) -> Result<Option<Value>, Refusal> {
    let by_id = |id: &str| runs.iter().find(|run| text(run, "id") == id).cloned();
    Ok(match text(point, "type") {
        "latest_stable" => runs
            .iter()
            .filter(|run| text(run, "status") == "completed" && set(run, "checkpointId"))
            .max_by_key(|run| int(run, "ordinal"))
            .cloned(),
        "run" => by_id(text(point, "runId")),
        "checkpoint" => state
            .rows(thread_id, Table::Checkpoints)?
            .iter()
            .find(|checkpoint| text(checkpoint, "id") == text(point, "checkpointId"))
            .and_then(|checkpoint| by_id(text(checkpoint, "runId"))),
        _ => None,
    })
}

/// A run's provider thread and latest provider turn.
struct Source {
    provider_thread: Option<Value>,
    turn: Option<Value>,
}

fn source_of(state: &dyn State, thread_id: &str, run: &Value) -> Result<Source, Refusal> {
    let provider_thread = state
        .rows(thread_id, Table::ProviderThreads)?
        .into_iter()
        .find(|candidate| text(candidate, "id") == text(run, "providerThreadId"));
    let attempt_id = text(run, "activeAttemptId");
    let mut turn: Option<Value> = None;
    if !attempt_id.is_empty() {
        let turns = state.rows(thread_id, Table::ProviderTurns)?;
        for candidate in &turns {
            if text(candidate, "runAttemptId") == attempt_id
                && turn
                    .as_ref()
                    .is_none_or(|latest| int(candidate, "ordinal") > int(latest, "ordinal"))
            {
                turn = Some(candidate.clone());
            }
        }
        if turn.is_none() {
            let named = state
                .rows(thread_id, Table::Attempts)?
                .into_iter()
                .find(|attempt| text(attempt, "id") == attempt_id)
                .map(|attempt| text(&attempt, "providerTurnId").to_string());
            turn = named.and_then(|id| {
                turns
                    .into_iter()
                    .find(|candidate| text(candidate, "id") == id)
            });
        }
    }
    Ok(Source {
        provider_thread,
        turn,
    })
}

fn source_point(thread_id: &str, run: &Value, source: &Source) -> Value {
    let mut point = json!({ "threadId": thread_id, "runId": text(run, "id") });
    if set(run, "checkpointId") {
        point["checkpointId"] = run["checkpointId"].clone();
    }
    let native = source
        .provider_thread
        .as_ref()
        .filter(|thread| set(thread, "nativeThreadRef"));
    if let Some(thread) = native {
        point["providerThreadRef"] = thread["nativeThreadRef"].clone();
    }
    if let Some(turn) = source
        .turn
        .as_ref()
        .filter(|turn| set(turn, "nativeTurnRef"))
    {
        point["providerTurnRef"] = turn["nativeTurnRef"].clone();
    }
    point
}

fn has_strong_native_thread(source: Option<&Source>) -> bool {
    source
        .and_then(|source| source.provider_thread.as_ref())
        .is_some_and(|thread| text(&thread["nativeThreadRef"], "strength") == "strong")
}

/// A failed or cancelled first start left the worktree unmade.
fn worktree_pending(thread: &Value, runs: &[Value]) -> bool {
    !set(thread, "worktreePath")
        && latest_executed_run(runs).is_some_and(|run| {
            matches!(text(run, "status"), "preparing" | "failed" | "interrupted")
                && !set(run, "startedAt")
                && text(&run["workspacePreparation"], "type") == "worktree"
        })
}

/// Subagents, side chats and workflow steps are listed under another thread.
fn can_share_group(thread: &Value) -> bool {
    let lineage = &thread["lineage"];
    text(lineage, "relationshipToParent") != "subagent"
        && lineage["sideChat"] != json!(true)
        && lineage["workflowStep"] != json!(true)
        && !set(thread, "delegatedFrom")
        && !set(thread, "workflowRun")
}

/// JavaScript's `\s` and the control characters, collapsed to one space.
fn group_name(title: &str) -> String {
    let mut line = String::with_capacity(title.len());
    let mut gap = false;
    for character in title.chars() {
        if character.is_whitespace() || character.is_control() || character == '\u{feff}' {
            gap = true;
            continue;
        }
        if gap && !line.is_empty() {
            line.push(' ');
        }
        gap = false;
        line.push(character);
    }
    let cut: String = line.graphemes(true).take(NAME_MAX_GRAPHEMES).collect();
    let cut = cut.trim();
    if cut.is_empty() {
        "Thread group".to_string()
    } else {
        cut.to_string()
    }
}

/// The fork inherits the source thread, without what belongs to the source alone.
fn target_thread(source: &Value, command: &Value, run: Option<&Value>, now: &str) -> Value {
    let lineage = &source["lineage"];
    let side_chat = command["sideChat"] == json!(true);
    let mut thread = source.clone();
    let Some(fields) = thread.as_object_mut() else {
        return thread;
    };
    for key in [
        "delegatedFrom",
        "launchedFrom",
        "workflowRun",
        "handoff",
        "movedSubagentBranches",
        "rollbackRequestId",
        "group",
    ] {
        fields.remove(key);
    }
    if let Some(links) = fields.get_mut("pullRequests").and_then(Value::as_array_mut) {
        for link in links.iter_mut().filter_map(Value::as_object_mut) {
            link.remove("watch");
            link.remove("endedWatch");
            link.remove("reviewTarget");
        }
    }
    let title = opt_text(command, "title")
        .map_or_else(|| format!("{} fork", text(source, "title")), str::to_string);
    let mut target_lineage = json!({
        "parentThreadId": source["id"],
        "relationshipToParent": "fork",
        "rootThreadId": lineage["rootThreadId"],
    });
    if side_chat {
        target_lineage["sideChat"] = json!(true);
    } else {
        // A fork of a side chat keeps reading what the side chat could.
        let context = if lineage["sideChat"] == json!(true) {
            &lineage["parentThreadId"]
        } else {
            &lineage["sideChatContextThreadId"]
        };
        if !context.is_null() {
            target_lineage["sideChatContextThreadId"] = context.clone();
        }
    }
    let forked_from = run.map_or(
        Value::Null,
        |run| json!({ "type": "run", "threadId": source["id"], "runId": run["id"] }),
    );
    let changes = [
        ("createdBy", command["createdBy"].clone()),
        ("creationSource", command["creationSource"].clone()),
        ("id", command["targetThreadId"].clone()),
        ("title", json!(title)),
        ("titleRenamed", json!(false)),
        ("lineage", target_lineage),
        ("forkedFrom", forked_from),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
    ];
    for (key, value) in changes {
        fields.insert(key.to_string(), value);
    }
    for key in [
        "titleRegeneration",
        "lastTitleRegeneration",
        "activeProviderThreadId",
        "archivedAt",
        "settledOverride",
        "settledAt",
        "unsettledAt",
        "snoozedUntil",
        "snoozedAt",
        "lastSnoozeWakeAt",
        "limitRecovery",
        "rollbackFailure",
        "rollbackUnrestored",
        "pinnedAt",
        "pinOrderKey",
        "activeOrderKey",
        "activeOrderAt",
        "autoSettleDisabledAt",
        "guestShare",
        "lastVisitedAt",
        "opens",
        "deletedAt",
    ] {
        fields.insert(key.to_string(), Value::Null);
    }
    thread
}

fn transfer_id(env: &mut Env<'_>, kind: &str, source: &str, target: &str) -> String {
    let uuid = env.ids.uuid_v4();
    ids::join_id(
        "context-transfer",
        &[
            "type",
            kind,
            "source-thread",
            source,
            "target-thread",
            target,
            &uuid,
        ],
    )
}

pub(crate) fn fork(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let source_id = text(command, "sourceThreadId");
    let target_id = text(command, "targetThreadId");
    let side_chat = command["sideChat"] == json!(true);
    let thread = thread_of(state, source_id)?;
    refuse_source_modes(env, &thread)?;
    let runs = state.rows(source_id, Table::Runs)?;
    let run = run_for_source_point(state, source_id, &runs, &command["sourcePoint"])?;
    let deleted = set(&thread, "deletedAt");
    // A live fork still shows its deleted source's responses, so they can be
    // forked from there.
    if deleted {
        let shown = match &run {
            Some(run) if !side_chat => state.run_shown_by_live_fork(source_id, text(run, "id"))?,
            _ => false,
        };
        if !shown {
            return Err(rejected(format!("Thread {source_id} was deleted.")));
        }
    }
    // Node also waits for a worktree it is preparing right now, which only a
    // running server knows.
    if side_chat && worktree_pending(&thread, &runs) {
        let status = if set(&thread, "worktreePath") {
            "is still preparing its worktree"
        } else {
            "has no worktree yet"
        };
        return Err(rejected(format!(
            "Thread {source_id} {status}. Start the side chat once its worktree is set up."
        )));
    }
    if state.thread(target_id)?.is_some() {
        return Err(rejected(format!(
            "Thread {target_id} already exists. Use a new thread id."
        )));
    }
    let point_type = text(&command["sourcePoint"], "type");
    // A side chat may open during the parent's first turn.
    if run.is_none() && !(side_chat && point_type == "latest_stable") {
        return Err(rejected(format!(
            "No stable source run was found for fork source {point_type}."
        )));
    }
    if let Some(run) = &run {
        forkable(run)?;
    }
    let source = run
        .as_ref()
        .map(|run| source_of(state, source_id, run))
        .transpose()?;
    let now = opt_text(command, "createdAt").map_or_else(|| env.now_iso(), str::to_string);
    let transfer_id = transfer_id(env, "fork", text(&thread, "id"), target_id);

    let lineage = &thread["lineage"];
    if side_chat {
        if lineage["sideChat"] == json!(true) {
            return Err(rejected("A side chat cannot start another side chat."));
        }
        if text(lineage, "relationshipToParent") == "subagent" || set(&thread, "delegatedFrom") {
            return Err(rejected("A subagent cannot start a side chat."));
        }
    }
    // A fork the user sees as its own thread stays with its source's group, and
    // an ungrouped source joins a new one with it.
    let groups =
        !side_chat && !deleted && can_share_group(&thread) && env.settings.thread_groups_enabled;
    let existing = Some(&thread["group"]).filter(|group| !group.is_null());
    let made = (groups && existing.is_none())
        .then(|| json!({ "id": env.ids.uuid_v4(), "name": group_name(text(&thread, "title")) }));
    let mut target = target_thread(&thread, command, run.as_ref(), &now);
    if let Some(group) = groups.then(|| existing.or(made.as_ref())).flatten() {
        target["group"] = group.clone();
    }
    let source_instance = run.as_ref().map_or_else(
        || thread["providerInstanceId"].clone(),
        |run| run["providerInstanceId"].clone(),
    );
    let strong = has_strong_native_thread(source.as_ref());
    let point = match (&run, &source) {
        (Some(run), Some(source)) => source_point(text(&thread, "id"), run, source),
        _ => json!({ "threadId": thread["id"] }),
    };
    let mut transfer = json!({
        "id": transfer_id,
        "type": "fork",
        "sourceThreadId": thread["id"],
        "targetThreadId": target_id,
        "sourcePoint": point,
        "basePoint": null,
        "sourceProviderInstanceId": source_instance,
        "targetProviderInstanceId": null,
        "targetRunId": null,
        "status": "pending",
        "resolution": null,
        "createdBy": command["createdBy"],
        "error": if strong {
            Value::Null
        } else {
            json!("Source provider thread does not expose a strong native thread ref.")
        },
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": null,
    });
    // Only native forks retain this context; portable handoffs rebuild it.
    let finished = run
        .as_ref()
        .is_some_and(|run| matches!(text(run, "status"), "completed" | "waiting"));
    if finished
        && strong
        && let Some(usage) = source
            .as_ref()
            .and_then(|source| source.turn.as_ref())
            .and_then(|turn| turn.get("tokenUsage"))
    {
        transfer["sourceTokenUsage"] = usage.clone();
    }

    let provider = text(&target, "providerInstanceId").to_string();
    let transfer_instance = opt_text(&transfer, "sourceProviderInstanceId")
        .unwrap_or(&provider)
        .to_string();
    emit.event_at(
        env,
        &now,
        "thread.created",
        target_id,
        Meta::provider(&provider),
        target,
    );
    if let Some(group) = made {
        let mut grouped = thread.clone();
        grouped["group"] = group;
        emit.event_at(
            env,
            &now,
            "thread.tags-updated",
            text(&thread, "id"),
            Meta::provider(text(&thread, "providerInstanceId")),
            grouped,
        );
    }
    emit.event_at(
        env,
        &now,
        "context-transfer.created",
        target_id,
        Meta::provider(&transfer_instance),
        transfer,
    );
    Ok(())
}

pub(crate) fn merge_back(
    state: &dyn State,
    command: &Value,
    env: &mut Env<'_>,
    emit: &mut Emitter,
) -> Result<(), Refusal> {
    let source_id = text(command, "sourceThreadId");
    let target_id = text(command, "targetThreadId");
    let source_thread = thread_of(state, source_id)?;
    refuse_source_modes(env, &source_thread)?;
    let target_thread = thread_of(state, target_id)?;
    let lineage = &source_thread["lineage"];
    if text(lineage, "relationshipToParent") != "fork"
        || text(lineage, "parentThreadId") != target_id
    {
        return Err(rejected(format!(
            "Thread {source_id} is not a fork of {target_id}."
        )));
    }
    if set(&source_thread, "deletedAt") {
        return Err(rejected(format!("Thread {source_id} was deleted.")));
    }
    if set(&target_thread, "deletedAt") || set(&target_thread, "archivedAt") {
        return Err(rejected(format!(
            "Thread {target_id} is archived or deleted."
        )));
    }
    // Queued runs cannot consume merge-back context.
    if state
        .rows(target_id, Table::Runs)?
        .iter()
        .any(|run| is_active_run(run) || text(run, "status") == "queued")
    {
        return Err(rejected(
            "Finish or stop the target thread's active work and clear its queue before merging back.",
        ));
    }
    let pending: Vec<Value> = state
        .rows(target_id, Table::ContextTransfers)?
        .into_iter()
        .filter(|transfer| {
            text(transfer, "type") == "merge_back"
                && text(transfer, "status") == "pending"
                && text(transfer, "targetThreadId") == target_id
        })
        .collect();
    if pending
        .iter()
        .any(|transfer| text(transfer, "sourceThreadId") != source_id)
    {
        return Err(rejected(format!(
            "Thread {target_id} already has pending context from another side chat or fork. Send a message there first."
        )));
    }
    let runs = state.rows(source_id, Table::Runs)?;
    let point_type = text(&command["sourcePoint"], "type");
    let Some(run) = run_for_source_point(state, source_id, &runs, &command["sourcePoint"])? else {
        return Err(rejected(format!(
            "No stable source run was found for merge-back source {point_type}."
        )));
    };
    if !matches!(text(&run, "status"), "completed" | "waiting") {
        return Err(rejected(format!(
            "Merge-back source run {} is {}; only provider-finished runs are supported.",
            text(&run, "id"),
            text(&run, "status")
        )));
    }
    let fork = state
        .rows(source_id, Table::ContextTransfers)?
        .into_iter()
        .rfind(|transfer| {
            text(transfer, "type") == "fork"
                && text(transfer, "sourceThreadId") == target_id
                && text(transfer, "targetThreadId") == source_id
        });
    let Some(fork) = fork else {
        return Err(rejected(format!(
            "No fork transfer exists between {target_id} and {source_id}."
        )));
    };
    let source = source_of(state, source_id, &run)?;
    let now = opt_text(command, "createdAt").map_or_else(|| env.now_iso(), str::to_string);
    let id = transfer_id(env, "merge_back", source_id, target_id);
    let instance = text(&run, "providerInstanceId").to_string();
    for transfer in pending {
        let mut superseded = transfer;
        superseded["status"] = json!("superseded");
        superseded["error"] = json!(format!("Superseded by merge-back transfer {id}."));
        superseded["updatedAt"] = json!(now);
        emit.event_at(
            env,
            &now,
            "context-transfer.updated",
            target_id,
            Meta::provider(&instance),
            superseded,
        );
    }
    let transfer = json!({
        "id": id,
        "type": "merge_back",
        "sourceThreadId": source_id,
        "targetThreadId": target_id,
        "sourcePoint": source_point(text(&source_thread, "id"), &run, &source),
        "basePoint": fork["sourcePoint"],
        "sourceProviderInstanceId": instance,
        "targetProviderInstanceId": target_thread["modelSelection"]["instanceId"],
        "targetRunId": null,
        "status": "pending",
        "resolution": null,
        "createdBy": command["createdBy"],
        "error": if source.provider_thread.is_none() {
            json!("Source merge-back run has no provider thread.")
        } else {
            Value::Null
        },
        "createdAt": now,
        "updatedAt": now,
        "consumedAt": null,
    });
    emit.event_at(
        env,
        &now,
        "context-transfer.created",
        target_id,
        Meta::provider(&instance),
        transfer,
    );
    Ok(())
}
